//! Amis entre comptes, ajoutés par pseudo (par le relais, sans réseau commun).
//!
//! - **Ajouter « max »** : l'annuaire du relais donne sa clé de signature et la liste signée de
//!   ses appareils ; la signature est vérifiée, puis une demande (`account-friend-request`) est
//!   scellée pour chacun de ses appareils.
//! - **À la réception** : l'appareil expéditeur doit être dans la liste signée qu'il présente, et
//!   l'annuaire doit lier ce pseudo à cette clé de signature (personne ne peut se faire passer
//!   pour « lea »). La clé de signature d'un ami est ensuite retenue : une autre clé plus tard
//!   est refusée.
//! - **Accepté** (ou demandes croisées) : chaque appareil de l'ami est associé, comme après une
//!   association sur le réseau local (sans comparer d'empreintes à la main). Les appareils de
//!   notre propre compte s'associent entre eux de la même façon.
//! - **Discuter** : une conversation réunit tous les appareils de l'ami et tous les nôtres.

use crate::{
    account::{verify_devices, AccountDevice, SignedDevices},
    engine::{lock, Engine, Inner, Notice},
    protocol::Message,
    relay::Outgoing,
};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};

const FILE: &str = "amis-comptes.json";

/// Compte ami (ou qui demande à l'être) : pseudo, clé de signature retenue, appareils vérifiés.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccountFriend {
    pub username: String,
    pub sign_key: String,
    pub devices: Vec<AccountDevice>,
    #[serde(default)]
    pub version: u64,
    /// Conversation avec cet ami (tous ses appareils et tous les nôtres).
    #[serde(default)]
    pub conversation: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct AccountFriendStore {
    pub friends: Vec<AccountFriend>,
    /// Pseudos à qui nous avons demandé.
    pub outgoing: Vec<String>,
    /// Demandes reçues (vérifiées), en attente de notre réponse.
    pub incoming: Vec<AccountFriend>,
}

/// Ami ou demande, pour l'interface.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountFriendView {
    pub username: String,
    pub devices: Vec<String>,
    /// « friend », « sent » (demande envoyée) ou « received » (à accepter).
    pub state: &'static str,
}

impl Inner {
    fn save_account_friends(&self, store: &AccountFriendStore) {
        let _ = self.store.save(FILE, store);
        self.touch();
    }

    /// Notre compte : pseudo et liste signée actuelle (depuis l'annuaire, vérifiée).
    fn my_account_card(&self) -> Result<(String, String, SignedDevices)> {
        let keys = lock(&self.account).clone().ok_or_else(|| anyhow!("créez ou connectez d'abord un compte"))?;
        let found = self.lookup_account(&keys.username)?;
        Ok((found.username, found.sign_key, found.signed))
    }

    /// Annuaire : compte `username`, liste d'appareils vérifiée avec sa clé de signature.
    fn lookup_account(&self, username: &str) -> Result<Found> {
        let url = self.relay_url().ok_or_else(|| anyhow!("pas de relais"))?;
        let response = self.relay_call(&url, "GET", &format!("/v1/accounts/{username}"), None, 30)?;
        let value: serde_json::Value = serde_json::from_slice(&response.body).unwrap_or_default();
        if response.status == 404 {
            bail!("aucun compte « {username} »");
        }
        if response.status != 200 {
            bail!("{}", value["error"].as_str().unwrap_or("annuaire injoignable"));
        }
        let sign_key = value["signKey"].as_str().unwrap_or("").to_string();
        let signed: SignedDevices = serde_json::from_value(value["devices"].clone())?;
        let list = verify_devices(&signed, &sign_key, username)?;
        Ok(Found { username: username.to_string(), sign_key, signed, devices: list.devices })
    }

    /// Associe chaque appareil d'un compte (ami ou le nôtre), sauf cet appareil-ci.
    pub(crate) fn trust_account_devices(&self, username: &str, devices: &[AccountDevice]) {
        let me = self.identity.read().unwrap_or_else(|p| p.into_inner()).id.clone();
        for device in devices.iter().filter(|d| d.id != me) {
            let already = lock(&self.trusted).get(&device.id).is_some_and(|t| t.public_key == device.public_key);
            if !already {
                let name = if device.name.is_empty() { username.to_string() } else { format!("{username} · {}", device.name) };
                self.befriend(&device.id, &name, "", &device.public_key);
            }
        }
    }

