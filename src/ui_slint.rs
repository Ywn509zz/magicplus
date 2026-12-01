//! Interface Slint (style Fluent / Windows 11), utilisée sous Windows et Linux.
//! La page « Discussions » est dans `ui_slint/chat.rs`.

mod canvas;
mod files_clipboard;
mod chat;
mod emoji;
mod images;
mod markdown;
mod profile;
mod tray;

use crate::shared::{hotkey_labels, open_path, platform_label, reveal, setup_hotkeys, update_action, update_pending, update_texts};
use magicplus_core::{util::format_size, Engine, Snapshot, TransferState};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::rc::Rc;
use std::{path::Path, thread, time::Duration};

slint::include_modules!();

/// Durées proposées pour reprendre un transfert interrompu (heures), dans l'ordre de la liste.
const RESUME_CHOICES: [u64; 7] = [1, 6, 12, 24, 48, 72, 168];

/// Recopie l'état du moteur dans l'interface.
fn refresh(ui: &AppWindow, snapshot: &Snapshot, first: bool) {
    let peers: Vec<PeerItem> = snapshot
        .peers
        .iter()
        .map(|peer| PeerItem {
            id: peer.id.clone().into(),
            name: peer.name.clone().into(),
            device_name: peer.device_name.clone().into(),
            alias: peer.alias.clone().into(),
            pseudo: peer.pseudo.clone().into(),
            platform: platform_label(&peer.platform).into(),
            address: peer.address.clone().into(),
            fingerprint: peer.fingerprint.clone().into(),
            trusted: peer.trusted,
            online: peer.online,
            key_changed: peer.key_changed,
            wants_pairing: peer.wants_pairing,
        })
        .collect();
    let joinable = snapshot.peers.iter().filter(|peer| peer.trusted && peer.online).count();
    let paired = snapshot.peers.iter().filter(|peer| peer.trusted).count();

    let transfers: Vec<TransferItem> = snapshot
        .transfers
        .iter()
        .map(|transfer| {
            let direction = if transfer.sending { "vers" } else { "depuis" };
            let (state, error) = match &transfer.state {
                TransferState::Active => (0, String::new()),
                TransferState::Complete => (1, String::new()),
                TransferState::Failed(reason) => (2, reason.clone()),
                TransferState::Paused(reason) => (3, reason.clone()),
            };
            TransferItem {
                id: transfer.id.clone().into(),
                file_name: transfer.file_name.clone().into(),
                details: format!("{direction} {}  ·  {}", transfer.peer_name, format_size(transfer.size)).into(),
                progress: transfer.progress,
                state,
                error: error.into(),
                sending: transfer.sending,
            }
        })
        .collect();

    let received: Vec<ReceivedItem> = snapshot
        .received
        .iter()
        .map(|file| ReceivedItem {
            id: file.id.clone().into(),
            file_name: file.file_name.clone().into(),
            details: format!("de {}  ·  {}  ·  {}", file.from, format_size(file.size), file.path.display()).into(),
            saved: true,
            path: file.path.to_string_lossy().to_string().into(),
        })
        .collect();

    ui.set_peers(ModelRc::new(VecModel::from(peers)));
    ui.set_transfers(ModelRc::new(VecModel::from(transfers)));
    ui.set_received(ModelRc::new(VecModel::from(received)));
    ui.set_joinable_count(joinable as i32);
    ui.set_paired_count(paired as i32);
    ui.set_device_name(snapshot.identity.name.clone().into());
    ui.set_device_platform(platform_label(&snapshot.identity.platform).into());
    ui.set_device_fingerprint(snapshot.identity.fingerprint.clone().into());
    ui.set_status(snapshot.status.clone().into());
    ui.set_save_folder(snapshot.settings.save_folder.clone().unwrap_or_default().into());
    ui.set_receive_folder(snapshot.receive_folder.to_string_lossy().to_string().into());
    let manual: Vec<ManualItem> = snapshot
        .manual
        .iter()
        .map(|item| {
            let (status, state) = match (&item.peer_name, item.unresolved) {
                (Some(name), _) => (format!("MagicPlus trouvé : {name}"), 1),
                (None, true) => ("Adresse introuvable".to_string(), 2),
                (None, false) => ("Pas de réponse pour l'instant".to_string(), 0),
            };
            ManualItem { address: item.address.clone().into(), status: status.into(), state }
        })
        .collect();
    ui.set_manual(ModelRc::new(VecModel::from(manual)));
    let warnings: Vec<SharedString> = snapshot.other_versions.iter().map(|other| other.message.clone().into()).collect();
    ui.set_version_warnings(ModelRc::new(VecModel::from(warnings)));
    let (update_text, action) = update_texts(&snapshot.update, snapshot.settings.auto_update);
    ui.set_update_text(update_text.into());
    ui.set_update_action(action.unwrap_or_default().into());
    ui.set_update_busy(matches!(
        snapshot.update.state,
        magicplus_core::UpdateState::Checking | magicplus_core::UpdateState::Downloading(_)
    ));
    ui.set_update_has_page(!snapshot.update.latest.is_empty());
    ui.set_update_pending(update_pending(&snapshot.update));
    let direct: Vec<ChoiceItem> = snapshot
        .peers
        .iter()
        .filter(|peer| peer.trusted)
        .map(|peer| ChoiceItem { id: peer.id.clone().into(), name: peer.name.clone().into(), checked: false })
        .collect();
    ui.global::<ChatData>().set_direct_choices(ModelRc::new(VecModel::from(direct)));
    let mut own = if snapshot.local_addresses.is_empty() {
        "Adresse de cet appareil : aucune (Wi-Fi ou Ethernet déconnecté ?)".to_string()
    } else {
        format!("Adresse(s) de cet appareil, à saisir sur l'autre machine :  {}", snapshot.local_addresses.join("   ·   "))
    };
    if !snapshot.virtual_addresses.is_empty() {
        own.push_str(&format!(
            "\nCartes virtuelles ignorées (VMware, Hyper-V…), inutiles aux autres appareils :  {}",
            snapshot.virtual_addresses.join("   ·   ")
        ));
    }
    if !snapshot.bluetooth.is_empty() {
        own.push_str(&format!("\n{}", snapshot.bluetooth));
    }
    ui.set_own_addresses(own.into());
    let (firewall_state, firewall_error) = match &snapshot.firewall {
        magicplus_core::FirewallState::Ok | magicplus_core::FirewallState::Checking => (0, String::new()),
        magicplus_core::FirewallState::Blocked => (2, String::new()),
        magicplus_core::FirewallState::Fixing => (3, String::new()),
        magicplus_core::FirewallState::Failed(error) => (4, error.clone()),
    };
    ui.set_firewall_state(firewall_state);
    ui.set_firewall_error(firewall_error.into());
    let requests: Vec<FriendRequestItem> = snapshot
        .friend_requests
        .iter()
        .map(|request| {
            let group = if request.group.is_empty() { String::new() } else { format!(" (groupe « {} »)", request.group) };
            let (title, detail) = if request.incoming {
                (
                    format!("{} vous demande en ami{group}", request.name),
                    format!(
                        "{}  ·  Empreinte  {}  ·  accepter l'associe à ce PC",
                        platform_label(&request.platform),
                        request.fingerprint
                    ),
                )
            } else {
                (
                    format!("Demande d'ami à {}{group}", request.name),
                    if request.delivered { "Reçue : en attente de sa réponse" } else { "Partira dès que cet appareil sera en ligne" }
                        .to_string(),
                )
            };
            FriendRequestItem { id: request.id.clone().into(), title: title.into(), detail: detail.into(), incoming: request.incoming }
        })
        .collect();
    ui.set_friend_requests(ModelRc::new(VecModel::from(requests)));
    match &snapshot.clipboard {
        Some(item) => {
            ui.set_has_clip(true);
            ui.set_clip_from(item.from.clone().into());
            ui.set_clip_text(item.text.clone().into());
        }
        None => ui.set_has_clip(false),
    }
    if first {
        ui.set_name_edit(snapshot.identity.name.clone().into());
        ui.set_pseudo_edit(snapshot.identity.pseudo.clone().into());
        let index = RESUME_CHOICES.iter().position(|hours| *hours == snapshot.settings.resume_hours).unwrap_or(4);
        ui.set_resume_index(index as i32);
        ui.set_auto_copy(snapshot.settings.auto_copy_received);
        ui.set_update_auto(snapshot.settings.auto_update);
        ui.set_notifications_on(snapshot.settings.notifications.enabled);
    }
}

