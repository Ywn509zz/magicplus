//! Comptes MagicPlus : un pseudo, plusieurs appareils, un coffre chiffré.
//!
//! Le relais ne voit jamais le mot de passe ni ce qu'il protège :
//! - l'appareil dérive du mot de passe (Argon2id, avec le sel du compte) une **clé de connexion**
//!   et une **clé de coffre** ; le relais ne garde qu'une empreinte de la clé de connexion ;
//! - le **coffre** (clés du compte : identité, signature, historique) est chiffré par l'appareil
//!   avec la clé de coffre ; une copie l'est avec la **clé de secours** (à noter à la création) ;
//! - la **liste des appareils** du compte est signée (Ed25519) avec la clé de signature du compte,
//!   qui est dans le coffre : le relais la vérifie, et les amis aussi (un relais malveillant ne
//!   peut pas y glisser un appareil).

use crate::{now_ms, valid_device_id, ApiError, ApiResult, Relay};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub const MAX_VAULT_BYTES: usize = 64 * 1024;
pub const MAX_DEVICES: usize = 32;
/// Essais de connexion ratés tolérés par appareil et par compte sur `FAILURE_WINDOW`.
const MAX_FAILURES: usize = 10;
/// Tous appareils confondus : borne les essais en masse sans qu'un inconnu puisse bloquer le
/// compte avec quelques essais (il lui faudrait en faire autant en continu).
const MAX_ACCOUNT_FAILURES: usize = 200;
const FAILURE_WINDOW: Duration = Duration::from_secs(15 * 60);

pub const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS accounts (
        username TEXT PRIMARY KEY, salt BLOB NOT NULL, auth_hash BLOB NOT NULL, recovery_hash BLOB NOT NULL,
        account_key TEXT NOT NULL, sign_key TEXT NOT NULL, vault BLOB NOT NULL, recovery_vault BLOB NOT NULL,
        devices_doc BLOB NOT NULL, devices_sig BLOB NOT NULL, devices_version INTEGER NOT NULL, created INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS account_devices (device TEXT PRIMARY KEY, username TEXT NOT NULL);";

/// Pseudo : 3 à 32 caractères, lettres minuscules sans accent, chiffres, `_` et `.`.
pub fn valid_username(name: &str) -> bool {
    (3..=32).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.')
        && !name.starts_with('.')
        && !name.ends_with('.')
}

fn hash(label: &str, secret: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(label.as_bytes());
    hasher.update(secret);
    hasher.finalize().to_vec()
}

/// Comparaison en temps constant (empreintes de même longueur).
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn b64(value: &str, what: &str) -> ApiResult<Vec<u8>> {
    B64.decode(value.trim()).map_err(|_| ApiError::bad(format!("{what} illisible")))
}

fn key32(value: &str, what: &str) -> ApiResult<[u8; 32]> {
    b64(value, what)?.try_into().map_err(|_| ApiError::bad(format!("{what} : 32 octets attendus")))
}

/// Liste des appareils d'un compte (document signé).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceList {
    pub username: String,
    pub version: u64,
    pub devices: Vec<AccountDevice>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountDevice {
    pub id: String,
    pub public_key: String,
    #[serde(default)]
    pub name: String,
}

/// Document signé tel qu'échangé : octets JSON exacts et signature, en base64.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SignedDevices {
    pub doc: String,
    pub sig: String,
}

impl Relay {
    /// Vérifie un document d'appareils : signature du compte, pseudo, version, appareils connus
    /// du relais avec ces clés-là. Renvoie la liste et les octets (document, signature).
    fn check_devices(&self, signed: &SignedDevices, username: &str, sign_key: &str, after: u64) -> ApiResult<(DeviceList, Vec<u8>, Vec<u8>)> {
        let doc = b64(&signed.doc, "liste d'appareils")?;
        let sig = b64(&signed.sig, "signature")?;
        let key = VerifyingKey::from_bytes(&key32(sign_key, "clé de signature")?).map_err(|_| ApiError::bad("clé de signature invalide"))?;
        let signature = Signature::from_slice(&sig).map_err(|_| ApiError::bad("signature invalide"))?;
        key.verify(&doc, &signature).map_err(|_| ApiError::new(StatusCode::FORBIDDEN, "signature de la liste d'appareils refusée"))?;
        let list: DeviceList = serde_json::from_slice(&doc).map_err(|_| ApiError::bad("liste d'appareils illisible"))?;
        if list.username != username || list.version <= after || list.devices.is_empty() || list.devices.len() > MAX_DEVICES {
            return Err(ApiError::bad("liste d'appareils inattendue"));
        }
        let db = self.db();
        for device in &list.devices {
            if !valid_device_id(&device.id) {
                return Err(ApiError::bad("appareil invalide"));
            }
            let known: Option<String> =
                db.query_row("SELECT public_key FROM devices WHERE id = ?1", params![device.id], |row| row.get(0)).optional()?;
            if known.as_deref() != Some(device.public_key.as_str()) {
                return Err(ApiError::bad(format!("appareil inconnu du relais : {}", device.id)));
            }
            let owner: Option<String> =
                db.query_row("SELECT username FROM account_devices WHERE device = ?1", params![device.id], |row| row.get(0)).optional()?;
            if owner.as_deref().is_some_and(|owner| owner != username) {
                return Err(ApiError::new(StatusCode::CONFLICT, format!("l'appareil {} appartient à un autre compte", device.id)));
            }
        }
        Ok((list, doc, sig))
    }

