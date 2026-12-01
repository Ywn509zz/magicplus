//! Relais MagicPlus : boîte aux lettres pour les appareils qui ne se voient pas sur le réseau
//! local. Tout ce qu'il garde est chiffré de bout en bout par les appareils eux-mêmes : il ne
//! voit que qui écrit à qui, quand, et la taille des paquets.
//!
//! - **Appareils** : identifiés par leur clé publique X25519 (celle de MagicPlus). Pour ouvrir une
//!   session, un appareil chiffre un défi avec sa clé secrète pour la clé publique du relais
//!   (`crypto_box`) : seul le détenteur de la clé secrète y arrive. Le premier usage d'un
//!   identifiant le lie à sa clé (une autre clé est ensuite refusée).
//! - **Messages** : paquets opaques déposés pour un appareil, gardés jusqu'à son accusé de
//!   réception (30 jours au plus). Relevé par attente longue (25 s).
//! - **Médias** : fichiers déjà chiffrés, envoyés par morceaux (8 Mo : Cloudflare limite une
//!   requête à 100 Mo), lisibles seulement par leur auteur et les appareils qu'il désigne
//!   (90 jours au plus).

pub mod accounts;

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use crypto_box::{
    aead::{Aead, OsRng},
    Nonce, PublicKey, SalsaBox, SecretKey,
};
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{io::AsyncWriteExt, sync::Notify};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Paquet de message (déjà chiffré) : comme une trame de l'app.
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_BATCH: usize = 200;
/// En attente pour un appareil : au-delà, les dépôts sont refusés jusqu'à son relevé.
pub const MAX_PENDING_BYTES: i64 = 256 * 1024 * 1024;
pub const MAX_PENDING_MESSAGES: i64 = 20_000;
pub const PART_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_BLOB_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Place des médias d'un appareil (ceux pas encore expirés).
pub const MAX_STORAGE_BYTES: i64 = 5 * 1024 * 1024 * 1024;
pub const MAX_READERS: usize = 256;
pub const MESSAGE_DAYS: i64 = 30;
pub const BLOB_DAYS: i64 = 90;
const SESSION: Duration = Duration::from_secs(24 * 3600);
const CHALLENGE: Duration = Duration::from_secs(120);
const LONG_POLL_MAX: u64 = 25;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0_u8; bytes];
    OsRng.fill_bytes(&mut buffer);
    buffer.iter().map(|b| format!("{b:02x}")).collect()
}

fn valid_device_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_blob_id(id: &str) -> bool {
    id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit())
}

fn decode_key(value: &str) -> Option<PublicKey> {
    let bytes: [u8; 32] = B64.decode(value.trim()).ok()?.try_into().ok()?;
    Some(PublicKey::from(bytes))
}

// ------------------------------------------------------------------ erreurs

#[derive(Debug)]
pub struct ApiError(StatusCode, String);

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self(status, message.into())
    }
    fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(error: rusqlite::Error) -> Self {
        tracing::error!("base de données : {error}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "erreur interne")
    }
}

impl From<std::io::Error> for ApiError {
    fn from(error: std::io::Error) -> Self {
        tracing::error!("fichier : {error}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "erreur interne")
    }
}

type ApiResult<T> = Result<T, ApiError>;

// ------------------------------------------------------------------ état

pub struct Relay {
    db: Mutex<Connection>,
    blobs: PathBuf,
    secret: SecretKey,
    /// Défis en cours (en base64) → appareil et échéance (plusieurs par appareil : ses fils
    /// peuvent ouvrir une session en même temps).
    challenges: Mutex<HashMap<String, (String, Instant)>>,
    sessions: Mutex<HashMap<String, (String, Instant)>>,
    /// Réveil des relevés en attente, par appareil.
    waiters: Mutex<HashMap<String, Arc<Notify>>>,
    /// Essais de connexion ratés récents, par compte (et par appareil sur ce compte).
    failures: Mutex<HashMap<String, Vec<Instant>>>,
    /// Fichiers dont un morceau est en cours d'écriture (un seul à la fois par fichier).
    uploading: Mutex<HashSet<String>>,
}

/// Réserve l'écriture d'un fichier déposé ; libérée en fin de requête (même interrompue).
struct UploadGuard<'a> {
    relay: &'a Relay,
    id: String,
}