/// Couleurs de bannière proposées (dans l'ordre de `banner-colors` de ui/app.slint).
const BANNER_COLORS: [u32; 10] = [0xE5484D, 0xF76B15, 0xE2A300, 0x30A46C, 0x12A5B5, 0x3E7BFA, 0x8E4EC6, 0xD6409F, 0xA0714F, 0x8B8D98];

/// Aperçu « Mon profil » (et les champs à la première fois).
fn refresh_my_profile(ui: &AppWindow, engine: &Engine, first: bool) {
    let mine = engine.my_profile();
    ui.set_my_profile(profile::profile_item(&mine, false));
    if first {
        ui.set_profile_bio(mine.bio.clone().into());
        ui.set_profile_pronouns(mine.pronouns.clone().into());
        let index = mine.color.and_then(|c| BANNER_COLORS.iter().position(|rgb| *rgb == c)).map(|i| i as i32).unwrap_or(-1);
        ui.set_profile_color_index(index);
    }
}

/// Carte « Compte » : état du compte et du relais.
fn refresh_account(ui: &AppWindow, engine: &Engine) {
    let (url, connected, error) = engine.relay_status();
    let relay = match (&url, connected) {
        (None, _) => "Relais : non configuré".to_string(),
        (Some(url), true) => format!("Relais : connecté ({})", url.trim_start_matches("https://")),
        (Some(_), false) if error.is_empty() => "Relais : connexion…".to_string(),
        (Some(_), false) => format!("Relais injoignable : {error}"),
    };
    ui.set_account_relay(relay.into());
    ui.set_account_available(url.is_some());
    match engine.account() {
        Some(account) => {
            ui.set_account_logged(true);
            ui.set_account_name(account.username.into());
            ui.set_account_devices(if account.devices.is_empty() { "cet appareil".to_string() } else { account.devices.join(", ") }.into());
        }
        None => ui.set_account_logged(false),
    }
    let friends: Vec<AccountFriendItem> = engine
        .account_friends()
        .into_iter()
        .map(|f| AccountFriendItem { username: f.username.into(), devices: f.devices.join(", ").into(), state: f.state.into() })
        .collect();
    ui.set_account_friends(ModelRc::new(VecModel::from(friends)));
}

/// Opération du compte (réseau et Argon2 : hors du fil de l'interface). `Ok(Some(clé))` : clé de
/// secours à afficher.
fn account_action(ui: &AppWindow, engine: &Engine, action: impl FnOnce(&Engine) -> anyhow::Result<Option<String>> + Send + 'static) {
    ui.set_account_busy(true);
    ui.set_account_error("".into());
    let engine = engine.clone();
    let weak = ui.as_weak();
    thread::spawn(move || {
        let result = action(&engine);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_account_busy(false);
            match result {
                Ok(recovery) => {
                    ui.set_account_pass("".into());
                    ui.set_account_new_pass("".into());
                    ui.set_account_recovery_input("".into());
                    ui.set_account_mode(0);
                    if let Some(recovery) = recovery {
                        ui.set_account_recovery(recovery.into());
                    }
                }
                Err(error) => ui.set_account_error(error.to_string().into()),
            }
            refresh_account(&ui, &engine);
        });
    });
}

