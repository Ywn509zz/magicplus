//! Pièces jointes par le relais, chiffrées de bout en bout.
//!
//! Quand un membre n'est pas joignable directement, le fichier est chiffré **une fois** pour
//! toute la conversation (clé aléatoire, XChaCha20-Poly1305 par morceaux de 1 Mo, chaque morceau
//! authentifié avec son numéro et « dernier ou non » : ni réordonnable ni tronquable), déposé au
//! relais par parties de 8 Mo, lisible seulement par les appareils de la conversation. Un message
//! `chat-blob`, scellé pour chaque membre, lui donne l'identifiant et la clé ; il télécharge,
//! déchiffre, vérifie la taille et l'empreinte SHA-256, et range le fichier comme une pièce jointe
//! reçue directement.

use crate::{
    chat::SenderInfo,
    crypto,
    engine::{lock, Inner},
    protocol::{ChatLink, Message},
    relay::Outgoing,
};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use crypto_box::aead::{rand_core::RngCore, OsRng};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Write},
    path::Path,
    sync::Arc,
    thread,
};

const MAGIC: &[u8; 4] = b"MPB1";
const CHUNK: usize = 1024 * 1024;
const TAG: usize = 16;

/// Fichier déposé au relais pour une pièce jointe (partagé par tous les membres).
#[derive(Clone)]
pub(crate) struct BlobRef {
    pub blob: String,
    pub key: [u8; 32],
    pub size: u64,
    pub digest: String,
}

/// Téléchargement à faire (reçu par `chat-blob`).
pub(crate) struct BlobDownload {
    pub link: ChatLink,
    pub file_name: String,
    pub blob: BlobRef,
    pub from: String,
}

fn nonce(prefix: &[u8; 16], index: u64) -> XNonce {
    let mut bytes = [0_u8; 24];
    bytes[..16].copy_from_slice(prefix);
    bytes[16..].copy_from_slice(&index.to_be_bytes());
    *XNonce::from_slice(&bytes)
}

fn aad(index: u64, last: bool) -> [u8; 9] {
    let mut bytes = [0_u8; 9];
    bytes[..8].copy_from_slice(&index.to_be_bytes());
    bytes[8] = last as u8;
    bytes
}

/// Taille chiffrée d'un fichier de `size` octets.
pub(crate) fn cipher_size(size: u64) -> u64 {
    let chunks = size.div_ceil(CHUNK as u64).max(1);
    4 + 16 + size + chunks * TAG as u64
}

/// Chiffre `source` dans `destination`. Renvoie (clé, taille claire, SHA-256 clair en base64).
pub(crate) fn encrypt_file(source: &Path, destination: &Path) -> Result<([u8; 32], u64, String)> {
    let mut key = [0_u8; 32];
    OsRng.fill_bytes(&mut key);
    let mut prefix = [0_u8; 16];
    OsRng.fill_bytes(&mut prefix);
    let cipher = XChaCha20Poly1305::new((&key).into());
    let size = std::fs::metadata(source)?.len();
    let mut input = File::open(source).with_context(|| format!("« {} » est illisible", source.display()))?;
    let mut output = std::io::BufWriter::new(File::create(destination)?);
    output.write_all(MAGIC)?;
    output.write_all(&prefix)?;
    let mut hasher = Sha256::new();
    let chunks = size.div_ceil(CHUNK as u64).max(1);
    let mut buffer = vec![0_u8; CHUNK];
    for index in 0..chunks {
        let want = if index + 1 == chunks { (size - index * CHUNK as u64) as usize } else { CHUNK };
        input.read_exact(&mut buffer[..want]).context("fichier modifié pendant l'envoi")?;
        hasher.update(&buffer[..want]);
        let sealed = cipher
            .encrypt(&nonce(&prefix, index), Payload { msg: &buffer[..want], aad: &aad(index, index + 1 == chunks) })
            .map_err(|_| anyhow!("chiffrement"))?;
        output.write_all(&sealed)?;
    }
    output.flush()?;
    Ok((key, size, crypto::encode_key(&hasher.finalize())))
}

/// Déchiffre `source` dans `destination` et vérifie la taille et l'empreinte annoncées.
pub(crate) fn decrypt_file(source: &Path, destination: &Path, key: &[u8; 32], size: u64, digest: &str) -> Result<()> {
    if std::fs::metadata(source)?.len() != cipher_size(size) {
        bail!("fichier chiffré de taille inattendue");
    }
    let mut input = std::io::BufReader::new(File::open(source)?);
    let mut header = [0_u8; 20];
    input.read_exact(&mut header)?;
    if &header[..4] != MAGIC {
        bail!("format de fichier inconnu");
    }
    let prefix: [u8; 16] = header[4..].try_into()?;
    let cipher = XChaCha20Poly1305::new(key.into());
    let mut output = std::io::BufWriter::new(File::create(destination)?);
    let mut hasher = Sha256::new();
    let chunks = size.div_ceil(CHUNK as u64).max(1);
    let mut buffer = vec![0_u8; CHUNK + TAG];
    for index in 0..chunks {
        let plain_len = if index + 1 == chunks { (size - index * CHUNK as u64) as usize } else { CHUNK };
        input.read_exact(&mut buffer[..plain_len + TAG])?;
        let plain = cipher
            .decrypt(&nonce(&prefix, index), Payload { msg: &buffer[..plain_len + TAG], aad: &aad(index, index + 1 == chunks) })
            .map_err(|_| anyhow!("fichier altéré ou mauvaise clé"))?;
        hasher.update(&plain);
        output.write_all(&plain)?;
    }
    output.flush()?;
    if crypto::encode_key(&hasher.finalize()) != digest {
        bail!("empreinte invalide : le fichier est corrompu");
    }
    Ok(())
}

