//! Status that stays on screen while it is true, instead of a toast that says it once.
//!
//! * the system keychain is not being used (every tab's password prompt says so);
//!
//! The logging, sync and update parts live next to the code they describe
//! (`streams::logging`, `sync_auto`, `update::status`). Everything here is pure: the decision of
//! what shows and what it says is a function of plain values, tested without gpui.

use crate::ui::display::display_text;
use nekoterm_store::secrets::BackendKind;
use nekoterm_store::settings::SecretBackendChoice;
use std::sync::Mutex;

/// Why saved passwords are not being used, kept until the keychain answers again.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KeychainStatus {
    reason: Option<String>,
}

impl KeychainStatus {
    /// The keychain failed for the whole session. `vault_chosen`: the person has chosen the vault, so a
    /// late answer of a probe that was started for the keychain is not about anything in use: it is
    /// ignored (and is not news). Otherwise returns true when this is news (nothing was
    /// recorded before), so a toast is made once; the reason itself stays either way.
    pub fn note(&mut self, reason: &str, vault_chosen: bool) -> bool {
        if vault_chosen {
            return false;
        }
        let news = self.reason.is_none();
        self.reason = Some(reason.to_string());
        news
    }

    /// The keychain answered: nothing to show, and the next failure is news again.
    pub fn clear(&mut self) {
        self.reason = None;
    }

    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
}

/// The line a password or passphrase prompt shows while the keychain is not being used.
pub fn keychain_prompt_line(reason: Option<&str>) -> Option<String> {
    let reason = reason?;
    let first = reason.lines().next().unwrap_or("").trim();
    Some(format!(
        "Saved passwords are not being used: {}",
        display_text(first, 160)
    ))
}

/// Does a change of the secret backend settings end what was said about the keychain? The choice
/// or the backend `Auto` settled on (`secret_backend_resolved`, written when the vault is pinned or
/// the keychain answered) changed. Writing back the same values changes nothing.
pub fn backend_change_clears(
    old: (SecretBackendChoice, Option<BackendKind>),
    new: (SecretBackendChoice, Option<BackendKind>),
) -> bool {
    old != new
}

/// Is the vault what is in use (chosen, or what `Auto` settled on), so that nothing the keychain
/// says matters? `Auto` that has not settled yet counts as the keychain: it is probed first.
pub fn vault_in_use(choice: SecretBackendChoice, resolved: Option<BackendKind>) -> bool {
    match choice {
        SecretBackendChoice::Vault => true,
        SecretBackendChoice::Keychain => false,
        SecretBackendChoice::Auto => resolved == Some(BackendKind::Vault),
    }
}

static KEYCHAIN: Mutex<KeychainStatus> = Mutex::new(KeychainStatus { reason: None });

/// Run `f` on the process-wide status (the one every password question reads).
pub fn with_global<R>(f: impl FnOnce(&mut KeychainStatus) -> R) -> R {
    match KEYCHAIN.lock() {
        Ok(mut k) => f(&mut k),
        Err(e) => f(&mut e.into_inner()),
    }
}

/// The keychain answered.
pub fn keychain_ok() {
    if let Ok(mut k) = KEYCHAIN.lock() {
        k.clear();
    }
}

/// The reason saved passwords are not used right now, if they are not.
pub fn keychain_reason() -> Option<String> {
    KEYCHAIN
        .lock()
        .ok()
        .and_then(|k| k.reason().map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keychain_reason_stays_for_every_later_prompt_until_it_answers() {
        let mut k = KeychainStatus::default();
        assert_eq!(k.reason(), None);
        assert!(
            k.note("The system keychain did not answer.", false),
            "first: news"
        );
        for _ in 0..3 {
            assert!(
                !k.note("The system keychain did not answer.", false),
                "not news again"
            );
            assert_eq!(
                k.reason(),
                Some("The system keychain did not answer."),
                "but a later tab still has the reason to show"
            );
        }
        k.clear();
        assert_eq!(k.reason(), None);
        assert!(
            k.note("x", false),
            "after it answered, a failure is news again"
        );
    }

    #[test]
    fn a_late_keychain_answer_after_the_vault_is_in_use_is_ignored() {
        use BackendKind as B;
        use SecretBackendChoice as C;
        let mut k = KeychainStatus::default();
        assert!(
            !k.note("did not answer", vault_in_use(C::Vault, None)),
            "not news"
        );
        assert_eq!(k.reason(), None, "and nothing is recorded");
        // Auto that settled on the vault (pinned because the keychain hung) is the vault too.
        assert!(vault_in_use(C::Auto, Some(B::Vault)));
        assert!(!k.note("did not answer", vault_in_use(C::Auto, Some(B::Vault))));
        assert_eq!(k.reason(), None);
        assert!(k.note("did not answer", vault_in_use(C::Keychain, None)));
        assert!(
            !k.note("x", vault_in_use(C::Auto, None)),
            "unsettled Auto probes the keychain"
        );
        assert!(!vault_in_use(C::Auto, Some(B::Keychain)));
    }

    #[test]
    fn only_a_real_change_of_backend_settings_ends_the_status() {
        use BackendKind as B;
        use SecretBackendChoice as C;
        assert!(!backend_change_clears(
            (C::Keychain, None),
            (C::Keychain, None)
        ));
        assert!(!backend_change_clears(
            (C::Auto, Some(B::Vault)),
            (C::Auto, Some(B::Vault))
        ));
        assert!(backend_change_clears((C::Keychain, None), (C::Vault, None)));
        // Auto pinned to the vault: only the resolved backend changed.
        assert!(backend_change_clears(
            (C::Auto, None),
            (C::Auto, Some(B::Vault))
        ));
    }

    #[test]
    fn the_prompt_line_says_why_and_is_absent_when_the_keychain_works() {
        assert_eq!(keychain_prompt_line(None), None);
        let line = keychain_prompt_line(Some("The keychain did not answer.\nsecond line")).unwrap();
        assert_eq!(
            line,
            "Saved passwords are not being used: The keychain did not answer."
        );
        let long = "x".repeat(500);
        assert!(keychain_prompt_line(Some(&long)).unwrap().chars().count() < 220);
    }
}