/// Minutes d'inactivité proposées (index du choix dans les paramètres).
const AUTO_IDLE_CHOICES: [u32; 5] = [0, 5, 10, 15, 30];

fn load_notification_settings(ui: &AppWindow, settings: &magicplus_core::store::Settings) {
    use magicplus_core::GroupNotifications;
    let prefs = &settings.notifications;
    ui.set_notif_direct(prefs.direct);
    ui.set_notif_groups(match prefs.groups {
        GroupNotifications::All => 0,
        GroupNotifications::Mentions => 1,
        GroupNotifications::Never => 2,
    });
    ui.set_notif_preview(prefs.preview);
    ui.set_notif_sound(prefs.sound);
    ui.set_notif_when_focused(prefs.when_focused);
    let index = AUTO_IDLE_CHOICES.iter().position(|m| *m == settings.auto_idle_minutes).unwrap_or(2);
    ui.set_auto_idle_index(index as i32);
}

/// Ma présence dans le panneau « moi » (seulement si elle a changé).
fn refresh_presence(ui: &AppWindow, engine: &Engine) {
    let presence = engine.presence();
    let chosen = engine.snapshot().settings.presence;
    let label = if presence != chosen && presence == magicplus_core::Presence::Idle {
        "Inactif (absent)".to_string()
    } else {
        presence.label().to_string()
    };
    let code = if presence == magicplus_core::Presence::Invisible { 0 } else { presence.code() };
    if ui.get_my_presence() != code {
        ui.set_my_presence(code);
    }
    if ui.get_my_presence_label() != label.as_str() {
        ui.set_my_presence_label(label.into());
    }
}

fn rgb(value: u32) -> slint::Color {
    slint::Color::from_rgb_u8((value >> 16) as u8, (value >> 8) as u8, value as u8)
}

/// Applique un thème (couleurs Windows ou palette personnalisée) et coche sa pastille.
fn apply_theme(ui: &AppWindow, def: &crate::themes::ThemeDef) {
    let theme = ui.global::<Theme>();
    match def.palette {
        Some(p) => {
            theme.set_colors(ThemeColors {
                dark: p.dark,
                window: rgb(p.window),
                nav: rgb(p.nav),
                list: rgb(p.list),
                chat: rgb(p.chat),
                card: rgb(p.card),
                border: rgb(p.border),
                soft: rgb(p.soft),
                text: rgb(p.text),
                subtle: rgb(p.subtle),
                accent: rgb(p.accent),
            });
            theme.set_custom(true);
            ui.invoke_apply_theme(p.dark);
        }
        None => {
            theme.set_custom(false);
            match def.platform_dark {
                Some(dark) => ui.invoke_apply_theme(dark),
                None => ui.invoke_follow_system_theme(),
            }
        }
    }
    let choices: Vec<ThemeChoice> = crate::themes::THEMES
        .iter()
        .map(|t| {
            // Aperçu : (fond, panneau, accent, texte).
            let (background, panel, accent, text) = match (t.palette, t.platform_dark) {
                (Some(p), _) => (p.chat, p.nav, p.accent, p.text),
                (None, Some(true)) => (0x272727, 0x1b1b1b, 0x60cdff, 0xffffff),
                (None, Some(false)) => (0xfcfcfc, 0xececec, 0x0067c0, 0x1a1a1a),
                (None, None) => (0xfcfcfc, 0x1b1b1b, 0x0067c0, 0x1a1a1a),
            };
            ThemeChoice {
                id: t.id.into(),
                name: t.name.into(),
                background: rgb(background),
                panel: rgb(panel),
                accent: rgb(accent),
                text: rgb(text),
                selected: t.id == def.id,
            }
        })
        .collect();
    ui.set_themes(ModelRc::new(VecModel::from(choices)));
}


/// Ce qui attend le choix des appareils.
enum Sending {
    Files(Vec<std::path::PathBuf>),
    Clipboard,
}

type SendingState = Rc<std::cell::RefCell<Option<Sending>>>;

fn send_now(engine: &Engine, what: Sending, only: Option<Vec<String>>) {
    let engine = engine.clone();
    match what {
        Sending::Files(paths) => engine.send_files_to(paths, only.as_deref()),
        Sending::Clipboard => {
            thread::spawn(move || engine.send_clipboard_to(false, only));
        }
    }
}

/// Demande à quels appareils envoyer (s'il y en a plusieurs joignables), sinon envoie tout de suite.
fn ask_targets(ui: &AppWindow, engine: &Engine, pending: &SendingState, what: Sending) {
    let devices = engine.reachable_devices();
    if devices.len() <= 1 {
        send_now(engine, what, None);
        return;
    }
    let title = match &what {
        Sending::Files(paths) if paths.len() == 1 => "Envoyer ce fichier à…".to_string(),
        Sending::Files(paths) => format!("Envoyer ces {} fichiers à…", paths.len()),
        Sending::Clipboard => "Envoyer le presse-papiers à…".to_string(),
    };
    let items: Vec<ChoiceItem> = devices.into_iter().map(|(id, name)| ChoiceItem { id: id.into(), name: name.into(), checked: true }).collect();
    ui.set_send_targets(ModelRc::new(VecModel::from(items)));
    ui.set_send_title(title.into());
    *pending.borrow_mut() = Some(what);
    ui.set_send_open(true);
}

/// Image en cours de recadrage.
struct Cropping {
    source: magicplus_core::CropSource,
    kind: magicplus_core::ProfileImage,
    path: std::path::PathBuf,
}

type CropState = Rc<std::cell::RefCell<Option<Cropping>>>;