    /// Relit dans l'annuaire la liste d'appareils de notre compte et de nos amis : associe les
    /// nouveaux appareils (ajoutés depuis un autre appareil) et garde les listes à jour.
    pub(crate) fn refresh_account_devices(&self) -> Result<()> {
        self.refresh_my_account_devices()?;
        let friends: Vec<String> = lock(&self.account_friends).friends.iter().map(|f| f.username.clone()).collect();
        for username in friends {
            let found = match self.lookup_account(&username) {
                Ok(found) => found,
                Err(error) => {
                    eprintln!("[comptes] appareils de « {username} » non relus : {error}");
                    continue;
                }
            };
            self.trust_account_devices(&username, &found.devices);
            let mut store = lock(&self.account_friends);
            if let Some(known) = store.friends.iter_mut().find(|f| f.username == username) {
                if known.devices != found.devices {
                    known.devices = found.devices;
                    self.save_account_friends(&store);
                }
            }
        }
        Ok(())
    }

    /// Relit la liste d'appareils de notre compte et associe ceux qu'on ne connaît pas encore.
    pub(crate) fn refresh_my_account_devices(&self) -> Result<()> {
        let keys = lock(&self.account).clone().ok_or_else(|| anyhow!("pas de compte"))?;
        let found = self.lookup_account(&keys.username)?;
        self.trust_account_devices(&keys.username, &found.devices);
        *lock(&self.account_devices) = found.devices;
        Ok(())
    }

    /// Envoie un message de compte à tous les appareils d'un compte.
    fn send_to_account(&self, devices: &[AccountDevice], message: Message) -> Result<()> {
        let items = devices
            .iter()
            .map(|d| Outgoing { to: d.id.clone(), to_key: d.public_key.clone(), message: message.clone(), body: Vec::new() })
            .collect();
        self.relay_send(items)
    }

    fn become_friends(&self, friend: AccountFriend, share: bool) {
        if share {
            if let Err(error) = self.share_with_my_devices(&friend) {
                eprintln!("[comptes] ami « {} » pas encore partagé avec vos autres appareils : {error}", friend.username);
            }
        }
        self.trust_account_devices(&friend.username, &friend.devices);
        let mut store = lock(&self.account_friends);
        store.outgoing.retain(|u| u != &friend.username);
        store.incoming.retain(|f| f.username != friend.username);
        match store.friends.iter_mut().find(|f| f.username == friend.username) {
            Some(known) => {
                known.devices = friend.devices;
                known.version = friend.version;
            }
            None => store.friends.push(friend),
        }
        self.save_account_friends(&store);
    }

    /// Envoie le nouvel ami aux autres appareils de notre compte (liste actuelle de l'annuaire).
    fn share_with_my_devices(&self, friend: &AccountFriend) -> Result<()> {
        let mine = lock(&self.account).as_ref().map(|k| k.username.clone()).ok_or_else(|| anyhow!("pas de compte"))?;
        let me = self.identity.read().unwrap_or_else(|p| p.into_inner()).id.clone();
        let found = self.lookup_account(&mine)?;
        let siblings: Vec<AccountDevice> = found.devices.into_iter().filter(|d| d.id != me).collect();
        if siblings.is_empty() {
            return Ok(());
        }
        let theirs = self.lookup_account(&friend.username)?;
        self.send_to_account(
            &siblings,
            Message::AccountFriendShare { username: friend.username.clone(), sign_key: theirs.sign_key, devices: theirs.signed },
        )
    }

    /// Nouvel ami annoncé par un autre appareil de notre compte : accepté seulement s'il vient
    /// bien d'un appareil de notre liste signée, et si l'ami est vérifié comme une demande.
    pub(crate) fn receive_account_share(&self, sender: &crate::chat::SenderInfo, username: &str, sign_key: &str, signed: &SignedDevices) -> Result<()> {
        let mine = lock(&self.account).as_ref().map(|k| k.username.clone()).ok_or_else(|| anyhow!("pas de compte ici"))?;
        let my_devices = self.lookup_account(&mine)?.devices;
        if !my_devices.iter().any(|d| d.id == sender.id && d.public_key == sender.public_key) {
            bail!("partage d'ami d'un appareil qui n'est pas de notre compte");
        }
        let list = verify_devices(signed, sign_key, username)?;
        let pinned = lock(&self.account_friends).friends.iter().find(|f| f.username == username).map(|f| f.sign_key.clone());
        if pinned.is_some_and(|pinned| pinned != sign_key) || self.lookup_account(username)?.sign_key != sign_key {
            bail!("« {username} » ne correspond pas à l'annuaire : refusé");
        }
        *lock(&self.account_devices) = my_devices;
        self.become_friends(
            AccountFriend { username: username.to_string(), sign_key: sign_key.to_string(), devices: list.devices, version: list.version, conversation: None },
            false,
        );
        Ok(())
    }