impl Drop for UploadGuard<'_> {
    fn drop(&mut self) {
        self.relay.uploading.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.id);
    }
}

impl Relay {
    /// Ouvre (ou crée) le relais dans `dir` : base `relais.db`, médias dans `blobs/`, clé du
    /// relais dans `cle-relais` (créée au premier démarrage, lisible par le service seul).
    pub fn open(dir: &FsPath) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(dir.join("blobs"))?;
        let key_path = dir.join("cle-relais");
        let secret = match std::fs::read(&key_path) {
            Ok(bytes) => SecretKey::from(<[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| anyhow::anyhow!("clé du relais abîmée"))?),
            Err(_) => {
                let secret = SecretKey::generate(&mut OsRng);
                std::fs::write(&key_path, secret.to_bytes())?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
                }
                secret
            }
        };
        let db = Connection::open(dir.join("relais.db"))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS devices (
                 id TEXT PRIMARY KEY, public_key TEXT NOT NULL, created INTEGER NOT NULL, last_seen INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, recipient TEXT NOT NULL, sender TEXT NOT NULL,
                 sent_ms INTEGER NOT NULL, payload BLOB NOT NULL);
             CREATE INDEX IF NOT EXISTS messages_recipient ON messages (recipient, id);
             CREATE TABLE IF NOT EXISTS blobs (
                 id TEXT PRIMARY KEY, owner TEXT NOT NULL, size INTEGER NOT NULL, received INTEGER NOT NULL,
                 next_part INTEGER NOT NULL, complete INTEGER NOT NULL, created INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS blob_readers (
                 blob TEXT NOT NULL REFERENCES blobs (id) ON DELETE CASCADE, device TEXT NOT NULL,
                 PRIMARY KEY (blob, device));",
        )?;
        db.execute_batch(accounts::SCHEMA)?;
        Ok(Arc::new(Self {
            db: Mutex::new(db),
            blobs: dir.join("blobs"),
            secret,
            challenges: Mutex::default(),
            sessions: Mutex::default(),
            waiters: Mutex::default(),
            failures: Mutex::default(),
            uploading: Mutex::default(),
        }))
    }

    pub fn public_key(&self) -> PublicKey {
        self.secret.public_key()
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn waiter(&self, device: &str) -> Arc<Notify> {
        self.waiters.lock().unwrap_or_else(|p| p.into_inner()).entry(device.to_string()).or_default().clone()
    }

    /// Appareil de la session (`Authorization: Bearer …`).
    fn device(&self, headers: &HeaderMap) -> ApiResult<String> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "session manquante"))?;
        let sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        match sessions.get(token) {
            Some((device, expires)) if *expires > Instant::now() => Ok(device.clone()),
            _ => Err(ApiError::new(StatusCode::UNAUTHORIZED, "session expirée")),
        }
    }

    /// Ménage : messages et médias expirés, défis et sessions périmés.
    pub fn cleanup(&self) -> anyhow::Result<()> {
        let now = now_ms();
        let expired: Vec<String> = {
            let db = self.db();
            db.execute("DELETE FROM messages WHERE sent_ms < ?1", params![now - MESSAGE_DAYS * 86_400_000])?;
            let mut statement = db.prepare("SELECT id FROM blobs WHERE created < ?1 OR (complete = 0 AND created < ?2)")?;
            let ids = statement
                .query_map(params![now - BLOB_DAYS * 86_400_000, now - 86_400_000], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for id in &ids {
                db.execute("DELETE FROM blobs WHERE id = ?1", params![id])?;
            }
            ids
        };
        for id in expired {
            let _ = std::fs::remove_file(self.blobs.join(&id));
        }
        let instant = Instant::now();
        self.challenges.lock().unwrap_or_else(|p| p.into_inner()).retain(|_, (_, at)| *at > instant);
        self.sessions.lock().unwrap_or_else(|p| p.into_inner()).retain(|_, (_, at)| *at > instant);
        Ok(())
    }
}

// ------------------------------------------------------------------ routes

