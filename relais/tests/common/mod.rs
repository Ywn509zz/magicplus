//! Aides communes aux tests du relais.
#![allow(dead_code)]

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

pub struct Device {
    pub id: String,
    pub secret: SecretKey,
    pub token: String,
}

pub async fn call(app: &Router, method: &str, uri: &str, token: Option<&str>, body: Body, json: bool) -> (StatusCode, Vec<u8>) {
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

pub async fn call_json(app: &Router, method: &str, uri: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
    let (status, bytes) = call(app, method, uri, token, Body::from(body.to_string()), true).await;
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

pub async fn relay_key(app: &Router) -> PublicKey {
    let (_, info) = call_json(app, "GET", "/v1/info", None, Value::Null).await;
    let bytes: [u8; 32] = B64.decode(info["serverKey"].as_str().unwrap()).unwrap().try_into().unwrap();
    PublicKey::from(bytes)
}

pub async fn login(app: &Router, id: &str, secret: &SecretKey) -> (StatusCode, Value) {
    let key = relay_key(app).await;
    let (_, challenge) = call_json(app, "POST", "/v1/auth/challenge", None, json!({ "deviceId": id })).await;
    let challenge = B64.decode(challenge["challenge"].as_str().unwrap()).unwrap();
    let (nonce, proof) = magicplus_relais::prove(secret, &key, &challenge, id);
    let public = B64.encode(secret.public_key().as_bytes());
    call_json(app, "POST", "/v1/auth/session", None, json!({ "deviceId": id, "publicKey": public, "challenge": B64.encode(&challenge), "nonce": nonce, "proof": proof })).await
}

pub async fn device(app: &Router, id: &str) -> Device {
    let secret = SecretKey::generate(&mut OsRng);
    let (status, session) = login(app, id, &secret).await;
    assert_eq!(status, StatusCode::OK, "{session}");
    Device { id: id.into(), token: session["token"].as_str().unwrap().into(), secret }
}

pub fn relay() -> (Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let relay = magicplus_relais::Relay::open(dir.path()).unwrap();
    (magicplus_relais::router(relay), dir)
}