    /// Message de compte reçu par le relais d'un appareil encore inconnu (demande ou réponse).
    /// `from`/`from_key` : l'appareil qui l'a scellé (prouvé par l'ouverture du paquet).
    pub(crate) fn receive_account_message(&self, from: &str, from_key: &str, message: Message) -> Result<()> {
        let (username, sign_key, signed, accepted) = match message {
            Message::AccountFriendRequest { username, sign_key, devices } => (username, sign_key, devices, None),
            Message::AccountFriendAnswer { username, sign_key, devices, accepted } => (username, sign_key, devices, Some(accepted)),
            _ => bail!("message réservé aux appareils associés"),
        };
        let mine = lock(&self.account).as_ref().map(|k| k.username.clone()).ok_or_else(|| anyhow!("pas de compte ici"))?;
        if username == mine {
            bail!("demande de notre propre compte");
        }
        // L'appareil expéditeur fait partie de la liste signée présentée…
        let list = verify_devices(&signed, &sign_key, &username)?;
        if !list.devices.iter().any(|d| d.id == from && d.public_key == from_key) {
            bail!("appareil absent de la liste de « {username} »");
        }
        // … et le pseudo est bien lié à cette clé (annuaire), ou à celle déjà retenue.
        let pinned = lock(&self.account_friends).friends.iter().find(|f| f.username == username).map(|f| f.sign_key.clone());
        match pinned {
            Some(pinned) if pinned != sign_key => bail!("« {username} » présente une autre clé qu'avant : refusé"),
            Some(_) => {}
            None => {
                if self.lookup_account(&username)?.sign_key != sign_key {
                    bail!("« {username} » ne correspond pas à l'annuaire : refusé");
                }
            }
        }
        let friend = AccountFriend { username: username.clone(), sign_key, devices: list.devices, version: list.version, conversation: None };
        let (already, asked) = {
            let store = lock(&self.account_friends);
            (store.friends.iter().any(|f| f.username == username), store.outgoing.contains(&username))
        };
        match accepted {
            // Demande : déjà amis ou demandes croisées → amis ; sinon en attente de réponse.
            None if already || asked => {
                let devices = friend.devices.clone();
                self.become_friends(friend, true);
                let (_, my_sign, my_signed) = self.my_account_card()?;
                self.send_to_account(&devices, Message::AccountFriendAnswer { username: mine, sign_key: my_sign, devices: my_signed, accepted: true })?;
            }
            None => {
                let mut store = lock(&self.account_friends);
                store.incoming.retain(|f| f.username != username);
                store.incoming.push(friend);
                self.save_account_friends(&store);
                drop(store);
                self.notify(Notice { title: "Demande d'ami".to_string(), body: format!("« {username} » veut devenir votre ami"), ..Notice::default() });
            }
            Some(true) if asked || already => self.become_friends(friend, true),
            Some(false) if asked => {
                let mut store = lock(&self.account_friends);
                store.outgoing.retain(|u| u != &username);
                self.save_account_friends(&store);
                drop(store);
                self.set_status(format!("« {username} » a refusé votre demande d'ami"));
            }
            // Réponse à une demande faite par un autre de nos appareils : il nous partagera l'ami.
            Some(_) => {}
        }
        Ok(())
    }
}

struct Found {
    username: String,
    sign_key: String,
    signed: SignedDevices,
    devices: Vec<AccountDevice>,
}

