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

fn device_with_relay(label: &str, relay: SocketAddr) -> Engine {
    let dir = temp_dir(label);
    let engine = Engine::start(config(&dir, None, Some(relay)).0).unwrap();
    engine.set_device_name(label).unwrap();
    engine
}

#[test]
fn accounts_work_across_devices_with_password_and_recovery_key() {
    let relay = magicplus_relais::spawn_local(&temp_dir("serveur-comptes")).unwrap();
    let pc = device_with_relay("PC de Léa", relay);
    let mac = device_with_relay("Mac de Léa", relay);
    let portable = device_with_relay("Portable de Léa", relay);

    // Création sur le PC : clé de secours de 32 caractères.
    assert!(pc.create_account("Léa", "motdepasse123").is_err(), "pseudo avec accent refusé");
    assert!(pc.create_account("lea", "court").is_err(), "mot de passe trop court");
    let recovery = pc.create_account("Lea", "motdepasse123").unwrap();
    assert_eq!(recovery.replace('-', "").len(), 32);
    assert_eq!(pc.account().unwrap().username, "lea");
    assert!(mac.create_account("lea", "autremotdepasse").is_err(), "pseudo déjà pris");

    // Connexion sur le Mac : mauvais mot de passe refusé, bon accepté ; il rejoint la liste signée.
    assert!(mac.login_account("lea", "pas le bon").is_err());
    mac.login_account("lea", "motdepasse123").unwrap();
    let devices = mac.account().unwrap().devices;
    assert_eq!(devices, ["PC de Léa", "Mac de Léa"]);

    // Changement de mot de passe depuis le Mac : l'ancien ne marche plus.
    mac.change_password("nouveau-mot-de-passe").unwrap();
    assert!(portable.login_account("lea", "motdepasse123").is_err());

    // Oubli : la clé de secours (tapée en minuscules, sans tirets) ouvre le compte sur le
    // portable, avec un nouveau mot de passe et une nouvelle clé de secours.
    let new_recovery = portable.recover_account("lea", &recovery.to_lowercase().replace('-', ""), "encore-un-autre").unwrap();
    assert_ne!(new_recovery, recovery);
    assert_eq!(portable.account().unwrap().devices.len(), 3);

    // Le portable se déconnecte : il quitte la liste. L'ancienne clé de secours ne sert plus.
    portable.logout_account(false).unwrap();
    assert!(portable.account().is_none());
    assert!(portable.recover_account("lea", &recovery, "nimporte-quoi").is_err());
    portable.login_account("lea", "encore-un-autre").unwrap();

    for engine in [pc, mac, portable] {
        engine.shutdown();
    }
}