    /// Enregistre la liste d'appareils (et à qui appartient chaque appareil).
    fn store_devices(&self, username: &str, list: &DeviceList, doc: &[u8], sig: &[u8]) -> ApiResult<()> {
        let mut db = self.db();
        let transaction = db.transaction()?;
        transaction.execute(
            "UPDATE accounts SET devices_doc = ?2, devices_sig = ?3, devices_version = ?4 WHERE username = ?1",
            params![username, doc, sig, list.version as i64],
        )?;
        transaction.execute("DELETE FROM account_devices WHERE username = ?1", params![username])?;
        for device in &list.devices {
            transaction.execute("INSERT INTO account_devices (device, username) VALUES (?1, ?2)", params![device.id, username])?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Trop d'essais ratés récemment, depuis cet appareil ou en tout pour ce compte ?
    fn too_many_failures(&self, username: &str, device: &str) -> bool {
        let mut failures = self.failures.lock().unwrap_or_else(|p| p.into_inner());
        failures.retain(|_, list| {
            list.retain(|at| at.elapsed() < FAILURE_WINDOW);
            !list.is_empty()
        });
        let count = |key: &str| failures.get(key).map_or(0, Vec::len);
        count(&failure_key(username, device)) >= MAX_FAILURES || count(username) >= MAX_ACCOUNT_FAILURES
    }

    fn note_failure(&self, username: &str, device: &str) {
        let mut failures = self.failures.lock().unwrap_or_else(|p| p.into_inner());
        failures.entry(username.to_string()).or_default().push(Instant::now());
        failures.entry(failure_key(username, device)).or_default().push(Instant::now());
    }

    /// Oublie les essais ratés du compte (identifiants changés).
    fn forget_failures(&self, username: &str) {
        let prefix = failure_key(username, "");
        self.failures.lock().unwrap_or_else(|p| p.into_inner()).retain(|key, _| key != username && !key.starts_with(&prefix));
    }

    /// Le compte dont fait partie l'appareil de la session.
    fn account_of(&self, device: &str) -> ApiResult<Option<String>> {
        Ok(self.db().query_row("SELECT username FROM account_devices WHERE device = ?1", params![device], |row| row.get(0)).optional()?)
    }
}

/// Clé des essais ratés d'un appareil sur un compte (les pseudos n'ont pas de saut de ligne).
fn failure_key(username: &str, device: &str) -> String {
    format!("{username}\n{device}")
}

// ------------------------------------------------------------------ routes

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAccount {
    username: String,
    salt: String,
    auth_key: String,
    recovery_auth: String,
    account_key: String,
    sign_key: String,
    vault: String,
    recovery_vault: String,
    devices: SignedDevices,
}

pub async fn create(State(relay): State<Arc<Relay>>, headers: HeaderMap, Json(request): Json<CreateAccount>) -> ApiResult<Json<serde_json::Value>> {
    let device = relay.device(&headers)?;
    if !valid_username(&request.username) {
        return Err(ApiError::bad("pseudo invalide : 3 à 32 lettres minuscules sans accent, chiffres, _ ou ."));
    }
    let salt = b64(&request.salt, "sel")?;
    let auth = key32(&request.auth_key, "clé de connexion")?;
    let recovery = key32(&request.recovery_auth, "clé de secours")?;
    key32(&request.account_key, "clé du compte")?;
    let vault = b64(&request.vault, "coffre")?;
    let recovery_vault = b64(&request.recovery_vault, "coffre de secours")?;
    if salt.len() != 16 || vault.len() > MAX_VAULT_BYTES || recovery_vault.len() > MAX_VAULT_BYTES {
        return Err(ApiError::bad("compte invalide"));
    }
    if relay.account_of(&device)?.is_some() {
        return Err(ApiError::new(StatusCode::CONFLICT, "cet appareil a déjà un compte"));
    }
    let (list, doc, sig) = relay.check_devices(&request.devices, &request.username, &request.sign_key, 0)?;
    if !list.devices.iter().any(|d| d.id == device) {
        return Err(ApiError::bad("l'appareil qui crée le compte doit en faire partie"));
    }
    {
        let db = relay.db();
        let exists: bool = db.query_row("SELECT EXISTS (SELECT 1 FROM accounts WHERE username = ?1)", params![request.username], |row| row.get(0))?;
        if exists {
            return Err(ApiError::new(StatusCode::CONFLICT, "ce pseudo est déjà pris"));
        }
        db.execute(
            "INSERT INTO accounts (username, salt, auth_hash, recovery_hash, account_key, sign_key, vault, recovery_vault,
                                   devices_doc, devices_sig, devices_version, created)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                request.username,
                salt,
                hash("magicplus-auth", &auth),
                hash("magicplus-recovery", &recovery),
                request.account_key,
                request.sign_key,
                vault,
                recovery_vault,
                doc,
                sig,
                list.version as i64,
                now_ms()
            ],
        )?;
    }
    relay.store_devices(&request.username, &list, &doc, &sig)?;
    Ok(Json(serde_json::json!({ "username": request.username })))
}