impl Inner {
    /// Dépôt (ou réemploi) du fichier chiffré d'une pièce jointe, lisible par tous les membres.
    fn relay_blob(&self, url: &str, path: &Path, link: &ChatLink) -> Result<BlobRef> {
        // Un seul dépôt à la fois : les envois vers plusieurs membres réutilisent le même.
        let _upload = self.blob_upload.lock().unwrap_or_else(|p| p.into_inner());
        let key = (link.conversation.clone(), link.attachment.clone());
        if let Some(blob) = lock(&self.relay_blobs).get(&key).cloned() {
            return Ok(blob);
        }
        let readers: Vec<String> = lock(&self.chat).members_of(&link.conversation).into_iter().map(|m| m.id).collect();
        let encrypted = self.store.dir().join("partiels").join(format!("relais-{}.chiffre", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(encrypted.parent().unwrap_or(Path::new(".")))?;
        let result = (|| -> Result<BlobRef> {
            let (blob_key, size, digest) = encrypt_file(path, &encrypted)?;
            let total = std::fs::metadata(&encrypted)?.len();
            let request = serde_json::json!({ "size": total, "readers": readers });
            let response = self.relay_call(url, "POST", "/v1/blobs", Some((request.to_string().as_bytes(), "application/json")), 30)?;
            let created: serde_json::Value = serde_json::from_slice(&response.body).unwrap_or_default();
            if response.status != 200 {
                bail!("relais : {}", created["error"].as_str().unwrap_or("dépôt refusé"));
            }
            let blob = created["blobId"].as_str().ok_or_else(|| anyhow!("dépôt refusé"))?.to_string();
            let part_bytes = created["partBytes"].as_u64().unwrap_or(8 * 1024 * 1024) as usize;
            let mut file = File::open(&encrypted)?;
            let mut buffer = vec![0_u8; part_bytes];
            let mut part = 0;
            loop {
                let mut filled = 0;
                while filled < part_bytes {
                    let read = file.read(&mut buffer[filled..])?;
                    if read == 0 {
                        break;
                    }
                    filled += read;
                }
                if filled == 0 {
                    break;
                }
                let response =
                    self.relay_call(url, "PUT", &format!("/v1/blobs/{blob}/parts/{part}"), Some((&buffer[..filled], "application/octet-stream")), 600)?;
                if response.status != 200 {
                    bail!("relais : envoi du fichier interrompu ({})", response.status);
                }
                part += 1;
            }
            let response = self.relay_call(url, "POST", &format!("/v1/blobs/{blob}/complete"), Some((b"{}", "application/json")), 30)?;
            if response.status != 200 {
                bail!("relais : fichier incomplet");
            }
            Ok(BlobRef { blob, key: blob_key, size, digest })
        })();
        let _ = std::fs::remove_file(&encrypted);
        let blob = result?;
        lock(&self.relay_blobs).insert(key, blob.clone());
        Ok(blob)
    }

    /// Envoie une pièce jointe à `member` par le relais (dépôt chiffré + clé scellée pour lui).
    pub(crate) fn relay_attachment(&self, path: &Path, file_name: &str, member: &str, link: &ChatLink) -> Result<()> {
        let url = self.relay_url().ok_or_else(|| anyhow!("pas de relais"))?;
        let member_key = lock(&self.chat).member(&link.conversation, member).map(|m| m.public_key).ok_or_else(|| anyhow!("membre inconnu"))?;
        let blob = self.relay_blob(&url, path, link)?;
        self.relay_send(vec![Outgoing {
            to: member.to_string(),
            to_key: member_key,
            message: Message::ChatBlob {
                conversation: link.conversation.clone(),
                attachment: link.attachment.clone(),
                file_name: file_name.to_string(),
                blob: blob.blob.clone(),
                key: B64.encode(blob.key),
                size: blob.size,
                digest: blob.digest.clone(),
            },
            body: Vec::new(),
        }])
    }

    /// `chat-blob` reçu : téléchargement à faire (par le fil du relais).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn receive_chat_blob(
        &self,
        sender: &SenderInfo,
        conversation: String,
        attachment: String,
        file_name: String,
        blob: String,
        key: String,
        size: u64,
        digest: String,
    ) -> Result<()> {
        let link = ChatLink { conversation, attachment };
        if !self.chat_link_allowed(sender, &link) {
            bail!("pièce jointe d'une conversation dont l'expéditeur n'est pas membre");
        }
        if blob.len() != 32 || !blob.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("fichier invalide");
        }
        let key: [u8; 32] = B64.decode(&key)?.try_into().map_err(|_| anyhow!("clé invalide"))?;
        let file_name = crate::util::sanitize_file_name(&file_name);
        // Doit correspondre au message qui annonce la pièce jointe (s'il nous est déjà parvenu).
        let announced = lock(&self.chat).attachment_info(&link.conversation, &link.attachment);
        if let Some((name, announced_size)) = announced {
            if crate::util::sanitize_file_name(&name) != file_name || announced_size != size {
                bail!("pièce jointe différente de celle annoncée dans la conversation");
            }
        }
        if self.chat_media_path(&link, &file_name).exists() {
            return Ok(()); // déjà reçue (en direct, ou par un envoi précédent)
        }
        lock(&self.blob_downloads).push(BlobDownload {
            link,
            file_name,
            blob: BlobRef { blob, key, size, digest },
            from: sender.name.clone(),
        });
        Ok(())
    }

