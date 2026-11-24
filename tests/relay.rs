//! Relais : deux appareils associés qui ne se voient plus sur le réseau local se parlent par le
//! relais (en mémoire), chiffré de bout en bout, avec accusés de réception et de lecture.

use magicplus_core::{Config, Engine, MessageStatus};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU16, Ordering},
    thread,
    time::{Duration, Instant},
};

static NEXT_PORT: AtomicU16 = AtomicU16::new(49100);

fn wait_for(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if condition() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("délai dépassé : {what}");
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("magicplus-relay-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config(dir: &Path, extra: Option<u16>, relay: Option<SocketAddr>) -> (Config, u16) {
    let base = NEXT_PORT.fetch_add(2, Ordering::SeqCst);
    let mut config = Config::new(dir.join("data"), base, base + 1);
    config.extra_targets = extra.map(|port| vec![SocketAddr::from(([127, 0, 0, 1], port))]).unwrap_or_default();
    config.retry_delay = Duration::from_millis(500);
    config.relay_url = relay.map(|address| format!("http://{address}"));
    (config, base)
}

fn sees(engine: &Engine, name: &str) -> Option<String> {
    engine.snapshot().peers.into_iter().find(|p| p.name == name && p.online).map(|p| p.id)
}

#[test]
fn messages_go_through_the_relay_when_devices_cannot_see_each_other() {
    let relay = magicplus_relais::spawn_local(&temp_dir("serveur")).unwrap();
    let (a_dir, b_dir) = (temp_dir("a"), temp_dir("b"));

    // 1. Association sur le réseau local (ici : en direct sur cette machine).
    let a_port = NEXT_PORT.load(Ordering::SeqCst);
    let (a_config, _) = config(&a_dir, Some(a_port + 2), None);
    let (b_config, _) = config(&b_dir, Some(a_port), None);
    let a = Engine::start(a_config).unwrap();
    let b = Engine::start(b_config).unwrap();
    a.set_device_name("Machine A").unwrap();
    b.set_device_name("Machine B").unwrap();
    wait_for("A voit B", Duration::from_secs(10), || sees(&a, "Machine B").is_some());
    wait_for("B voit A", Duration::from_secs(10), || sees(&b, "Machine A").is_some());
    let (a_id, b_id) = (sees(&b, "Machine A").unwrap(), sees(&a, "Machine B").unwrap());
    a.trust(&b_id).unwrap();
    b.trust(&a_id).unwrap();
    a.shutdown();
    b.shutdown();
    thread::sleep(Duration::from_millis(800));

    // 2. Plus de réseau commun : autres ports, aucune annonce l'un vers l'autre. Seul le relais.
    let a = Engine::start(config(&a_dir, None, Some(relay)).0).unwrap();
    let b = Engine::start(config(&b_dir, None, Some(relay)).0).unwrap();
    // Chacun ouvre sa session au relais (première relève) avant qu'on lui écrive.
    wait_for("A connecté au relais", Duration::from_secs(15), || a.relay_status().1);
    wait_for("B connecté au relais", Duration::from_secs(15), || b.relay_status().1);
    assert!(sees(&a, "Machine B").is_none(), "ils ne doivent plus se voir");

    let conversation = b.open_direct(&a_id).unwrap();
    b.send_chat(&conversation, "Salut par Internet 🌍", None, &[]).unwrap();
    wait_for("A reçoit le message par le relais", Duration::from_secs(40), || {
        a.messages(&conversation, 50).iter().any(|m| m.text == "Salut par Internet 🌍")
    });
    // L'accusé de réception revient à B par le relais : « Distribué ».
    wait_for("B voit « distribué »", Duration::from_secs(40), || {
        b.messages(&conversation, 50).iter().any(|m| m.text == "Salut par Internet 🌍" && m.status == MessageStatus::Delivered)
    });

    // Réponse dans l'autre sens.
    a.send_chat(&conversation, "Bien reçu", None, &[]).unwrap();
    wait_for("B reçoit la réponse", Duration::from_secs(40), || b.messages(&conversation, 50).iter().any(|m| m.text == "Bien reçu"));

    a.shutdown();
    b.shutdown();
}