pub async fn salt(State(relay): State<Arc<Relay>>, headers: HeaderMap, Path(username): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    relay.device(&headers)?;
    let salt: Option<Vec<u8>> = relay.db().query_row("SELECT salt FROM accounts WHERE username = ?1", params![username], |row| row.get(0)).optional()?;
    let salt = salt.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "compte inconnu"))?;
    Ok(Json(serde_json::json!({ "salt": B64.encode(salt) })))
}

/// Empreintes, clés publiques, coffres et liste d'appareils d'un compte (une ligne de la base).
type AccountRow = (Vec<u8>, Vec<u8>, String, String, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, i64);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Opened {
    username: String,
    account_key: String,
    sign_key: String,
    vault: String,
    devices: SignedDevices,
    version: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Secret {
    #[serde(default)]
    auth_key: String,
    #[serde(default)]
    recovery_auth: String,
}

/// Connexion (clé de connexion) ou secours (clé de secours) : renvoie le coffre correspondant.
async fn open(relay: Arc<Relay>, headers: HeaderMap, username: String, request: Secret, recovery: bool) -> ApiResult<Json<serde_json::Value>> {
    let device = relay.device(&headers)?;
    if relay.too_many_failures(&username, &device) {
        return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "trop d'essais : réessayez dans un quart d'heure"));
    }
    let row: Option<AccountRow> = relay
        .db()
        .query_row(
            "SELECT auth_hash, recovery_hash, account_key, sign_key, vault, recovery_vault, devices_doc, devices_sig, devices_version
             FROM accounts WHERE username = ?1",
            params![username],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)),
        )
        .optional()?;
    let refused = || ApiError::new(StatusCode::UNAUTHORIZED, "pseudo ou mot de passe incorrect");
    let Some((auth_hash, recovery_hash, account_key, sign_key, vault, recovery_vault, doc, sig, version)) = row else {
        relay.note_failure(&username, &device);
        return Err(refused());
    };
    let ok = if recovery {
        same(&hash("magicplus-recovery", &key32(&request.recovery_auth, "clé de secours")?), &recovery_hash)
    } else {
        same(&hash("magicplus-auth", &key32(&request.auth_key, "clé de connexion")?), &auth_hash)
    };
    if !ok {
        relay.note_failure(&username, &device);
        return Err(refused());
    }
    let opened = Opened {
        username,
        account_key,
        sign_key,
        vault: B64.encode(if recovery { recovery_vault } else { vault }),
        devices: SignedDevices { doc: B64.encode(doc), sig: B64.encode(sig) },
        version: version as u64,
    };
    Ok(Json(serde_json::to_value(opened).unwrap_or_default()))
}