/// Choix d'une image, puis fenêtre de recadrage (zoom, position).
fn choose_profile_image(ui: &AppWindow, engine: &Engine, state: &CropState, kind: magicplus_core::ProfileImage) {
    let title = match kind {
        magicplus_core::ProfileImage::Avatar => "Photo de profil",
        magicplus_core::ProfileImage::Banner => "Bannière du profil",
    };
    let picked = rfd::FileDialog::new()
        .set_title(title)
        .add_filter("Images et GIF", &["png", "jpg", "jpeg", "gif", "bmp"])
        .pick_file();
    let Some(path) = picked else { return };
    match magicplus_core::CropSource::open(&path) {
        Ok(source) => {
            ui.set_crop_animated(source.animated);
            ui.set_crop_banner(kind == magicplus_core::ProfileImage::Banner);
            ui.set_crop_zoom(1.0);
            ui.set_crop_x(0.5);
            ui.set_crop_y(0.5);
            *state.borrow_mut() = Some(Cropping { source, kind, path });
            crop_preview(ui, state);
            ui.set_crop_open(true);
        }
        Err(error) => engine.set_status(format!("Image refusée : {error}")),
    }
}

fn crop_of(ui: &AppWindow) -> magicplus_core::Crop {
    magicplus_core::Crop { zoom: ui.get_crop_zoom(), x: ui.get_crop_x(), y: ui.get_crop_y() }
}

fn crop_preview(ui: &AppWindow, state: &CropState) {
    let state = state.borrow();
    let Some(cropping) = state.as_ref() else { return };
    let width = if cropping.kind == magicplus_core::ProfileImage::Banner { 840 } else { 440 };
    let pixels = cropping.source.preview(cropping.kind, crop_of(ui), width);
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(pixels.as_raw(), pixels.width(), pixels.height());
    ui.set_crop_preview(slint::Image::from_rgba8(buffer));
}

