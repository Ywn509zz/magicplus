//! Compte MagicPlus sur Mac : carte des paramètres (état du compte et du relais) et fenêtres de
//! saisie (pseudo, mot de passe masqué, clé de secours).

use super::*;
use objc2_app_kit::NSSecureTextField;

impl Controller {
    /// Texte de la carte : relais et compte.
    pub(super) fn account_summary(&self) -> String {
        let engine = self.engine();
        let (url, connected, error) = engine.relay_status();
        let relay = match (&url, connected) {
            (None, _) => "Relais : non configuré (les comptes ont besoin d'Internet).".to_string(),
            (Some(url), true) => format!("Relais : connecté ({}).", url.trim_start_matches("https://")),
            (Some(_), false) if error.is_empty() => "Relais : connexion…".to_string(),
            (Some(_), false) => format!("Relais injoignable : {error}"),
        };
        let account = match engine.account() {
            Some(account) => format!(
                "Connecté en tant que « {} ». Appareils : {}.",
                account.username,
                if account.devices.is_empty() { "cet appareil".to_string() } else { account.devices.join(", ") }
            ),
            None => "Pas de compte sur cet appareil : connectez-vous ou créez-en un.".to_string(),
        };
        format!("{relay}\n{account}")
    }

    /// Met la carte à jour si le texte a changé (appelé par le minuteur).
    pub(super) fn account_tick(&self) {
        let Some(label) = self.ivars().account_label.get() else { return };
        let text = self.account_summary();
        if label.stringValue().to_string() != text {
            label.setStringValue(&ns(&text));
        }
    }