pub fn router(relay: Arc<Relay>) -> Router {
    Router::new()
        .route("/v1/info", get(info))
        .route("/v1/auth/challenge", post(challenge))
        .route("/v1/auth/session", post(session))
        .route("/v1/messages", post(send_messages).get(fetch_messages))
        .route("/v1/messages/ack", post(ack_messages))
        .route("/v1/blobs", post(create_blob))
        .route(
            "/v1/blobs/{id}/parts/{n}",
            put(upload_part).layer(DefaultBodyLimit::max(PART_BYTES + 1024)),
        )
        .route("/v1/blobs/{id}/complete", post(complete_blob))
        .route("/v1/blobs/{id}", get(download_blob))
        .route("/v1/accounts", post(accounts::create))
        .route("/v1/accounts/{name}", get(accounts::lookup))
        .route("/v1/accounts/{name}/salt", get(accounts::salt))
        .route("/v1/accounts/{name}/login", post(accounts::login))
        .route("/v1/accounts/{name}/recover", post(accounts::recover))
        .route("/v1/accounts/{name}/devices", put(accounts::update_devices))
        .route("/v1/accounts/{name}/credentials", put(accounts::update_credentials))
        .layer(DefaultBodyLimit::max(MAX_BATCH.min(8) * MAX_MESSAGE_BYTES * 4 / 3 + 64 * 1024))
        .with_state(relay)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    version: &'static str,
    server_key: String,
    max_message_bytes: usize,
    part_bytes: usize,
    max_blob_bytes: u64,
    message_days: i64,
    blob_days: i64,
}

async fn info(State(relay): State<Arc<Relay>>) -> Json<Info> {
    Json(Info {
        version: VERSION,
        server_key: B64.encode(relay.public_key().as_bytes()),
        max_message_bytes: MAX_MESSAGE_BYTES,
        part_bytes: PART_BYTES,
        max_blob_bytes: MAX_BLOB_BYTES,
        message_days: MESSAGE_DAYS,
        blob_days: BLOB_DAYS,
    })
}

// ---- authentification

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChallengeRequest {
    device_id: String,
}

