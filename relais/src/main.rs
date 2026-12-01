//! Relais MagicPlus. Écoute en local seulement (Cloudflare Tunnel le relie à Internet).
//!
//! - `MAGICPLUS_RELAIS_DATA` : dossier des données (défaut `/srv/magicplus/data`).
//! - `MAGICPLUS_RELAIS_BIND` : adresse d'écoute (défaut `127.0.0.1:8787`).

use std::{net::SocketAddr, path::PathBuf, time::Duration};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,tower_http=warn".into()))
        .init();
    let dir = PathBuf::from(std::env::var("MAGICPLUS_RELAIS_DATA").unwrap_or_else(|_| "/srv/magicplus/data".into()));
    let bind: SocketAddr = std::env::var("MAGICPLUS_RELAIS_BIND").unwrap_or_else(|_| "127.0.0.1:8787".into()).parse()?;
    let relay = magicplus_relais::Relay::open(&dir)?;
    tracing::info!("relais MagicPlus {} sur {bind}, données dans {}", magicplus_relais::VERSION, dir.display());

    let cleaner = relay.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tick.tick().await;
            if let Err(error) = cleaner.cleanup() {
                tracing::warn!("ménage : {error}");
            }
        }
    });

    let app = magicplus_relais::router(relay).layer(tower_http::trace::TraceLayer::new_for_http());
    let listener = tokio::net::TcpListener::bind(bind).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