pub fn run(engine: Engine) -> Result<(), Box<dyn std::error::Error>> {
    let ui = AppWindow::new()?;

    ui.set_version(env!("CARGO_PKG_VERSION").into());
    let (send_label, paste_label) = hotkey_labels();
    ui.set_hotkey_send(send_label.into());
    ui.set_hotkey_paste(paste_label.into());

    let initial = engine.snapshot();
    apply_theme(&ui, crate::themes::current(initial.settings.theme.as_deref(), initial.settings.dark_mode));
    load_notification_settings(&ui, &initial.settings);
    refresh(&ui, &initial, true);
    ui.global::<MarkdownStyle>().set_mono(markdown::monospace_family().into());
    let chat: Rc<chat::Chat> = chat::Chat::new(engine.clone(), &ui);
    let canvas = canvas::Canvas::new(engine.clone(), chat.clone(), &ui);
    refresh_my_profile(&ui, &engine, true);
    let profiles_seen = Rc::new(std::cell::Cell::new(engine.profiles_revision()));
    let cropping: CropState = Rc::default();
    let sending: SendingState = Rc::default();
    {
        let engine = engine.clone();
        let (weak, state) = (ui.as_weak(), cropping.clone());
        ui.on_profile_choose_photo(move || {
            if let Some(ui) = weak.upgrade() {
                choose_profile_image(&ui, &engine, &state, magicplus_core::ProfileImage::Avatar);
            }
        });
    }
    {
        let engine = engine.clone();
        let (weak, state) = (ui.as_weak(), cropping.clone());
        ui.on_profile_choose_banner(move || {
            if let Some(ui) = weak.upgrade() {
                choose_profile_image(&ui, &engine, &state, magicplus_core::ProfileImage::Banner);
            }
        });
    }
    {
        let (weak, state) = (ui.as_weak(), cropping.clone());
        ui.on_crop_changed(move || {
            if let Some(ui) = weak.upgrade() {
                crop_preview(&ui, &state);
            }
        });
    }
    {
        let engine = engine.clone();
        let (weak, state) = (ui.as_weak(), cropping.clone());
        ui.on_crop_apply(move || {
            let (Some(ui), Some(cropping)) = (weak.upgrade(), state.borrow_mut().take()) else { return };
            let crop = crop_of(&ui);
            // Un GIF animé se recadre image par image : hors du fil de l'interface.
            engine.set_status("Préparation de l'image…");
            let engine = engine.clone();
            thread::spawn(move || match engine.set_profile_image_cropped(cropping.kind, &cropping.path, crop) {
                Ok(()) => engine.set_status("Profil mis à jour : il sera envoyé à vos contacts"),
                Err(error) => engine.set_status(format!("Image refusée : {error}")),
            });
        });
    }
    // Nouveautés : après une mise à jour, puis à la demande.
    let show_news = {
        let weak = ui.as_weak();
        move |title: String, notes: String| {
            if let Some(ui) = weak.upgrade() {
                ui.set_news_title(title.into());
                ui.set_news_blocks(markdown::blocks(&notes));
                ui.set_news_open(true);
            }
        }
    };
    if let Some(news) = engine.whats_new() {
        engine.dismiss_whats_new();
        show_news(format!("MagicPlus est passé en version {}", news.to), news.notes);
    }
    {
        let engine = engine.clone();
        ui.on_show_news(move || show_news("Nouveautés de MagicPlus".to_string(), engine.current_release_notes()));
    }
    {
        let engine = engine.clone();
        ui.on_profile_remove_photo(move || {
            if let Err(error) = engine.remove_profile_image(magicplus_core::ProfileImage::Avatar) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_profile_remove_banner(move || {
            if let Err(error) = engine.remove_profile_image(magicplus_core::ProfileImage::Banner) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_profile_save(move || {
            let Some(ui) = weak.upgrade() else { return };
            let color = BANNER_COLORS.get(ui.get_profile_color_index().max(-1) as usize).copied().filter(|_| ui.get_profile_color_index() >= 0);
            match engine.set_profile_details(&ui.get_profile_bio(), &ui.get_profile_pronouns(), color) {
                Ok(()) => engine.set_status("Profil enregistré : il sera envoyé à vos contacts"),
                Err(error) => engine.set_status(error.to_string()),
            }
        });
    }

    // ---- actions de l'interface
    {
        let engine = engine.clone();
        ui.on_trust(move |id| {
            if let Err(error) = engine.trust(&id) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_forget(move |id| {
            if let Err(error) = engine.forget(&id) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        let (weak, pending) = (ui.as_weak(), sending.clone());
        ui.on_send_clipboard(move || {
            if let Some(ui) = weak.upgrade() {
                ask_targets(&ui, &engine, &pending, Sending::Clipboard);
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_paste_received(move || engine.paste_last_received());
    }
    {
        let engine = engine.clone();
        ui.on_read_clipboard(move || SharedString::from(engine.read_local_clipboard()));
    }
    {
        let engine = engine.clone();
        ui.on_copy_text(move |text| match engine.write_local_clipboard(&text) {
            Ok(()) => engine.set_status("Texte copié dans le presse-papiers"),
            Err(error) => engine.set_status(error.to_string()),
        });
    }
    {
        let engine = engine.clone();
        let (weak, pending) = (ui.as_weak(), sending.clone());
        ui.on_send_files(move || {
            if let (Some(paths), Some(ui)) = (rfd::FileDialog::new().set_title("Choisir les fichiers à envoyer").pick_files(), weak.upgrade()) {
                ask_targets(&ui, &engine, &pending, Sending::Files(paths));
            }
        });
    }
    {
        let engine = engine.clone();
        let (weak, pending) = (ui.as_weak(), sending.clone());
        ui.on_send_file(move |path| {
            if let Some(ui) = weak.upgrade() {
                ask_targets(&ui, &engine, &pending, Sending::Files(vec![std::path::PathBuf::from(path.as_str())]));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_send_toggle(move |index, checked| {
            let Some(ui) = weak.upgrade() else { return };
            let targets = ui.get_send_targets();
            if let Some(mut item) = targets.row_data(index.max(0) as usize) {
                item.checked = checked;
                targets.set_row_data(index.max(0) as usize, item);
            }
        });
    }
    {
        let engine = engine.clone();
        let (weak, pending) = (ui.as_weak(), sending.clone());
        ui.on_send_confirm(move || {
            let (Some(ui), Some(what)) = (weak.upgrade(), pending.borrow_mut().take()) else { return };
            let chosen: Vec<String> = ui.get_send_targets().iter().filter(|t| t.checked).map(|t| t.id.to_string()).collect();
            if chosen.is_empty() {
                engine.set_status("Aucun appareil choisi : rien n'a été envoyé");
                return;
            }
            send_now(&engine, what, Some(chosen));
        });
    }
    {
        let engine = engine.clone();
        ui.on_choose_folder(move || {
            if let Some(folder) = rfd::FileDialog::new().set_title("Dossier de réception").pick_folder() {
                let path = folder.to_string_lossy().to_string();
                match engine.update_settings(|settings| settings.save_folder = Some(path)) {
                    Ok(()) => engine.set_status("Dossier de réception enregistré"),
                    Err(error) => engine.set_status(error.to_string()),
                }
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_clear_folder(move || {
            if let Err(error) = engine.update_settings(|settings| settings.save_folder = None) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_save_name(move |name| {
            if let Err(error) = engine.set_device_name(&name) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_resume_changed(move |index| {
            let hours = RESUME_CHOICES.get(index.max(0) as usize).copied().unwrap_or(48);
            match engine.update_settings(|settings| settings.resume_hours = hours) {
                Ok(()) => engine.set_status(format!("Un transfert interrompu peut reprendre pendant {hours} h")),
                Err(error) => engine.set_status(error.to_string()),
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_auto_copy_changed(move |enabled| {
            if let Err(error) = engine.update_settings(|settings| settings.auto_copy_received = enabled) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_cancel_transfer(move |id| engine.cancel_transfer(&id));
    }
    ui.on_open_path(|path| reveal(&path));
    {
        let engine = engine.clone();
        ui.on_remove_received(move |id| engine.remove_received(&id));
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_add_address(move |address| match engine.add_manual_address(&address) {
            Ok(_) => {
                if let Some(ui) = weak.upgrade() {
                    ui.set_address_edit("".into());
                }
            }
            Err(error) => engine.set_status(format!("Connexion par adresse : {error}")),
        });
    }
    {
        let engine = engine.clone();
        ui.on_remove_address(move |address| {
            if let Err(error) = engine.remove_manual_address(&address) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let chat = Rc::downgrade(&chat);
        ui.on_chat_with(move |peer| {
            if let Some(chat) = chat.upgrade() {
                chat.chat_with(&peer);
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_save_pseudo(move |pseudo| {
            if let Err(error) = engine.set_pseudo(&pseudo) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_set_alias(move |peer, alias| {
            if let Err(error) = engine.set_alias(&peer, &alias) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_update_auto_changed(move |enabled| match engine.update_settings(|settings| settings.auto_update = enabled) {
            Ok(()) if enabled => engine.check_update_now(),
            Ok(()) => {}
            Err(error) => engine.set_status(error.to_string()),
        });
    }
    {
        let engine = engine.clone();
        ui.on_update_check(move || engine.check_update_now());
    }
    {
        let engine = engine.clone();
        ui.on_friend_answer(move |id, answer| {
            let result = match answer {
                1 => engine.answer_friend_request(&id, true),
                0 => engine.answer_friend_request(&id, false),
                _ => engine.cancel_friend_request(&id),
            };
            if let Err(error) = result {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_allow_firewall(move || engine.allow_firewall());
    }
    ui.set_launch_at_login(engine.launch_at_login());
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_launch_at_login_changed(move |enabled| {
            if let Err(error) = engine.set_launch_at_login(enabled) {
                engine.set_status(error.to_string());
            }
            if let Some(ui) = weak.upgrade() {
                ui.set_launch_at_login(engine.launch_at_login());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_notifications_changed(move |enabled| {
            if let Err(error) = engine.update_settings(|settings| settings.notifications.enabled = enabled) {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_update_act(move || {
            if update_action(&engine) {
                let _ = slint::quit_event_loop();
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_update_open_page(move || {
            let url = engine.update().page_url;
            if !url.is_empty() {
                open_path(&url);
            }
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_theme_picked(move |id| {
            let Some(def) = crate::themes::THEMES.iter().find(|t| t.id == id.as_str()) else { return };
            let _ = engine.update_settings(|settings| {
                settings.theme = Some(def.id.to_string());
                settings.dark_mode = def.palette.map(|p| p.dark).or(def.platform_dark);
            });
            if let Some(ui) = weak.upgrade() {
                apply_theme(&ui, def);
            }
        });
    }

    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_presence_picked(move |index| {
            let Some(presence) = magicplus_core::Presence::CHOICES.get(index.max(0) as usize).copied() else { return };
            if let Err(error) = engine.set_presence(presence) {
                engine.set_status(error.to_string());
            }
            if let Some(ui) = weak.upgrade() {
                refresh_presence(&ui, &engine);
            }
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_notif_changed(move || {
            use magicplus_core::GroupNotifications;
            let Some(ui) = weak.upgrade() else { return };
            let result = engine.update_settings(|settings| {
                let prefs = &mut settings.notifications;
                prefs.direct = ui.get_notif_direct();
                prefs.groups = match ui.get_notif_groups() {
                    1 => GroupNotifications::Mentions,
                    2 => GroupNotifications::Never,
                    _ => GroupNotifications::All,
                };
                prefs.preview = ui.get_notif_preview();
                prefs.sound = ui.get_notif_sound();
                prefs.when_focused = ui.get_notif_when_focused();
                settings.auto_idle_minutes = AUTO_IDLE_CHOICES.get(ui.get_auto_idle_index().max(0) as usize).copied().unwrap_or(10);
            });
            if let Err(error) = result {
                engine.set_status(error.to_string());
            }
        });
    }
    {
        let engine = engine.clone();
        ui.on_notif_test(move || engine.test_notice());
    }

    // ---- compte MagicPlus
    refresh_account(&ui, &engine);
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_account_create(move || {
            let Some(ui) = weak.upgrade() else { return };
            let (user, pass) = (ui.get_account_user().to_string(), ui.get_account_pass().to_string());
            account_action(&ui, &engine, move |engine| engine.create_account(&user, &pass).map(Some));
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_account_login(move || {
            let Some(ui) = weak.upgrade() else { return };
            let (user, pass) = (ui.get_account_user().to_string(), ui.get_account_pass().to_string());
            account_action(&ui, &engine, move |engine| engine.login_account(&user, &pass).map(|_| None));
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_account_recover(move || {
            let Some(ui) = weak.upgrade() else { return };
            let user = ui.get_account_user().to_string();
            let (key, pass) = (ui.get_account_recovery_input().to_string(), ui.get_account_new_pass().to_string());
            account_action(&ui, &engine, move |engine| engine.recover_account(&user, &key, &pass).map(Some));
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_account_change_password(move || {
            let Some(ui) = weak.upgrade() else { return };
            let pass = ui.get_account_new_pass().to_string();
            account_action(&ui, &engine, move |engine| engine.change_password(&pass).map(|_| None));
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_account_new_recovery(move || {
            let Some(ui) = weak.upgrade() else { return };
            let pass = ui.get_account_new_pass().to_string();
            account_action(&ui, &engine, move |engine| engine.new_recovery(&pass).map(Some));
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_account_logout(move || {
            let Some(ui) = weak.upgrade() else { return };
            account_action(&ui, &engine, |engine| engine.logout_account(false).map(|_| None));
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_account_add_friend(move || {
            let Some(ui) = weak.upgrade() else { return };
            let name = ui.get_account_friend_input().to_string();
            ui.set_account_friend_input("".into());
            account_action(&ui, &engine, move |engine| engine.add_account_friend(&name).map(|_| None));
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_account_answer_friend(move |name, accept| {
            let Some(ui) = weak.upgrade() else { return };
            let name = name.to_string();
            account_action(&ui, &engine, move |engine| engine.answer_account_friend(&name, accept).map(|_| None));
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        let chat = chat.clone();
        ui.on_account_chat(move |name| {
            let Some(ui) = weak.upgrade() else { return };
            match engine.open_account_chat(&name) {
                Ok(conversation) => {
                    ui.set_page(chat::CHAT_PAGE);
                    chat.open_conversation(&conversation);
                }
                Err(error) => ui.set_account_error(error.to_string().into()),
            }
        });
    }
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        ui.on_account_copy_recovery(move || {
            let Some(ui) = weak.upgrade() else { return };
            match engine.write_local_clipboard(&ui.get_account_recovery()) {
                Ok(()) => engine.set_status("Clé de secours copiée : collez-la dans un endroit sûr"),
                Err(error) => engine.set_status(error.to_string()),
            }
        });
    }

    // ---- raccourcis globaux (doivent être enregistrés depuis le fil principal)
    let hotkeys = setup_hotkeys(&engine);

    // ---- arrière-plan (Windows) : icône de la zone de notification, notifications du système.
    // Fenêtre fermée : MagicPlus reste actif et joignable ; « Quitter » est dans le menu de l'icône.
    let tray = tray::Tray::new().map(Rc::new);
    let last_notice: Rc<std::cell::RefCell<Option<String>>> = Rc::default();
    let tray_timer = slint::Timer::default();
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        let chat = chat.clone();
        let tray = tray.clone();
        tray_timer.start(slint::TimerMode::Repeated, Duration::from_millis(150), move || {
            let Some(ui) = weak.upgrade() else { return };
            let notices = engine.take_notices();
            let Some(tray) = &tray else { return };
            for notice in notices {
                let watching = ui.get_page() == chat::CHAT_PAGE
                    && notice.conversation.is_some()
                    && notice.conversation == chat.current_conversation()
                    && tray::is_foreground("MagicPlus");
                if !watching || notice.even_if_visible {
                    tray.notify(&notice.title, &notice.body, notice.silent);
                    *last_notice.borrow_mut() = Some(notice.conversation.clone().unwrap_or_default());
                }
            }
            for event in tray.take_events() {
                match event {
                    tray::TrayEvent::Quit => {
                        let _ = slint::quit_event_loop();
                    }
                    tray::TrayEvent::Open | tray::TrayEvent::NoticeClicked => {
                        let _ = ui.show();
                        tray::bring_to_front("MagicPlus");
                        if event == tray::TrayEvent::NoticeClicked {
                            match last_notice.borrow().clone() {
                                Some(conversation) if !conversation.is_empty() => {
                                    ui.set_page(chat::CHAT_PAGE);
                                    chat.open_conversation(&conversation);
                                }
                                Some(_) => ui.set_page(0),
                                None => {}
                            }
                        }
                    }
                }
            }
        });
    }

    // Première fermeture de la fenêtre : on explique que MagicPlus continue de tourner.
    if let Some(tray) = &tray {
        let tray = tray.clone();
        let explained = std::cell::Cell::new(false);
        ui.window().on_close_requested(move || {
            if !explained.replace(true) {
                tray.notify(
                    "MagicPlus reste actif",
                    "Il reste joignable par vos appareils et vous prévient des messages. Clic droit sur son icône pour le quitter.",
                    true,
                );
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    // ---- rafraîchissement : l'interface ne se redessine que si le moteur a changé
    let timer = slint::Timer::default();
    let debug_refresh = std::env::var_os("MAGICPLUS_DEBUG").is_some();
    {
        let engine = engine.clone();
        let weak = ui.as_weak();
        let chat = chat.clone();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(150), move || {
            chat.tick();
            canvas.tick();
            if let Some(ui) = weak.upgrade() {
                refresh_presence(&ui, &engine);
            }
            let profiles = engine.profiles_revision();
            if profiles != profiles_seen.get() {
                profiles_seen.set(profiles);
                if let Some(ui) = weak.upgrade() {
                    refresh_my_profile(&ui, &engine, false);
                }
            }
            if engine.take_dirty() {
                if let Some(ui) = weak.upgrade() {
                    refresh_account(&ui, &engine);
                    let started = std::time::Instant::now();
                    refresh(&ui, &engine.snapshot(), false);
                    if debug_refresh {
                        eprintln!("[interface] mise à jour en {:?}", started.elapsed());
                    }
                }
            }
        });
    }

    // Animation des GIF des discussions et des photos de profil animées : 20 images par seconde.
    let gif_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let chat = chat.clone();
        gif_timer.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_page() == chat::CHAT_PAGE && chat.animating() {
                    let data = ui.global::<ChatData>();
                    data.set_tick(data.get_tick().wrapping_add(1));
                }
                // Photos et bannières animées (cartes de profil, survol des messages).
                if images::any_animated() {
                    let anim = ui.global::<Anim>();
                    anim.set_tick(anim.get_tick().wrapping_add(1));
                }
            }
        });
    }

    // Mode développement : photographie chaque page puis quitte (MAGICPLUS_SCREENSHOT_DIR=dossier).
    // MAGICPLUS_SCREENSHOT_PAGES=discussion,discussion-2 limite la série à ces captures.
    let screenshot_timer = slint::Timer::default();
    if let Some(dir) = std::env::var_os("MAGICPLUS_SCREENSHOT_DIR") {
        let weak = ui.as_weak();
        let chat = chat.clone();
        let only: Option<Vec<String>> =
            std::env::var("MAGICPLUS_SCREENSHOT_PAGES").ok().map(|list| list.split(',').map(|s| s.trim().to_string()).collect());
        // (nom de la capture, mise en place)
        type Setup = Box<dyn Fn(&AppWindow, &chat::Chat)>;
        let steps: Vec<(&str, Setup)> = vec![
            ("appareils", Box::new(|ui, _| ui.set_page(0))),
            ("discussion", Box::new(|ui, _| ui.set_page(chat::CHAT_PAGE))),
            ("discussion-2", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(1);
            })),
            ("profil", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(1);
                let data = ui.global::<ChatData>();
                data.invoke_show_profile(data.get_peer_id());
            })),
            ("profil-complet", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(1);
                let data = ui.global::<ChatData>();
                data.invoke_open_full_profile(data.get_peer_id());
            })),
            ("mention", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
                let data = ui.global::<ChatData>();
                data.set_draft("Merci @".into());
                data.invoke_typing_changed();
            })),
            ("image-en-grand", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(1);
                if let Ok(path) = std::env::var("MAGICPLUS_START_IMAGE") {
                    chat.view_image(std::path::Path::new(&path));
                }
            })),
            ("nouveautes", Box::new(|ui, _| {
                ui.global::<ChatData>().set_full_open(false);
                ui.invoke_show_news();
            })),
            ("menu-message", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
                let data = ui.global::<ChatData>();
                let messages = data.get_messages();
                let last = messages.row_count().saturating_sub(1);
                if let Some(message) = messages.row_data(last) {
                    data.set_actions_message(message);
                    data.set_actions_index(last as i32);
                    data.set_actions_x(560.0);
                    data.set_actions_y(260.0);
                    data.set_actions_request(data.get_actions_request() + 1);
                }
            })),
            ("emojis", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
                let data = ui.global::<ChatData>();
                data.set_emoji_tab(0);
                data.invoke_emoji_filter_changed();
                data.set_emoji_request(data.get_emoji_request() + 1);
            })),
            ("statut", Box::new(|ui, _| {
                ui.set_page(0);
                ui.set_presence_request(ui.get_presence_request() + 1);
            })),
            ("gifs", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
                let data = ui.global::<ChatData>();
                data.set_gif_request(data.get_gif_request() + 1);
            })),
            ("gifs-favoris", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
                let data = ui.global::<ChatData>();
                data.set_gif_tab(1);
                data.invoke_gif_search();
                data.set_gif_request(data.get_gif_request() + 1);
            })),
            ("emojis-categorie", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
                let data = ui.global::<ChatData>();
                data.set_emoji_tab(4);
                data.invoke_emoji_filter_changed();
                data.set_emoji_request(data.get_emoji_request() + 1);
            })),
            ("emojis-perso", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
                let data = ui.global::<ChatData>();
                data.set_emoji_tab(1);
                data.invoke_emoji_filter_changed();
                data.set_emoji_request(data.get_emoji_request() + 1);
            })),
            ("canevas", Box::new(|ui, chat| {
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
                ui.global::<CanvasData>().invoke_toggle();
            })),
            ("canevas-historique", Box::new(|ui, _| {
                let data = ui.global::<CanvasData>();
                data.invoke_history_toggle();
                data.invoke_version_select(0);
            })),
            ("discussion-clair", Box::new(|ui, chat| {
                ui.global::<CanvasData>().set_open(false);
                ui.invoke_apply_theme(false);
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
            })),
            ("discussion-sombre", Box::new(|ui, chat| {
                ui.invoke_apply_theme(true);
                ui.set_page(chat::CHAT_PAGE);
                chat.select_index(0);
            })),
            ("presse-papiers", Box::new(|ui, _| {
                ui.invoke_apply_theme(false);
                ui.set_page(1);
            })),
            ("transferts", Box::new(|ui, _| ui.set_page(2))),
            ("parametres", Box::new(|ui, _| ui.set_page(3))),
            ("association", Box::new(|ui, _| {
                ui.set_page(0);
                if let Some(peer) = ui.get_peers().row_data(0) {
                    ui.set_pairing_peer(peer);
                    ui.set_pairing_open(true);
                }
            })),
        ];
        let steps: Vec<(&str, Setup)> =
            steps.into_iter().filter(|(name, _)| only.as_ref().is_none_or(|only| only.iter().any(|o| o == name))).collect();
        let tick = std::cell::Cell::new(0_usize);
        screenshot_timer.start(slint::TimerMode::Repeated, Duration::from_millis(2000), move || {
            let Some(ui) = weak.upgrade() else { return };
            let step = tick.get();
            tick.set(step + 1);
            // Tour impair : mise en place ; tour pair suivant : capture.
            let index = step / 2;
            let Some((name, setup)) = steps.get(index) else {
                let _ = slint::quit_event_loop();
                return;
            };
            if step.is_multiple_of(2) {
                setup(&ui, &chat);
            } else {
                let started = std::time::Instant::now();
                let snapshot = ui.window().take_snapshot();
                eprintln!("[capture] {name} : rendu en {:?}", started.elapsed());
                match snapshot {
                    Ok(buffer) => save_tga(&std::path::PathBuf::from(&dir).join(format!("{name}.tga")), &buffer),
                    Err(error) => eprintln!("[capture] impossible : {error}"),
                }
            }
        });
    }

    // Diagnostic (MAGICPLUS_DEBUG=1) : écart maximal entre deux passages de la boucle d'événements.
    // Un écart de plusieurs centaines de ms signifie que quelque chose bloque le fil de l'interface.
    let debug_timer = slint::Timer::default();
    if std::env::var_os("MAGICPLUS_DEBUG").is_some() {
        let last = std::cell::Cell::new(std::time::Instant::now());
        let worst = std::cell::Cell::new(Duration::ZERO);
        let ticks = std::cell::Cell::new(0_u32);
        debug_timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
            let now = std::time::Instant::now();
            worst.set(worst.get().max(now - last.replace(now)));
            ticks.set(ticks.get() + 1);
            // ~2 s à 16 ms par tour
            if ticks.get() >= 125 {
                eprintln!("[boucle] écart max entre deux tours : {:?} (idéal : ~16 ms)", worst.get());
                worst.set(Duration::ZERO);
                ticks.set(0);
            }
        });
    }

    if tray.is_some() {
        // Lancé à l'ouverture de la session : seulement l'icône, fenêtre cachée.
        if !magicplus_core::autostart::launched_at_login() {
            ui.show()?;
        }
        slint::run_event_loop_until_quit()?;
        let _ = ui.hide();
    } else {
        ui.run()?;
    }
    drop(tray);
    engine.shutdown();
    drop(hotkeys);
    Ok(())
}

/// Écrit une image TGA non compressée (lisible par `sips` sur macOS).
fn save_tga(path: &Path, buffer: &slint::SharedPixelBuffer<slint::Rgba8Pixel>) {
    let (width, height) = (buffer.width() as u16, buffer.height() as u16);
    let mut out = vec![0_u8; 18];
    out[2] = 2; // image couleur non compressée
    out[12..14].copy_from_slice(&width.to_le_bytes());
    out[14..16].copy_from_slice(&height.to_le_bytes());
    out[16] = 32;
    out[17] = 0x28; // origine en haut à gauche, 8 bits alpha
    for pixel in buffer.as_slice() {
        out.extend_from_slice(&[pixel.b, pixel.g, pixel.r, pixel.a]);
    }
    if let Err(error) = std::fs::write(path, out) {
        eprintln!("[capture] écriture impossible : {error}");
    }
}