#[test]
fn accounts_become_friends_by_username_and_chat_on_all_devices() {
    let relay = magicplus_relais::spawn_local(&temp_dir("serveur-amis")).unwrap();
    let lea_pc = device_with_relay("PC de Léa (amis)", relay);
    let lea_mac = device_with_relay("Mac de Léa (amis)", relay);
    let max = device_with_relay("PC de Max (amis)", relay);
    lea_pc.create_account("lea", "motdepasse-lea").unwrap();
    lea_mac.login_account("lea", "motdepasse-lea").unwrap();
    max.create_account("max", "motdepasse-max").unwrap();
    for engine in [&lea_pc, &lea_mac, &max] {
        wait_for("connecté au relais", Duration::from_secs(15), || engine.relay_status().1);
    }

    // Les deux appareils de Léa se sont associés tout seuls (même compte).
    lea_pc.trust_my_account_devices().unwrap();
    assert!(lea_pc.snapshot().peers.iter().any(|p| p.name.contains("Mac de Léa") && p.trusted));

    assert!(lea_pc.add_account_friend("personne").is_err(), "compte inconnu");
    lea_pc.add_account_friend("Max").unwrap();
    assert_eq!(lea_pc.account_friends()[0].state, "sent");
    wait_for("Max reçoit la demande", Duration::from_secs(20), || {
        max.account_friends().iter().any(|f| f.username == "lea" && f.state == "received")
    });
    max.answer_account_friend("lea", true).unwrap();
    wait_for("Léa voit Max en ami", Duration::from_secs(20), || {
        lea_pc.account_friends().iter().any(|f| f.username == "max" && f.state == "friend")
    });

    // L'amitié est partagée avec l'autre appareil de Léa.
    wait_for("le Mac de Léa a Max en ami", Duration::from_secs(20), || {
        lea_mac.account_friends().iter().any(|f| f.username == "max" && f.state == "friend")
    });

    // Conversation : tous les appareils de Max et ceux de Léa.
    let conversation = lea_pc.open_account_chat("max").unwrap();
    assert_eq!(lea_pc.open_account_chat("max").unwrap(), conversation, "la même conversation à chaque fois");
    lea_pc.send_chat(&conversation, "Coucou Max, c'est Léa 👋", None, &[]).unwrap();
    wait_for("Max reçoit le message", Duration::from_secs(40), || {
        max.messages(&conversation, 50).iter().any(|m| m.text == "Coucou Max, c'est Léa 👋")
    });
    wait_for("le Mac de Léa le reçoit aussi", Duration::from_secs(40), || {
        lea_mac.messages(&conversation, 50).iter().any(|m| m.text == "Coucou Max, c'est Léa 👋")
    });
    max.send_chat(&conversation, "Salut Léa !", None, &[]).unwrap();
    wait_for("Léa reçoit la réponse", Duration::from_secs(40), || lea_pc.messages(&conversation, 50).iter().any(|m| m.text == "Salut Léa !"));

    for engine in [lea_pc, lea_mac, max] {
        engine.shutdown();
    }
}

#[test]
fn attachments_go_through_the_relay_encrypted() {
    let relay = magicplus_relais::spawn_local(&temp_dir("serveur-medias")).unwrap();
    let lea_pc = device_with_relay("PC de Léa (médias)", relay);
    let lea_mac = device_with_relay("Mac de Léa (médias)", relay);
    let max = device_with_relay("PC de Max (médias)", relay);
    lea_pc.create_account("lea", "motdepasse-lea").unwrap();
    lea_mac.login_account("lea", "motdepasse-lea").unwrap();
    max.create_account("max", "motdepasse-max").unwrap();
    for engine in [&lea_pc, &lea_mac, &max] {
        wait_for("connecté au relais", Duration::from_secs(15), || engine.relay_status().1);
    }
    lea_pc.trust_my_account_devices().unwrap();
    lea_pc.add_account_friend("max").unwrap();
    wait_for("demande reçue", Duration::from_secs(20), || max.account_friends().iter().any(|f| f.state == "received"));
    max.answer_account_friend("lea", true).unwrap();
    wait_for("amis", Duration::from_secs(20), || lea_pc.account_friends().iter().any(|f| f.state == "friend"));
    let conversation = lea_pc.open_account_chat("max").unwrap();

    // 9 Mo : plusieurs morceaux chiffrés et deux parties chez le relais.
    let photo = temp_dir("fichiers").join("vacances.bin");
    let content: Vec<u8> = (0..9 * 1024 * 1024_u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    std::fs::write(&photo, &content).unwrap();
    lea_pc.send_chat(&conversation, "Les photos du week-end", None, &[photo]).unwrap();

    let received = |engine: &Engine| {
        engine
            .messages(&conversation, 50)
            .iter()
            .find(|m| m.text == "Les photos du week-end")
            .and_then(|m| m.attachments.first().and_then(|a| a.path.clone()))
    };
    wait_for("Max reçoit le fichier par le relais", Duration::from_secs(90), || received(&max).is_some());
    assert_eq!(std::fs::read(received(&max).unwrap()).unwrap(), content);
    wait_for("le Mac de Léa le reçoit aussi", Duration::from_secs(90), || received(&lea_mac).is_some());
    assert_eq!(std::fs::read(received(&lea_mac).unwrap()).unwrap(), content);

    for engine in [lea_pc, lea_mac, max] {
        engine.shutdown();
    }
}