    /// Fenêtre de saisie : un champ par (titre, masqué ?). `None` si annulée.
    fn account_dialog(&self, title: &str, info: &str, fields: &[(&str, bool)]) -> Option<Vec<String>> {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&ns(title));
        alert.setInformativeText(&ns(info));
        let column = stack(true, 8.0, mtm);
        let mut inputs: Vec<Retained<NSTextField>> = Vec::new();
        for (placeholder, secret) in fields {
            let field: Retained<NSTextField> = if *secret {
                let secure = NSSecureTextField::new(mtm);
                Retained::into_super(secure)
            } else {
                NSTextField::textFieldWithString(&ns(""), mtm)
            };
            field.setPlaceholderString(Some(&ns(placeholder)));
            field.setTranslatesAutoresizingMaskIntoConstraints(false);
            field.widthAnchor().constraintEqualToConstant(300.0).setActive(true);
            column.addArrangedSubview(&field);
            inputs.push(field);
        }
        column.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(300.0, 32.0 * fields.len() as f64)));
        alert.setAccessoryView(Some(&column));
        alert.addButtonWithTitle(&ns("Valider"));
        alert.addButtonWithTitle(&ns("Annuler"));
        if let Some(first) = inputs.first() {
            alert.window().setInitialFirstResponder(Some(first));
        }
        (alert.runModal() == NSAlertFirstButtonReturn).then(|| inputs.iter().map(|f| f.stringValue().to_string()).collect())
    }

    fn account_message(&self, title: &str, text: &str) {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&ns(title));
        alert.setInformativeText(&ns(text));
        alert.runModal();
    }

    /// Clé de secours à noter (affichée une seule fois), avec un bouton pour la copier.
    fn show_recovery(&self, recovery: &str) {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&ns("Votre clé de secours"));
        alert.setInformativeText(&ns(&format!(
            "{recovery}\n\nNotez-la et gardez-la en lieu sûr : elle ne sera plus affichée. Sans elle ni votre mot de passe, \
             votre compte et son historique chiffré sont perdus — personne, pas même le serveur, ne peut les ouvrir."
        )));
        alert.addButtonWithTitle(&ns("Je l'ai notée"));
        alert.addButtonWithTitle(&ns("Copier"));
        if alert.runModal() != NSAlertFirstButtonReturn {
            let _ = self.engine().write_local_clipboard(recovery);
            self.engine().set_status("Clé de secours copiée : collez-la dans un endroit sûr");
        }
    }

    /// Résultat d'une opération : erreur affichée, ou clé de secours à noter.
    fn account_result(&self, result: anyhow::Result<Option<String>>) {
        match result {
            Ok(Some(recovery)) => self.show_recovery(&recovery),
            Ok(None) => {}
            Err(error) => self.account_message("Compte MagicPlus", &error.to_string()),
        }
        self.account_tick();
    }

    pub(super) fn account_login(&self) {
        let Some(values) = self.account_dialog("Se connecter", "Votre pseudo et votre mot de passe MagicPlus.", &[("Pseudo", false), ("Mot de passe", true)]) else { return };
        let result = self.engine().login_account(&values[0], &values[1]).map(|_| None);
        self.account_result(result);
    }

    pub(super) fn account_create(&self) {
        let Some(values) = self.account_dialog(
            "Créer un compte",
            "Pseudo : lettres minuscules sans accent, chiffres, _ ou . — mot de passe : 8 caractères au moins.",
            &[("Pseudo", false), ("Mot de passe", true), ("Mot de passe (encore)", true)],
        ) else {
            return;
        };
        if values[1] != values[2] {
            self.account_message("Créer un compte", "Les deux mots de passe sont différents.");
            return;
        }
        let result = self.engine().create_account(&values[0], &values[1]).map(Some);
        self.account_result(result);
    }

    pub(super) fn account_recover(&self) {
        let Some(values) = self.account_dialog(
            "Mot de passe oublié",
            "Votre pseudo, votre clé de secours et un nouveau mot de passe. Une nouvelle clé de secours vous sera donnée.",
            &[("Pseudo", false), ("Clé de secours (XXXX-XXXX-…)", false), ("Nouveau mot de passe", true)],
        ) else {
            return;
        };
        let result = self.engine().recover_account(&values[0], &values[1], &values[2]).map(Some);
        self.account_result(result);
    }

    pub(super) fn account_change_password(&self) {
        let Some(values) = self.account_dialog("Changer le mot de passe", "", &[("Nouveau mot de passe", true), ("Nouveau mot de passe (encore)", true)]) else {
            return;
        };
        if values[0] != values[1] {
            self.account_message("Changer le mot de passe", "Les deux mots de passe sont différents.");
            return;
        }
        let result = self.engine().change_password(&values[0]).map(|_| None);
        self.account_result(result);
    }

    pub(super) fn account_new_recovery(&self) {
        let Some(values) = self.account_dialog("Nouvelle clé de secours", "L'ancienne clé ne servira plus. Confirmez votre mot de passe.", &[("Mot de passe", true)]) else {
            return;
        };
        let result = self.engine().new_recovery(&values[0]).map(Some);
        self.account_result(result);
    }

    pub(super) fn account_logout(&self) {
        let result = self.engine().logout_account(false).map(|_| None);
        self.account_result(result);
    }
}

/// Carte « Compte MagicPlus » de la page Paramètres.
pub(super) fn account_card(content: &NSStackView, controller: &Controller, mtm: MainThreadMarker) {
    let card = card_in(content, Some("Compte MagicPlus"), mtm);
    let label = paragraph(&controller.account_summary(), mtm);
    full_width(&card, &label);
    let _ = controller.ivars().account_label.set(label);
    full_width(
        &card,
        &paragraph(
            "Un compte relie vos appareils et vos amis par Internet, chiffré de bout en bout : le serveur ne voit jamais votre mot de passe ni vos messages.",
            mtm,
        ),
    );
    let first = [
        button("Se connecter…", sel!(accountLogin:), controller, mtm),
        button("Créer un compte…", sel!(accountCreate:), controller, mtm),
        button("Mot de passe oublié…", sel!(accountRecover:), controller, mtm),
    ];
    card.addArrangedSubview(&buttons_row(&first.iter().map(|b| &**b).collect::<Vec<_>>(), mtm));
    let second = [
        button("Changer le mot de passe…", sel!(accountChangePassword:), controller, mtm),
        button("Nouvelle clé de secours…", sel!(accountNewRecovery:), controller, mtm),
        button("Déconnecter cet appareil", sel!(accountLogout:), controller, mtm),
    ];
    card.addArrangedSubview(&buttons_row(&second.iter().map(|b| &**b).collect::<Vec<_>>(), mtm));
}
