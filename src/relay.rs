//! Relais : boîte aux lettres sur Internet (programme `relais/`) pour les appareils qui ne se
//! voient ni sur le réseau local ni en Bluetooth. Le réseau local reste prioritaire ; le relais
//! prend le relais quand un membre n'est pas joignable directement.
//!
//! Les trames sont exactement celles des connexions directes (en-tête JSON + contenu), scellées
//! pour l'appareil destinataire avec `crypto_box` (notre clé secrète X25519, sa clé publique) :
//! le relais ne voit que des paquets illisibles. À la réception, la clé de l'expéditeur annoncée
//! par le relais doit être celle que nous connaissons (appareil associé ou membre d'un groupe), et
//! le paquet n'ouvre qu'avec elle : un relais malveillant ne peut ni lire ni fabriquer un message.
//!
//! Les accusés de réception des événements reviennent par un message `chat-ack`.

use crate::{
    chat::SenderInfo,
    crypto,
    engine::{lock, Engine, Inner, Reply},
    protocol::Message,
};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use crypto_box::{
    aead::{Aead, AeadCore, OsRng},
    Nonce, PublicKey, SalsaBox, SecretKey,
};
use serde::Deserialize;
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant},
};

/// Attente longue d'un relevé (le relais répond au plus tard après 25 s).
const LONG_POLL_SECONDS: u64 = 25;
/// Un dépôt sans accusé est renvoyé après ce délai.
pub(crate) const RESEND_AFTER: Duration = Duration::from_secs(120);

/// État de la connexion au relais (pour l'interface et les nouveaux essais).
#[derive(Default)]
pub(crate) struct RelayState {
    session: Option<(String, Instant)>,
    server_key: Option<PublicKey>,
    pub connected: bool,
    pub last_error: String,
}

// ------------------------------------------------------------------ HTTP (curl, comme les mises à jour)

pub(crate) struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

fn local(url: &str) -> bool {
    url.starts_with("http://127.0.0.1") || url.starts_with("http://localhost")
}

/// Requête au relais. HTTPS seulement, sauf vers cette machine (tests).
fn http(method: &str, url: &str, token: Option<&str>, body: Option<(&[u8], &str)>, max_seconds: u64) -> Result<Response> {
    let output_path = std::env::temp_dir().join(format!("magicplus-relais-{}", uuid::Uuid::new_v4()));
    let mut command = Command::new("curl");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .args(["--silent", "--show-error", "--connect-timeout", "10", "--max-time", &max_seconds.to_string()])
        .args(["--proto", if local(url) { "=http,https" } else { "=https" }])
        .args(["--user-agent", "MagicPlus-relais", "--request", method])
        .arg("--output")
        .arg(&output_path)
        .args(["--write-out", "%{http_code}"]);
    if let Some(token) = token {
        command.args(["--header", &format!("Authorization: Bearer {token}")]);
    }
    if let Some((_, content_type)) = body {
        command.args(["--header", &format!("Content-Type: {content_type}"), "--data-binary", "@-"]);
    }
    command.arg(url).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().context("curl introuvable")?;
    if let (Some((bytes, _)), Some(mut stdin)) = (body, child.stdin.take()) {
        stdin.write_all(bytes)?;
    }
    let output = child.wait_with_output()?;
    let response_body = std::fs::read(&output_path).unwrap_or_default();
    let _ = std::fs::remove_file(&output_path);
    let status: u16 = String::from_utf8_lossy(&output.stdout).trim().parse().unwrap_or(0);
    if status == 0 {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("relais injoignable{}", if error.is_empty() { String::new() } else { format!(" : {error}") });
    }
    Ok(Response { status, body: response_body })
}