    /// Télécharge, déchiffre, vérifie et range une pièce jointe reçue par le relais.
    fn fetch_blob(&self, url: &str, job: &BlobDownload) -> Result<()> {
        let partials = self.store.dir().join("partiels");
        std::fs::create_dir_all(&partials)?;
        let id = uuid::Uuid::new_v4();
        let encrypted = partials.join(format!("relais-{id}.chiffre"));
        let plain = partials.join(format!("relais-{id}.part"));
        let result = (|| -> Result<()> {
            let status = self.relay_download(url, &format!("/v1/blobs/{}", job.blob.blob), &encrypted)?;
            if status != 200 {
                bail!("relais : fichier indisponible ({status})");
            }
            decrypt_file(&encrypted, &plain, &job.blob.key, job.blob.size, &job.blob.digest)?;
            let destination = self.chat_media_path(&job.link, &job.file_name);
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _ = std::fs::remove_file(&destination);
            std::fs::rename(&plain, &destination).or_else(|_| std::fs::copy(&plain, &destination).map(|_| ()))?;
            Ok(())
        })();
        let _ = std::fs::remove_file(&encrypted);
        let _ = std::fs::remove_file(&plain);
        result?;
        self.chat_changed();
        self.touch();
        self.set_status(format!("« {} » reçu de {} par Internet", job.file_name, job.from));
        Ok(())
    }
}

/// Téléchargements en attente : lancés en arrière-plan (un fil par fichier), un nouvel essai
/// étant fait plus tard en cas d'échec.
pub(crate) fn run_blob_downloads(inner: &Arc<Inner>, url: &str) {
    let jobs: Vec<BlobDownload> = std::mem::take(&mut *lock(&inner.blob_downloads));
    for job in jobs {
        let key = job.blob.blob.clone();
        if !lock(&inner.blob_fetching).insert(key.clone()) {
            continue;
        }
        let worker = inner.clone();
        let url = url.to_string();
        thread::spawn(move || {
            let result = worker.fetch_blob(&url, &job);
            lock(&worker.blob_fetching).remove(&key);
            if let Err(error) = result {
                eprintln!("[relais] « {} » : {error} ; nouvel essai plus tard", job.file_name);
                lock(&worker.blob_downloads).push(job);
            }
        });
    }
}

/// Pour `Inner` : fichiers déjà déposés, téléchargements à faire et en cours.
pub(crate) type RelayBlobs = HashMap<(String, String), BlobRef>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_round_trip_and_tampering_is_detected() {
        let dir = std::env::temp_dir().join(format!("magicplus-blob-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for size in [0_usize, 10, CHUNK, CHUNK + 1, 3 * CHUNK - 5] {
            let source = dir.join(format!("clair-{size}"));
            let content: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
            std::fs::write(&source, &content).unwrap();
            let sealed = dir.join(format!("chiffre-{size}"));
            let (key, plain_size, digest) = encrypt_file(&source, &sealed).unwrap();
            assert_eq!(plain_size, size as u64);
            assert_eq!(std::fs::metadata(&sealed).unwrap().len(), cipher_size(size as u64));
            let back = dir.join(format!("retour-{size}"));
            decrypt_file(&sealed, &back, &key, plain_size, &digest).unwrap();
            assert_eq!(std::fs::read(&back).unwrap(), content);

            // Un octet changé, une mauvaise clé : refusé.
            let mut bytes = std::fs::read(&sealed).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            std::fs::write(&sealed, &bytes).unwrap();
            assert!(decrypt_file(&sealed, &back, &key, plain_size, &digest).is_err());
            bytes[last] ^= 1;
            std::fs::write(&sealed, &bytes).unwrap();
            assert!(decrypt_file(&sealed, &back, &[9; 32], plain_size, &digest).is_err());
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
