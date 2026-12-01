//! Comptes : création, connexion, secours, liste d'appareils signée, annuaire.

mod common;
use axum::http::StatusCode;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use common::*;
use crypto_box::aead::{rand_core::RngCore, OsRng};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};

fn random32() -> [u8; 32] {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

fn signed(sign: &SigningKey, username: &str, version: u64, devices: &[&Device]) -> Value {
    let list = json!({
        "username": username,
        "version": version,
        "devices": devices.iter().map(|d| json!({ "id": d.id, "publicKey": B64.encode(d.secret.public_key().as_bytes()), "name": d.id })).collect::<Vec<_>>(),
    });
    let doc = serde_json::to_vec(&list).unwrap();
    json!({ "doc": B64.encode(&doc), "sig": B64.encode(sign.sign(&doc).to_bytes()) })
}

struct Account {
    sign: SigningKey,
    auth: [u8; 32],
    recovery: [u8; 32],
}

async fn create(app: &axum::Router, device: &Device, username: &str) -> (StatusCode, Value, Account) {
    let account = Account { sign: SigningKey::from_bytes(&random32()), auth: random32(), recovery: random32() };
    let body = json!({
        "username": username,
        "salt": B64.encode([7_u8; 16]),
        "authKey": B64.encode(account.auth),
        "recoveryAuth": B64.encode(account.recovery),
        "accountKey": B64.encode(random32()),
        "signKey": B64.encode(account.sign.verifying_key().as_bytes()),
        "vault": B64.encode(b"coffre chiffre"),
        "recoveryVault": B64.encode(b"coffre de secours chiffre"),
        "devices": signed(&account.sign, username, 1, &[device]),
    });
    let (status, response) = call_json(app, "POST", "/v1/accounts", Some(&device.token), body).await;
    (status, response, account)
}

#[tokio::test]
async fn accounts_open_with_the_right_secret_only() {
    let (app, _dir) = relay();
    let pc = device(&app, "pc-de-lea").await;
    let (status, response, account) = create(&app, &pc, "lea").await;
    assert_eq!(status, StatusCode::OK, "{response}");

    // Pseudo pris, pseudo invalide, appareil qui a déjà un compte.
    let other = device(&app, "autre").await;
    assert_eq!(create(&app, &other, "lea").await.0, StatusCode::CONFLICT);
    assert_eq!(create(&app, &other, "Léa").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(create(&app, &pc, "lea2").await.0, StatusCode::CONFLICT);

    // Nouvel appareil : sel, puis connexion avec la clé de connexion.
    let mac = device(&app, "mac-de-lea").await;
    let (status, salt) = call_json(&app, "GET", "/v1/accounts/lea/salt", Some(&mac.token), Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(salt["salt"], B64.encode([7_u8; 16]));
    let (status, _) = call_json(&app, "POST", "/v1/accounts/lea/login", Some(&mac.token), json!({ "authKey": B64.encode(random32()) })).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, opened) = call_json(&app, "POST", "/v1/accounts/lea/login", Some(&mac.token), json!({ "authKey": B64.encode(account.auth) })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(opened["vault"], B64.encode(b"coffre chiffre"));
    assert_eq!(opened["version"], 1);

    // Secours : la clé de secours ouvre la copie de secours du coffre.
    let (status, rescued) = call_json(&app, "POST", "/v1/accounts/lea/recover", Some(&mac.token), json!({ "recoveryAuth": B64.encode(account.recovery) })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rescued["vault"], B64.encode(b"coffre de secours chiffre"));

    // Trop d'essais ratés : bloqué, même avec la bonne clé.
    for _ in 0..10 {
        call_json(&app, "POST", "/v1/accounts/lea/login", Some(&mac.token), json!({ "authKey": B64.encode(random32()) })).await;
    }
    let (status, _) = call_json(&app, "POST", "/v1/accounts/lea/login", Some(&mac.token), json!({ "authKey": B64.encode(account.auth) })).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn device_lists_must_be_signed_by_the_account() {
    let (app, _dir) = relay();
    let pc = device(&app, "pc-de-lea").await;
    let mac = device(&app, "mac-de-lea").await;
    let (_, _, account) = create(&app, &pc, "lea").await;

    // Le Mac s'ajoute : liste signée par la clé du compte (sortie du coffre), version suivante.
    let forged = signed(&SigningKey::from_bytes(&random32()), "lea", 2, &[&pc, &mac]);
    let (status, _) = call_json(&app, "PUT", "/v1/accounts/lea/devices", Some(&mac.token), forged).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "signature d'une autre clé");
    let (status, _) = call_json(&app, "PUT", "/v1/accounts/lea/devices", Some(&mac.token), signed(&account.sign, "lea", 1, &[&pc, &mac])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "version déjà vue");
    let (status, response) = call_json(&app, "PUT", "/v1/accounts/lea/devices", Some(&mac.token), signed(&account.sign, "lea", 2, &[&pc, &mac])).await;
    assert_eq!(status, StatusCode::OK, "{response}");

    // Annuaire : les amis voient la liste signée (et peuvent la vérifier eux-mêmes).
    let ami = device(&app, "ami").await;
    let (status, found) = call_json(&app, "GET", "/v1/accounts/lea", Some(&ami.token), Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let doc: Value = serde_json::from_slice(&B64.decode(found["devices"]["doc"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(doc["devices"].as_array().unwrap().len(), 2);
    assert_eq!(found["signKey"], B64.encode(account.sign.verifying_key().as_bytes()));
    assert_eq!(call_json(&app, "GET", "/v1/accounts/inconnu", Some(&ami.token), Value::Null).await.0, StatusCode::NOT_FOUND);

    // Mot de passe changé : seulement depuis un appareil du compte.
    let new_auth = random32();
    let credentials = json!({ "salt": B64.encode([9_u8; 16]), "authKey": B64.encode(new_auth), "vault": B64.encode(b"nouveau coffre") });
    assert_eq!(call_json(&app, "PUT", "/v1/accounts/lea/credentials", Some(&ami.token), credentials.clone()).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call_json(&app, "PUT", "/v1/accounts/lea/credentials", Some(&mac.token), credentials).await.0, StatusCode::OK);
    let (status, opened) = call_json(&app, "POST", "/v1/accounts/lea/login", Some(&ami.token), json!({ "authKey": B64.encode(new_auth) })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(opened["vault"], B64.encode(b"nouveau coffre"));
}
