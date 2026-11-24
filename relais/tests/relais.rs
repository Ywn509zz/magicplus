//! Relais de bout en bout, sans réseau : requêtes envoyées directement au routeur.

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use crypto_box::{aead::OsRng, PublicKey, SecretKey};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

struct Device {
    id: String,
    secret: SecretKey,
    token: String,
}

async fn call(app: &Router, method: &str, uri: &str, token: Option<&str>, body: Body, json: bool) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(uri);
    if json {
        request = request.header("content-type", "application/json");
    }
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    (status, response.into_body().collect().await.unwrap().to_bytes().to_vec())
}

async fn call_json(app: &Router, method: &str, uri: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
    let (status, bytes) = call(app, method, uri, token, Body::from(body.to_string()), true).await;
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn relay_key(app: &Router) -> PublicKey {
    let (_, info) = call_json(app, "GET", "/v1/info", None, Value::Null).await;
    let bytes: [u8; 32] = B64.decode(info["serverKey"].as_str().unwrap()).unwrap().try_into().unwrap();
    PublicKey::from(bytes)
}

async fn login(app: &Router, id: &str, secret: &SecretKey) -> (StatusCode, Value) {
    let key = relay_key(app).await;
    let (_, challenge) = call_json(app, "POST", "/v1/auth/challenge", None, json!({ "deviceId": id })).await;
    let challenge = B64.decode(challenge["challenge"].as_str().unwrap()).unwrap();
    let (nonce, proof) = magicplus_relais::prove(secret, &key, &challenge, id);
    let public = B64.encode(secret.public_key().as_bytes());
    call_json(app, "POST", "/v1/auth/session", None, json!({ "deviceId": id, "publicKey": public, "nonce": nonce, "proof": proof })).await
}

async fn device(app: &Router, id: &str) -> Device {
    let secret = SecretKey::generate(&mut OsRng);
    let (status, session) = login(app, id, &secret).await;
    assert_eq!(status, StatusCode::OK, "{session}");
    Device { id: id.into(), token: session["token"].as_str().unwrap().into(), secret }
}

fn relay() -> (Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let relay = magicplus_relais::Relay::open(dir.path()).unwrap();
    (magicplus_relais::router(relay), dir)
}

#[tokio::test]
async fn sessions_need_the_secret_key_and_bind_the_id() {
    let (app, _dir) = relay();
    let a = device(&app, "appareil-a").await;

    // Mauvaise clé secrète pour la clé publique annoncée : refusé.
    let key = relay_key(&app).await;
    let (_, challenge) = call_json(&app, "POST", "/v1/auth/challenge", None, json!({ "deviceId": "appareil-x" })).await;
    let challenge = B64.decode(challenge["challenge"].as_str().unwrap()).unwrap();
    let (nonce, proof) = magicplus_relais::prove(&SecretKey::generate(&mut OsRng), &key, &challenge, "appareil-x");
    let other = B64.encode(SecretKey::generate(&mut OsRng).public_key().as_bytes());
    let (status, _) =
        call_json(&app, "POST", "/v1/auth/session", None, json!({ "deviceId": "appareil-x", "publicKey": other, "nonce": nonce, "proof": proof })).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Le même identifiant avec une autre clé : refusé ; avec la sienne : accepté.
    let (status, _) = login(&app, "appareil-a", &SecretKey::generate(&mut OsRng)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = login(&app, "appareil-a", &a.secret).await;
    assert_eq!(status, StatusCode::OK);

    // Sans session : refusé.
    let (status, _) = call_json(&app, "GET", "/v1/messages", None, Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn mailbox_keeps_messages_until_acknowledged() {
    let (app, _dir) = relay();
    let a = device(&app, "appareil-a").await;
    let b = device(&app, "appareil-b").await;

    let payload = B64.encode(b"paquet chiffre opaque");
    let (status, _) = call_json(&app, "POST", "/v1/messages", Some(&a.token), json!({ "messages": [{ "to": "inconnu", "payload": payload }] })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, sent) =
        call_json(&app, "POST", "/v1/messages", Some(&a.token), json!({ "messages": [{ "to": b.id, "payload": payload }, { "to": b.id, "payload": payload }] }))
            .await;
    assert_eq!(status, StatusCode::OK, "{sent}");

    let (_, inbox) = call_json(&app, "GET", "/v1/messages?after=0", Some(&b.token), Value::Null).await;
    let messages = inbox["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["from"], "appareil-a");
    assert_eq!(messages[0]["fromKey"], B64.encode(a.secret.public_key().as_bytes()));
    assert_eq!(messages[0]["payload"], payload);
    // Rien pour A.
    let (_, inbox_a) = call_json(&app, "GET", "/v1/messages", Some(&a.token), Value::Null).await;
    assert!(inbox_a["messages"].as_array().unwrap().is_empty());

    // Accusé de réception du premier : il reste le second.
    let first = messages[0]["id"].as_i64().unwrap();
    call_json(&app, "POST", "/v1/messages/ack", Some(&b.token), json!({ "upTo": first })).await;
    let (_, inbox) = call_json(&app, "GET", "/v1/messages", Some(&b.token), Value::Null).await;
    assert_eq!(inbox["messages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn long_poll_wakes_up_when_a_message_arrives() {
    let (app, _dir) = relay();
    let a = device(&app, "appareil-a").await;
    let b = device(&app, "appareil-b").await;
    let waiting = {
        let app = app.clone();
        let token = b.token.clone();
        tokio::spawn(async move { call_json(&app, "GET", "/v1/messages?wait=20", Some(&token), Value::Null).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    call_json(&app, "POST", "/v1/messages", Some(&a.token), json!({ "messages": [{ "to": b.id, "payload": B64.encode(b"x") }] })).await;
    let (_, inbox) = waiting.await.unwrap();
    assert_eq!(inbox["messages"].as_array().unwrap().len(), 1);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test]
async fn blobs_are_uploaded_in_parts_and_readable_by_readers_only() {
    let (app, _dir) = relay();
    let a = device(&app, "appareil-a").await;
    let b = device(&app, "appareil-b").await;
    let c = device(&app, "appareil-c").await;

    let content: Vec<u8> = (0..20_000_u32).flat_map(|i| i.to_le_bytes()).collect();
    let (status, created) = call_json(&app, "POST", "/v1/blobs", Some(&a.token), json!({ "size": content.len(), "readers": [b.id] })).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = created["blobId"].as_str().unwrap().to_string();

    // Pas encore complet : illisible.
    let (status, _) = call(&app, "GET", &format!("/v1/blobs/{id}"), Some(&b.token), Body::empty(), false).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (first, second) = content.split_at(30_000);
    for (n, part) in [first, second].into_iter().enumerate() {
        let (status, _) = call(&app, "PUT", &format!("/v1/blobs/{id}/parts/{n}"), Some(&a.token), Body::from(part.to_vec()), false).await;
        assert_eq!(status, StatusCode::OK);
    }
    // Morceau renvoyé après une coupure : accepté sans rien changer.
    let (status, _) = call(&app, "PUT", &format!("/v1/blobs/{id}/parts/0"), Some(&a.token), Body::from(first.to_vec()), false).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call_json(&app, "POST", &format!("/v1/blobs/{id}/complete"), Some(&a.token), Value::Null).await;
    assert_eq!(status, StatusCode::OK);

    let (status, downloaded) = call(&app, "GET", &format!("/v1/blobs/{id}"), Some(&b.token), Body::empty(), false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(downloaded, content);
    let (status, _) = call(&app, "GET", &format!("/v1/blobs/{id}"), Some(&c.token), Body::empty(), false).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "C n'est pas lecteur");
    // Seul l'auteur écrit.
    let (status, _) = call(&app, "PUT", &format!("/v1/blobs/{id}/parts/2"), Some(&b.token), Body::from(vec![1]), false).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