impl Engine {
    /// Demande à `username` de devenir ami (par le relais, vers tous ses appareils).
    pub fn add_account_friend(&self, username: &str) -> Result<()> {
        let username = crate::account::normalize_username(username);
        let (mine, my_sign, my_signed) = self.inner.my_account_card()?;
        if username == mine {
            bail!("c'est votre propre compte");
        }
        if lock(&self.inner.account_friends).friends.iter().any(|f| f.username == username) {
            bail!("« {username} » est déjà votre ami");
        }
        let target = self.inner.lookup_account(&username)?;
        // Il nous l'avait déjà demandé : on accepte directement.
        if lock(&self.inner.account_friends).incoming.iter().any(|f| f.username == username) {
            return self.answer_account_friend(&username, true);
        }
        {
            let mut store = lock(&self.inner.account_friends);
            if !store.outgoing.contains(&username) {
                store.outgoing.push(username.clone());
            }
            self.inner.save_account_friends(&store);
        }
        self.inner.send_to_account(&target.devices, Message::AccountFriendRequest { username: mine, sign_key: my_sign, devices: my_signed })?;
        self.set_status(format!("Demande d'ami envoyée à « {username} »"));
        Ok(())
    }

    /// Accepte ou refuse la demande d'ami de `username`.
    pub fn answer_account_friend(&self, username: &str, accept: bool) -> Result<()> {
        let friend = lock(&self.inner.account_friends).incoming.iter().find(|f| f.username == username).cloned();
        let friend = friend.ok_or_else(|| anyhow!("pas de demande de « {username} »"))?;
        let (mine, my_sign, my_signed) = self.inner.my_account_card()?;
        let devices = friend.devices.clone();
        if accept {
            self.inner.become_friends(friend, true);
        } else {
            let mut store = lock(&self.inner.account_friends);
            store.incoming.retain(|f| f.username != username);
            self.inner.save_account_friends(&store);
        }
        self.inner.send_to_account(&devices, Message::AccountFriendAnswer { username: mine, sign_key: my_sign, devices: my_signed, accepted: accept })?;
        Ok(())
    }

    /// Amis, demandes envoyées et demandes reçues.
    pub fn account_friends(&self) -> Vec<AccountFriendView> {
        let store = lock(&self.inner.account_friends);
        let names = |devices: &[AccountDevice]| devices.iter().map(|d| d.name.clone()).collect::<Vec<_>>();
        let mut views: Vec<AccountFriendView> = store
            .incoming
            .iter()
            .map(|f| AccountFriendView { username: f.username.clone(), devices: names(&f.devices), state: "received" })
            .collect();
        views.extend(store.friends.iter().map(|f| AccountFriendView { username: f.username.clone(), devices: names(&f.devices), state: "friend" }));
        views.extend(store.outgoing.iter().map(|u| AccountFriendView { username: u.clone(), devices: Vec::new(), state: "sent" }));
        views
    }

    /// Associe entre eux les appareils de notre compte (après connexion d'un nouvel appareil).
    pub fn trust_my_account_devices(&self) -> Result<()> {
        self.inner.refresh_my_account_devices()
    }

    /// Conversation avec l'ami `username` : tous ses appareils et les autres appareils de notre
    /// compte (créée la première fois).
    pub fn open_account_chat(&self, username: &str) -> Result<String> {
        let friend = lock(&self.inner.account_friends).friends.iter().find(|f| f.username == username).cloned();
        let friend = friend.ok_or_else(|| anyhow!("« {username} » n'est pas votre ami"))?;
        if let Some(conversation) = friend.conversation.as_ref().filter(|id| self.conversations().iter().any(|c| &c.id == *id)) {
            return Ok(conversation.clone());
        }
        let me = self.inner.identity.read().unwrap_or_else(|p| p.into_inner()).id.clone();
        let mut members: Vec<String> = friend.devices.iter().map(|d| d.id.clone()).collect();
        members.extend(lock(&self.inner.account_devices).iter().filter(|d| d.id != me).map(|d| d.id.clone()));
        members.sort();
        members.dedup();
        // L'ami l'a peut-être déjà créée (elle nous est parvenue) : on la reprend plutôt que d'en
        // ouvrir une deuxième. Groupe ouvert, avec un appareil de l'ami, sans personne d'autre.
        let existing = self.conversations().into_iter().find(|c| {
            c.kind == crate::chat::ConversationKind::Group
                && !c.closed
                && c.members.iter().any(|m| friend.devices.iter().any(|d| d.id == m.id))
                && c.members.iter().all(|m| m.me || m.id == me || members.contains(&m.id))
        });
        let conversation = match existing {
            Some(found) => found.id,
            None => self.create_group(username, &members)?,
        };
        let mut store = lock(&self.inner.account_friends);
        if let Some(known) = store.friends.iter_mut().find(|f| f.username == username) {
            known.conversation = Some(conversation.clone());
        }
        self.inner.save_account_friends(&store);
        Ok(conversation)
    }
}
