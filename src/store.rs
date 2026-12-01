//! Stockage local en JSON : identité, appareils associés, réglages.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{fs, io, path::PathBuf};

pub fn default_data_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("MagicPlus")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredIdentity {
    pub id: String,
    pub name: String,
    /// Pseudo montré à tous (vide : le nom de l'appareil).
    #[serde(default)]
    pub pseudo: String,
    pub platform: String,
    pub public_key: String,
    pub secret_key: String,
}

/// Appareil associé : on mémorise sa clé publique au moment de l'association (après
/// vérification de l'empreinte par l'utilisateur), jamais celle annoncée plus tard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrustedPeer {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub public_key: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Dossier où ranger les fichiers reçus (`None` : dossier Téléchargements).
    pub save_folder: Option<String>,
    /// Durée pendant laquelle un transfert interrompu peut reprendre (heures).
    pub resume_hours: u64,
    /// Mettre automatiquement le texte reçu dans le presse-papiers.
    pub auto_copy_received: bool,
    pub dark_mode: Option<bool>,
    /// Thème de couleur (`src/themes.rs`) ; `None` : d'après `dark_mode`.
    pub theme: Option<String>,
    /// Présence choisie (en ligne, inactif, ne pas déranger, invisible).
    pub presence: crate::presence::Presence,
    /// « En ligne » devient « inactif » après ce nombre de minutes sans utiliser l'ordinateur (0 : jamais).
    pub auto_idle_minutes: u32,
    /// Notifications du système (messages, demandes d'ami). La 0.11 enregistrait un simple
    /// booléen : il est encore accepté (activées ou non).
    #[serde(deserialize_with = "crate::presence::prefs_or_bool")]
    pub notifications: crate::presence::NotificationPrefs,
    /// Passer par le relais sur Internet quand un appareil n'est pas joignable directement.
    pub relay_enabled: bool,
    /// Clé d'API GIPHY (recherche de GIF ; https://developers.giphy.com/dashboard/).
    pub giphy_key: Option<String>,
    /// Adresses (IP ou nom, port facultatif) des appareils à contacter directement.
    pub manual_addresses: Vec<String>,
    /// Chercher seul les nouvelles versions sur GitHub (seul usage d'Internet).
    pub auto_update: bool,
    /// Surnoms donnés aux autres appareils, visibles seulement ici (id → surnom).
    pub aliases: std::collections::BTreeMap<String, String>,
    /// Version lancée la dernière fois (pour montrer les nouveautés après une mise à jour).
    pub last_version: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            save_folder: None,
            resume_hours: 48,
            auto_copy_received: true,
            dark_mode: None,
            theme: None,
            giphy_key: None,
            presence: crate::presence::Presence::Online,
            auto_idle_minutes: 10,
            notifications: crate::presence::NotificationPrefs::default(),
            relay_enabled: true,
            manual_addresses: Vec::new(),
            auto_update: true,
            aliases: std::collections::BTreeMap::new(),
            last_version: String::new(),
        }
    }
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn load<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        let raw = fs::read(self.dir.join(name)).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    /// Supprime un fichier de données (s'il existe).
    pub fn remove(&self, name: &str) {
        let _ = fs::remove_file(self.dir.join(name));
    }

    /// Écriture atomique (fichier temporaire puis renommage), lisible par l'utilisateur seul.
    pub fn save<T: Serialize>(&self, name: &str, value: &T) -> io::Result<()> {
        let path = self.dir.join(name);
        let temporary = self.dir.join(format!("{name}.tmp"));
        let encoded = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
        fs::write(&temporary, encoded)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(temporary, path)
    }
}