async fn challenge(State(relay): State<Arc<Relay>>, Json(request): Json<ChallengeRequest>) -> ApiResult<Json<serde_json::Value>> {
    if !valid_device_id(&request.device_id) {
        return Err(ApiError::bad("identifiant d'appareil invalide"));
    }
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut challenges = relay.challenges.lock().unwrap_or_else(|p| p.into_inner());
    if challenges.len() > 100_000 {
        return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "trop de demandes"));
    }
    let encoded = B64.encode(bytes);
    challenges.insert(encoded.clone(), (request.device_id, Instant::now() + CHALLENGE));
    Ok(Json(serde_json::json!({ "challenge": encoded })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionRequest {
    device_id: String,
    public_key: String,
    /// Le défi reçu (base64).
    challenge: String,
    /// `crypto_box(clé secrète de l'appareil → clé du relais)` de `défi ‖ identifiant`.
    nonce: String,
    proof: String,
}

/// Ce que l'appareil chiffre pour prouver qu'il détient sa clé secrète.
pub fn proof_plaintext(challenge: &[u8], device_id: &str) -> Vec<u8> {
    let mut plain = b"magicplus-relais/1:".to_vec();
    plain.extend_from_slice(challenge);
    plain.extend_from_slice(device_id.as_bytes());
    plain
}

async fn session(State(relay): State<Arc<Relay>>, Json(request): Json<SessionRequest>) -> ApiResult<Json<serde_json::Value>> {
    let refused = || ApiError::new(StatusCode::UNAUTHORIZED, "preuve refusée");
    let public = decode_key(&request.public_key).ok_or_else(|| ApiError::bad("clé publique invalide"))?;
    relay
        .challenges
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&request.challenge)
        .filter(|(device, until)| *device == request.device_id && *until > Instant::now())
        .ok_or_else(refused)?;
    let expected = B64.decode(&request.challenge).map_err(|_| refused())?;
    let nonce: [u8; 24] = B64.decode(&request.nonce).ok().and_then(|n| n.try_into().ok()).ok_or_else(refused)?;
    let proof = B64.decode(&request.proof).map_err(|_| refused())?;
    let plain = SalsaBox::new(&public, &relay.secret).decrypt(Nonce::from_slice(&nonce), proof.as_slice()).map_err(|_| refused())?;
    if plain != proof_plaintext(&expected, &request.device_id) {
        return Err(refused());
    }
    // Premier usage : l'identifiant est lié à cette clé. Ensuite, seule cette clé l'ouvre.
    {
        let db = relay.db();
        let known: Option<String> =
            db.query_row("SELECT public_key FROM devices WHERE id = ?1", params![request.device_id], |row| row.get(0)).optional()?;
        let key = B64.encode(public.as_bytes());
        match known {
            Some(stored) if stored != key => {
                return Err(ApiError::new(StatusCode::CONFLICT, "cet identifiant appartient à une autre clé"));
            }
            Some(_) => {
                db.execute("UPDATE devices SET last_seen = ?2 WHERE id = ?1", params![request.device_id, now_ms()])?;
            }
            None => {
                db.execute(
                    "INSERT INTO devices (id, public_key, created, last_seen) VALUES (?1, ?2, ?3, ?3)",
                    params![request.device_id, key, now_ms()],
                )?;
            }
        }
    }
    let token = random_hex(32);
    relay
        .sessions
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(token.clone(), (request.device_id, Instant::now() + SESSION));
    Ok(Json(serde_json::json!({ "token": token, "expiresIn": SESSION.as_secs() })))
}

// ---- messages

#[derive(Deserialize)]
struct OutgoingMessage {
    to: String,
    payload: String,
}

#[derive(Deserialize)]
struct SendRequest {
    messages: Vec<OutgoingMessage>,
}

async fn send_messages(State(relay): State<Arc<Relay>>, headers: HeaderMap, Json(request): Json<SendRequest>) -> ApiResult<Json<serde_json::Value>> {
    let sender = relay.device(&headers)?;
    if request.messages.is_empty() || request.messages.len() > MAX_BATCH {
        return Err(ApiError::bad(format!("1 à {MAX_BATCH} messages par envoi")));
    }
    let mut decoded = Vec::with_capacity(request.messages.len());
    for message in &request.messages {
        if !valid_device_id(&message.to) {
            return Err(ApiError::bad("destinataire invalide"));
        }
        let payload = B64.decode(&message.payload).map_err(|_| ApiError::bad("paquet illisible"))?;
        if payload.is_empty() || payload.len() > MAX_MESSAGE_BYTES {
            return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "paquet trop gros"));
        }
        decoded.push((message.to.clone(), payload));
    }
    let now = now_ms();
    let recipients: Vec<String> = {
        let mut db = relay.db();
        let transaction = db.transaction()?;
        for (to, payload) in &decoded {
            let known: bool = transaction.query_row("SELECT EXISTS (SELECT 1 FROM devices WHERE id = ?1)", params![to], |row| row.get(0))?;
            if !known {
                return Err(ApiError::new(StatusCode::NOT_FOUND, format!("appareil inconnu du relais : {to}")));
            }
            let (count, bytes): (i64, i64) = transaction.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(payload)), 0) FROM messages WHERE recipient = ?1",
                params![to],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if count >= MAX_PENDING_MESSAGES || bytes + payload.len() as i64 > MAX_PENDING_BYTES {
                return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, format!("boîte aux lettres pleine : {to}")));
            }
            transaction.execute(
                "INSERT INTO messages (recipient, sender, sent_ms, payload) VALUES (?1, ?2, ?3, ?4)",
                params![to, sender, now, payload],
            )?;
        }
        transaction.commit()?;
        decoded.into_iter().map(|(to, _)| to).collect()
    };
    for recipient in &recipients {
        relay.waiter(recipient).notify_waiters();
    }
    Ok(Json(serde_json::json!({ "accepted": recipients.len() })))
}