/// Téléchargement direct dans `destination` (gros fichiers). Renvoie le code HTTP.
fn download(url: &str, token: &str, destination: &std::path::Path) -> Result<u16> {
    let mut command = Command::new("curl");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let output = command
        .args(["--silent", "--show-error", "--connect-timeout", "10", "--max-time", "3600"])
        .args(["--proto", if local(url) { "=http,https" } else { "=https" }])
        .args(["--user-agent", "MagicPlus-relais", "--header", &format!("Authorization: Bearer {token}")])
        .arg("--output")
        .arg(destination)
        .args(["--write-out", "%{http_code}"])
        .arg(url)
        .stdin(Stdio::null())
        .output()
        .context("curl introuvable")?;
    let status: u16 = String::from_utf8_lossy(&output.stdout).trim().parse().unwrap_or(0);
    if status == 0 {
        bail!("relais injoignable : {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(status)
}

fn json_error(response: &Response) -> String {
    serde_json::from_slice::<serde_json::Value>(&response.body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .unwrap_or_else(|| format!("erreur {}", response.status))
}

// ------------------------------------------------------------------ chiffrement

/// Scelle `plain` pour `to` : nonce (24 octets) puis texte chiffré authentifié.
fn seal(me: &SecretKey, to: &PublicKey, plain: &[u8]) -> Vec<u8> {
    let nonce = SalsaBox::generate_nonce(&mut OsRng);
    let mut out = nonce.to_vec();
    out.extend(SalsaBox::new(to, me).encrypt(&nonce, plain).expect("chiffrement"));
    out
}

/// Ouvre un paquet de `from` (échoue s'il n'a pas été scellé avec sa clé secrète).
fn open(me: &SecretKey, from: &PublicKey, sealed: &[u8]) -> Result<Vec<u8>> {
    if sealed.len() < 24 + 16 {
        bail!("paquet trop court");
    }
    let (nonce, cipher) = sealed.split_at(24);
    SalsaBox::new(from, me).decrypt(Nonce::from_slice(nonce), cipher).map_err(|_| anyhow!("paquet illisible ou falsifié"))
}

/// Trame d'un message (en-tête JSON précédé de sa longueur, puis le contenu).
pub(crate) fn frame(message: &Message, body: &[u8]) -> Result<Vec<u8>> {
    let header = serde_json::to_vec(message)?;
    let mut plain = Vec::with_capacity(4 + header.len() + body.len());
    plain.extend_from_slice(&(header.len() as u32).to_be_bytes());
    plain.extend_from_slice(&header);
    plain.extend_from_slice(body);
    Ok(plain)
}

// ------------------------------------------------------------------ relais

/// Message à déposer : destinataire (identifiant, clé publique en base64), message, contenu.
pub(crate) struct Outgoing {
    pub to: String,
    pub to_key: String,
    pub message: Message,
    pub body: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Incoming {
    id: i64,
    from: String,
    from_key: String,
    payload: String,
}

impl Inner {
    /// Adresse du relais, s'il est configuré et activé.
    pub(crate) fn relay_url(&self) -> Option<String> {
        let enabled = lock(&self.settings).relay_enabled;
        self.cfg.relay_url.clone().filter(|url| enabled && !url.trim().is_empty()).map(|url| url.trim_end_matches('/').to_string())
    }

    fn set_relay_status(&self, connected: bool, error: String) {
        let mut state = lock(&self.relay);
        if state.connected != connected || state.last_error != error {
            state.connected = connected;
            state.last_error = error;
            drop(state);
            self.touch();
        }
    }

    /// Session ouverte avec le relais (reprise si encore valable).
    fn relay_session(&self, url: &str) -> Result<String> {
        // Copies d'abord : un verrou pris dans un `match` ou un `if let` dure tout le bloc.
        let (session, cached_key) = {
            let state = lock(&self.relay);
            (state.session.clone(), state.server_key.clone())
        };
        if let Some((token, until)) = session {
            if until > Instant::now() {
                return Ok(token);
            }
        }
        let server_key = match cached_key {
            Some(key) => key,
            None => {
                let response = http("GET", &format!("{url}/v1/info"), None, None, 20)?;
                if response.status != 200 {
                    bail!("relais : {}", json_error(&response));
                }
                let info: serde_json::Value = serde_json::from_slice(&response.body)?;
                let key = crypto::public_from_b64(info["serverKey"].as_str().unwrap_or(""))?;
                lock(&self.relay).server_key = Some(key.clone());
                key
            }
        };
        let device_id = self.identity.read().unwrap_or_else(|p| p.into_inner()).id.clone();
        let request = serde_json::json!({ "deviceId": device_id });
        let response = http("POST", &format!("{url}/v1/auth/challenge"), None, Some((request.to_string().as_bytes(), "application/json")), 20)?;
        if response.status != 200 {
            bail!("relais : {}", json_error(&response));
        }
        let challenge: serde_json::Value = serde_json::from_slice(&response.body)?;
        let challenge = B64.decode(challenge["challenge"].as_str().unwrap_or("")).context("défi illisible")?;
        let mut plain = b"magicplus-relais/1:".to_vec();
        plain.extend_from_slice(&challenge);
        plain.extend_from_slice(device_id.as_bytes());
        let sealed = seal(&self.secret, &server_key, &plain);
        let (nonce, proof) = sealed.split_at(24);
        let request = serde_json::json!({
            "deviceId": device_id,
            "publicKey": crypto::public_to_b64(&self.secret.public_key()),
            "challenge": B64.encode(&challenge),
            "nonce": B64.encode(nonce),
            "proof": B64.encode(proof),
        });
        let response = http("POST", &format!("{url}/v1/auth/session"), None, Some((request.to_string().as_bytes(), "application/json")), 20)?;
        if response.status != 200 {
            bail!("relais : {}", json_error(&response));
        }
        let session: serde_json::Value = serde_json::from_slice(&response.body)?;
        let token = session["token"].as_str().ok_or_else(|| anyhow!("session refusée"))?.to_string();
        let lifetime = session["expiresIn"].as_u64().unwrap_or(3600).saturating_sub(300);
        lock(&self.relay).session = Some((token.clone(), Instant::now() + Duration::from_secs(lifetime)));
        Ok(token)
    }

    /// Requête avec session ; une session refusée (relais redémarré) est rouverte une fois.
    pub(crate) fn relay_call(&self, url: &str, method: &str, path: &str, body: Option<(&[u8], &str)>, max_seconds: u64) -> Result<Response> {
        for attempt in 0..2 {
            let token = self.relay_session(url)?;
            let response = http(method, &format!("{url}{path}"), Some(&token), body, max_seconds)?;
            if response.status == 401 && attempt == 0 {
                lock(&self.relay).session = None;
                continue;
            }
            return Ok(response);
        }
        unreachable!()
    }

    /// Télécharge `path` dans `destination` (session rouverte une fois si refusée).
    pub(crate) fn relay_download(&self, url: &str, path: &str, destination: &std::path::Path) -> Result<u16> {
        for attempt in 0..2 {
            let token = self.relay_session(url)?;
            let status = download(&format!("{url}{path}"), &token, destination)?;
            if status == 401 && attempt == 0 {
                lock(&self.relay).session = None;
                continue;
            }
            return Ok(status);
        }
        unreachable!()
    }

    /// Dépose des messages au relais, scellés pour chaque destinataire.
    pub(crate) fn relay_send(&self, items: Vec<Outgoing>) -> Result<()> {
        let url = self.relay_url().ok_or_else(|| anyhow!("pas de relais"))?;
        let mut messages = Vec::with_capacity(items.len());
        for item in items {
            let to_key = crypto::public_from_b64(&item.to_key)?;
            let sealed = seal(&self.secret, &to_key, &frame(&item.message, &item.body)?);
            messages.push(serde_json::json!({ "to": item.to, "payload": B64.encode(sealed) }));
        }
        for chunk in messages.chunks(8) {
            let request = serde_json::json!({ "messages": chunk });
            let response = self.relay_call(&url, "POST", "/v1/messages", Some((request.to_string().as_bytes(), "application/json")), 120)?;
            if response.status != 200 {
                bail!("relais : {}", json_error(&response));
            }
        }
        Ok(())
    }

    /// Expéditeur d'un paquet du relais : appareil associé, membre d'un de nos groupes, ou
    /// appareil à qui nous avons demandé d'être ami — avec cette clé-là.
    fn relay_sender(&self, id: &str, key_b64: &str) -> Option<SenderInfo> {
        let key = crypto::public_from_b64(key_b64).ok()?;
        if let Some(peer) = self.trusted_by_key(key.as_bytes()).filter(|peer| peer.id == id) {
            return Some(SenderInfo { id: peer.id, name: peer.name, platform: peer.platform, public_key: peer.public_key, trusted: true });
        }
        if let Some(member) = self.chat_member_by_key(id, key_b64) {
            return Some(SenderInfo { id: member.id, name: member.name, platform: member.platform, public_key: member.public_key, trusted: false });
        }
        self.friend_request_sender(id, key_b64)
    }

    /// Traite un paquet relevé. Renvoie l'accusé à déposer en retour (événements de discussion).
    fn relay_receive(&self, incoming: &Incoming) -> Result<Option<Outgoing>> {
        let sealed = B64.decode(&incoming.payload).context("paquet illisible")?;
        let Some(sender) = self.relay_sender(&incoming.from, &incoming.from_key) else {
            // Appareil inconnu : seulement une demande (ou réponse) d'ami entre comptes, scellée
            // avec la clé annoncée (l'ouverture le prouve), vérifiée ensuite par le compte.
            let plain = open(&self.secret, &crypto::public_from_b64(&incoming.from_key)?, &sealed)?;
            let message = (plain.len() >= 4)
                .then(|| u32::from_be_bytes([plain[0], plain[1], plain[2], plain[3]]) as usize)
                .and_then(|len| plain.get(4..4 + len))
                .and_then(|header| serde_json::from_slice::<Message>(header).ok())
                .ok_or_else(|| anyhow!("paquet illisible"))?;
            match message {
                Message::AccountFriendRequest { .. } | Message::AccountFriendAnswer { .. } => {
                    self.receive_account_message(&incoming.from, &incoming.from_key, message)?;
                    return Ok(None);
                }
                _ => bail!("expéditeur inconnu : {}", incoming.from),
            }
        };
        let plain = open(&self.secret, &crypto::public_from_b64(&sender.public_key)?, &sealed)?;
        // La conversation des événements, pour l'accusé de réception.
        let conversation = (plain.len() >= 4)
            .then(|| u32::from_be_bytes([plain[0], plain[1], plain[2], plain[3]]) as usize)
            .and_then(|len| plain.get(4..4 + len))
            .and_then(|header| serde_json::from_slice::<Message>(header).ok())
            .and_then(|message| match message {
                Message::ChatEvents { conversation, .. } => Some(conversation),
                _ => None,
            });
        let reply = self.handle_message(&sender, &plain, &mut Vec::new())?;
        Ok(match (conversation, reply) {
            (Some(conversation), Reply::Offset(applied)) => Some(Outgoing {
                to: sender.id.clone(),
                to_key: sender.public_key.clone(),
                message: Message::ChatAck { conversation, applied },
                body: Vec::new(),
            }),
            _ => None,
        })
    }

    /// Un relevé : traite les paquets, dépose les accusés, puis confirme au relais.
    fn relay_poll(&self, url: &str, wait: u64) -> Result<usize> {
        let response = self.relay_call(url, "GET", &format!("/v1/messages?after=0&wait={wait}"), None, wait + 20)?;
        if response.status != 200 {
            bail!("relais : {}", json_error(&response));
        }
        #[derive(Deserialize)]
        struct Inbox {
            messages: Vec<Incoming>,
        }
        let inbox: Inbox = serde_json::from_slice(&response.body).context("relevé illisible")?;
        let Some(last) = inbox.messages.iter().map(|m| m.id).max() else { return Ok(0) };
        let mut acks = Vec::new();
        for incoming in &inbox.messages {
            match self.relay_receive(incoming) {
                Ok(Some(ack)) => acks.push(ack),
                Ok(None) => {}
                // Paquet refusé : jeté (il ne s'ouvrira pas mieux plus tard), les autres passent.
                Err(error) => eprintln!("[relais] paquet de {} ignoré : {error}", incoming.from),
            }
        }
        if !acks.is_empty() {
            self.relay_send(acks)?;
        }
        let request = serde_json::json!({ "upTo": last });
        let response = self.relay_call(url, "POST", "/v1/messages/ack", Some((request.to_string().as_bytes(), "application/json")), 20)?;
        if response.status != 200 {
            bail!("relais : {}", json_error(&response));
        }
        Ok(inbox.messages.len())
    }
}

/// Fil du relais : relève la boîte aux lettres en continu (attente longue).
pub(crate) fn spawn_relay_listener(inner: Arc<Inner>) {
    thread::spawn(move || {
        let mut failures: u32 = 0;
        // Listes d'appareils des comptes (le nôtre, nos amis) : relues au démarrage puis toutes
        // les 10 minutes, pour associer les appareils ajoutés ailleurs.
        let mut devices_checked: Option<Instant> = None;
        while !inner.shutdown.load(Ordering::SeqCst) {
            let Some(url) = inner.relay_url() else {
                inner.set_relay_status(false, String::new());
                thread::sleep(Duration::from_secs(3));
                continue;
            };
            // Connecté dès la session ouverte (le relevé peut ensuite attendre 25 s).
            let polled = inner.relay_session(&url).and_then(|_| {
                inner.set_relay_status(true, String::new());
                inner.relay_poll(&url, LONG_POLL_SECONDS)
            });
            match polled {
                Ok(_) => {
                    failures = 0;
                    inner.set_relay_status(true, String::new());
                    crate::relay_media::run_blob_downloads(&inner, &url);
                    let due = devices_checked.is_none_or(|at| at.elapsed() >= Duration::from_secs(600));
                    if due && lock(&inner.account).is_some() {
                        devices_checked = Some(Instant::now());
                        if let Err(error) = inner.refresh_account_devices() {
                            eprintln!("[comptes] listes d'appareils non relues : {error}");
                        }
                    }
                }
                Err(error) => {
                    failures += 1;
                    inner.set_relay_status(false, error.to_string());
                    let delay = Duration::from_secs((2_u64 << failures.min(5)).min(60));
                    eprintln!("[relais] {error} ; nouvel essai dans {delay:?}");
                    let until = Instant::now() + delay;
                    while Instant::now() < until && !inner.shutdown.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        }
    });
}

impl Engine {
    /// Relais : (adresse, connecté, dernière erreur), pour l'interface.
    pub fn relay_status(&self) -> (Option<String>, bool, String) {
        let state = lock(&self.inner.relay);
        (self.inner.relay_url(), state.connected, state.last_error.clone())
    }

    /// Relève la boîte aux lettres tout de suite (tests).
    pub fn relay_poll_now(&self) -> Result<usize> {
        let url = self.inner.relay_url().ok_or_else(|| anyhow!("pas de relais"))?;
        self.inner.relay_poll(&url, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_packets_open_only_with_the_right_keys() {
        let (a, b, c) = (SecretKey::generate(&mut OsRng), SecretKey::generate(&mut OsRng), SecretKey::generate(&mut OsRng));
        let sealed = seal(&a, &b.public_key(), b"bonjour");
        assert_eq!(open(&b, &a.public_key(), &sealed).unwrap(), b"bonjour");
        // Autre destinataire, ou expéditeur usurpé : illisible.
        assert!(open(&c, &a.public_key(), &sealed).is_err());
        assert!(open(&b, &c.public_key(), &sealed).is_err());
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(open(&b, &a.public_key(), &tampered).is_err());
    }

    #[test]
    fn frames_match_the_direct_connection_format() {
        let message = Message::ChatRead { conversation: "c".into(), lamport: 7 };
        let plain = frame(&message, b"corps").unwrap();
        let len = u32::from_be_bytes([plain[0], plain[1], plain[2], plain[3]]) as usize;
        assert_eq!(&plain[4 + len..], b"corps");
        assert!(matches!(serde_json::from_slice::<Message>(&plain[4..4 + len]).unwrap(), Message::ChatRead { lamport: 7, .. }));
        assert!(!local("https://relais.exemple.fr") && local("http://127.0.0.1:8787"));
    }
}