pub async fn login(State(relay): State<Arc<Relay>>, headers: HeaderMap, Path(username): Path<String>, Json(request): Json<Secret>) -> ApiResult<Json<serde_json::Value>> {
    open(relay, headers, username, request, false).await
}

pub async fn recover(State(relay): State<Arc<Relay>>, headers: HeaderMap, Path(username): Path<String>, Json(request): Json<Secret>) -> ApiResult<Json<serde_json::Value>> {
    open(relay, headers, username, request, true).await
}

/// Nouvelle liste d'appareils (ajout d'un appareil à la connexion, retrait…), envoyée par un
/// appareil du compte ou celui qui s'y ajoute ; la signature prouve qu'il a ouvert le coffre.
pub async fn update_devices(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Path(username): Path<String>,
    Json(signed): Json<SignedDevices>,
) -> ApiResult<Json<serde_json::Value>> {
    let device = relay.device(&headers)?;
    let row: Option<(String, i64)> = relay
        .db()
        .query_row("SELECT sign_key, devices_version FROM accounts WHERE username = ?1", params![username], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let (sign_key, version) = row.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "compte inconnu"))?;
    let (list, doc, sig) = relay.check_devices(&signed, &username, &sign_key, version as u64)?;
    // Un appareil du compte (qui peut s'en retirer), ou celui qui s'y ajoute à la connexion.
    let member = relay.account_of(&device)?.as_deref() == Some(username.as_str());
    if !member && !list.devices.iter().any(|d| d.id == device) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "seul un appareil du compte peut changer sa liste"));
    }
    relay.store_devices(&username, &list, &doc, &sig)?;
    Ok(Json(serde_json::json!({ "version": list.version })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Credentials {
    salt: String,
    auth_key: String,
    vault: String,
    /// Facultatif : nouvelle clé de secours (et sa copie du coffre).
    #[serde(default)]
    recovery_auth: String,
    #[serde(default)]
    recovery_vault: String,
}

/// Nouveau mot de passe (et éventuellement nouvelle clé de secours), depuis un appareil du compte.
pub async fn update_credentials(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Path(username): Path<String>,
    Json(request): Json<Credentials>,
) -> ApiResult<Json<serde_json::Value>> {
    let device = relay.device(&headers)?;
    if relay.account_of(&device)?.as_deref() != Some(username.as_str()) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "seul un appareil du compte peut changer son mot de passe"));
    }
    let salt = b64(&request.salt, "sel")?;
    let auth = key32(&request.auth_key, "clé de connexion")?;
    let vault = b64(&request.vault, "coffre")?;
    if salt.len() != 16 || vault.len() > MAX_VAULT_BYTES {
        return Err(ApiError::bad("coffre invalide"));
    }
    let db = relay.db();
    db.execute(
        "UPDATE accounts SET salt = ?2, auth_hash = ?3, vault = ?4 WHERE username = ?1",
        params![username, salt, hash("magicplus-auth", &auth), vault],
    )?;
    if !request.recovery_auth.is_empty() {
        let recovery = key32(&request.recovery_auth, "clé de secours")?;
        let recovery_vault = b64(&request.recovery_vault, "coffre de secours")?;
        if recovery_vault.len() > MAX_VAULT_BYTES {
            return Err(ApiError::bad("coffre invalide"));
        }
        db.execute(
            "UPDATE accounts SET recovery_hash = ?2, recovery_vault = ?3 WHERE username = ?1",
            params![username, hash("magicplus-recovery", &recovery), recovery_vault],
        )?;
    }
    drop(db);
    relay.forget_failures(&username);
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Annuaire : clés publiques du compte et liste signée de ses appareils (pour l'ajouter en ami).
pub async fn lookup(State(relay): State<Arc<Relay>>, headers: HeaderMap, Path(username): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    relay.device(&headers)?;
    let row: Option<(String, String, Vec<u8>, Vec<u8>)> = relay
        .db()
        .query_row(
            "SELECT account_key, sign_key, devices_doc, devices_sig FROM accounts WHERE username = ?1",
            params![username],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (account_key, sign_key, doc, sig) = row.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "aucun compte à ce pseudo"))?;
    Ok(Json(serde_json::json!({
        "username": username,
        "accountKey": account_key,
        "signKey": sign_key,
        "devices": { "doc": B64.encode(doc), "sig": B64.encode(sig) },
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usernames() {
        assert!(valid_username("lea.martin_2"));
        assert!(!valid_username("Léa") && !valid_username("ab") && !valid_username(".lea") && !valid_username("a b c"));
    }
}