#[derive(Deserialize)]
struct FetchQuery {
    #[serde(default)]
    after: i64,
    #[serde(default)]
    wait: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IncomingMessage {
    id: i64,
    from: String,
    from_key: String,
    sent_ms: i64,
    payload: String,
}

fn pending(relay: &Relay, device: &str, after: i64) -> ApiResult<Vec<IncomingMessage>> {
    let db = relay.db();
    let mut statement = db.prepare(
        "SELECT m.id, m.sender, d.public_key, m.sent_ms, m.payload FROM messages m
         JOIN devices d ON d.id = m.sender
         WHERE m.recipient = ?1 AND m.id > ?2 ORDER BY m.id LIMIT 100",
    )?;
    let rows = statement
        .query_map(params![device, after], |row| {
            Ok(IncomingMessage {
                id: row.get(0)?,
                from: row.get(1)?,
                from_key: row.get(2)?,
                sent_ms: row.get(3)?,
                payload: B64.encode(row.get::<_, Vec<u8>>(4)?),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

async fn fetch_messages(State(relay): State<Arc<Relay>>, headers: HeaderMap, Query(query): Query<FetchQuery>) -> ApiResult<Json<serde_json::Value>> {
    let device = relay.device(&headers)?;
    let waiter = relay.waiter(&device);
    let deadline = Instant::now() + Duration::from_secs(query.wait.min(LONG_POLL_MAX));
    loop {
        // Inscrit avant de regarder : un dépôt entre les deux réveille quand même.
        let notified = waiter.notified();
        let messages = pending(&relay, &device, query.after)?;
        let left = deadline.saturating_duration_since(Instant::now());
        if !messages.is_empty() || left.is_zero() {
            return Ok(Json(serde_json::json!({ "messages": messages })));
        }
        let _ = tokio::time::timeout(left, notified).await;
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AckRequest {
    up_to: i64,
}

async fn ack_messages(State(relay): State<Arc<Relay>>, headers: HeaderMap, Json(request): Json<AckRequest>) -> ApiResult<Json<serde_json::Value>> {
    let device = relay.device(&headers)?;
    let removed = relay.db().execute("DELETE FROM messages WHERE recipient = ?1 AND id <= ?2", params![device, request.up_to])?;
    Ok(Json(serde_json::json!({ "removed": removed })))
}

// ---- médias

#[derive(Deserialize)]
struct CreateBlob {
    size: u64,
    #[serde(default)]
    readers: Vec<String>,
}

async fn create_blob(State(relay): State<Arc<Relay>>, headers: HeaderMap, Json(request): Json<CreateBlob>) -> ApiResult<Json<serde_json::Value>> {
    let owner = relay.device(&headers)?;
    if request.size == 0 || request.size > MAX_BLOB_BYTES {
        return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "taille de fichier refusée"));
    }
    if request.readers.len() > MAX_READERS || request.readers.iter().any(|r| !valid_device_id(r)) {
        return Err(ApiError::bad("lecteurs invalides"));
    }
    let id = random_hex(16);
    {
        let mut db = relay.db();
        let used: i64 = db.query_row("SELECT COALESCE(SUM(size), 0) FROM blobs WHERE owner = ?1", params![owner], |row| row.get(0))?;
        if used + request.size as i64 > MAX_STORAGE_BYTES {
            return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, "espace de stockage épuisé"));
        }
        let transaction = db.transaction()?;
        transaction.execute(
            "INSERT INTO blobs (id, owner, size, received, next_part, complete, created) VALUES (?1, ?2, ?3, 0, 0, 0, ?4)",
            params![id, owner, request.size as i64, now_ms()],
        )?;
        for reader in request.readers.iter().chain(std::iter::once(&owner)) {
            transaction.execute("INSERT OR IGNORE INTO blob_readers (blob, device) VALUES (?1, ?2)", params![id, reader])?;
        }
        transaction.commit()?;
    }
    tokio::fs::File::create(relay.blobs.join(&id)).await?;
    Ok(Json(serde_json::json!({ "blobId": id, "partBytes": PART_BYTES })))
}

async fn upload_part(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Path((id, n)): Path<(String, i64)>,
    body: Bytes,
) -> ApiResult<Json<serde_json::Value>> {
    let owner = relay.device(&headers)?;
    if !valid_blob_id(&id) {
        return Err(ApiError::bad("fichier invalide"));
    }
    // Deux envois du même morceau en même temps (nouvel essai pendant le premier) ne doivent pas
    // l'écrire deux fois : le second est refusé et l'appareil réessaie.
    if !relay.uploading.lock().unwrap_or_else(|p| p.into_inner()).insert(id.clone()) {
        return Err(ApiError::new(StatusCode::CONFLICT, "morceau déjà en cours d'envoi"));
    }
    let _guard = UploadGuard { relay: &relay, id: id.clone() };
    let (size, received, next) = {
        let db = relay.db();
        let row: Option<(String, i64, i64, i64, bool)> = db
            .query_row("SELECT owner, size, received, next_part, complete FROM blobs WHERE id = ?1", params![id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
            })
            .optional()?;
        match row {
            Some((o, size, received, next, false)) if o == owner => (size, received, next),
            Some((o, ..)) if o == owner => return Err(ApiError::new(StatusCode::CONFLICT, "fichier déjà complet")),
            _ => return Err(ApiError::new(StatusCode::NOT_FOUND, "fichier inconnu")),
        }
    };
    // Morceau déjà reçu (nouvel essai après une coupure) : rien à refaire.
    if n < next {
        return Ok(Json(serde_json::json!({ "received": received })));
    }
    if n != next || body.is_empty() || body.len() > PART_BYTES || received + body.len() as i64 > size {
        return Err(ApiError::bad("morceau inattendu"));
    }
    let mut file = tokio::fs::OpenOptions::new().append(true).open(relay.blobs.join(&id)).await?;
    file.write_all(&body).await?;
    file.flush().await?;
    let received = received + body.len() as i64;
    relay.db().execute("UPDATE blobs SET received = ?2, next_part = ?3 WHERE id = ?1", params![id, received, n + 1])?;
    Ok(Json(serde_json::json!({ "received": received })))
}

async fn complete_blob(State(relay): State<Arc<Relay>>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    let owner = relay.device(&headers)?;
    let db = relay.db();
    let row: Option<(String, i64, i64)> = db
        .query_row("SELECT owner, size, received FROM blobs WHERE id = ?1", params![id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()?;
    match row {
        Some((o, size, received)) if o == owner && size == received => {
            db.execute("UPDATE blobs SET complete = 1 WHERE id = ?1", params![id])?;
            Ok(Json(serde_json::json!({ "size": size })))
        }
        Some((o, ..)) if o == owner => Err(ApiError::bad("fichier incomplet")),
        _ => Err(ApiError::new(StatusCode::NOT_FOUND, "fichier inconnu")),
    }
}

async fn download_blob(State(relay): State<Arc<Relay>>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Response> {
    let device = relay.device(&headers)?;
    if !valid_blob_id(&id) {
        return Err(ApiError::bad("fichier invalide"));
    }
    let size: Option<i64> = relay
        .db()
        .query_row(
            "SELECT b.size FROM blobs b JOIN blob_readers r ON r.blob = b.id WHERE b.id = ?1 AND b.complete = 1 AND r.device = ?2",
            params![id, device],
            |row| row.get(0),
        )
        .optional()?;
    let size = size.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "fichier inconnu"))?;
    let file = tokio::fs::File::open(relay.blobs.join(&id)).await?;
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file));
    Ok(([(header::CONTENT_TYPE, "application/octet-stream".to_string()), (header::CONTENT_LENGTH, size.to_string())], body).into_response())
}

// ------------------------------------------------------------------ côté client (tests, app)

/// Preuve d'identité d'un appareil pour `session` : (nonce, preuve), en base64.
pub fn prove(device_secret: &SecretKey, relay_key: &PublicKey, challenge: &[u8], device_id: &str) -> (String, String) {
    use crypto_box::aead::AeadCore;
    let nonce = SalsaBox::generate_nonce(&mut OsRng);
    let sealed = SalsaBox::new(relay_key, device_secret)
        .encrypt(&nonce, proof_plaintext(challenge, device_id).as_slice())
        .expect("chiffrement");
    (B64.encode(nonce), B64.encode(sealed))
}

/// Tests (de l'app aussi) : relais en mémoire dans `dir`, sur un port libre de cette machine.
pub fn spawn_local(dir: &FsPath) -> anyhow::Result<std::net::SocketAddr> {
    let relay = Relay::open(dir)?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("écoute");
            let _ = axum::serve(listener, router(relay)).await;
        });
    });
    Ok(address)
}
