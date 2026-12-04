//! Status that stays on screen while it is true, instead of a toast that says it once.
//!
//! * the system keychain is not being used (every tab's password prompt says so);
//!
//! The logging, sync and update parts live next to the code they describe
//! (`streams::logging`, `sync_auto`, `update::status`). Everything here is pure: the decision of
//! what shows and what it says is a function of plain values, tested without gpui.

use crate::ui::display::display_text;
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

/// Does choosing another secret backend end what was said about the keychain? Only a real change
/// does: clicking the backend that is already chosen changes nothing.
pub fn backend_change_clears(
    old: nekoterm_store::settings::SecretBackendChoice,
    new: nekoterm_store::settings::SecretBackendChoice,
) -> bool {
    old != new
}

/// Has the person chosen the vault (so nothing the keychain says matters)?
pub fn vault_chosen(choice: nekoterm_store::settings::SecretBackendChoice) -> bool {
    choice == nekoterm_store::settings::SecretBackendChoice::Vault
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
    fn a_late_keychain_answer_after_choosing_the_vault_is_ignored() {
        use nekoterm_store::settings::SecretBackendChoice as C;
        let mut k = KeychainStatus::default();
        assert!(
            !k.note("did not answer", vault_chosen(C::Vault)),
            "not news"
        );
        assert_eq!(k.reason(), None, "and nothing is recorded");
        assert!(k.note("did not answer", vault_chosen(C::Keychain)));
        assert!(!k.note("x", vault_chosen(C::Auto)), "second is not news");
    }

    #[test]
    fn only_a_real_change_of_backend_ends_the_status() {
        use nekoterm_store::settings::SecretBackendChoice as C;
        assert!(!backend_change_clears(C::Keychain, C::Keychain));
        assert!(!backend_change_clears(C::Vault, C::Vault));
        assert!(backend_change_clears(C::Keychain, C::Vault));
        assert!(backend_change_clears(C::Auto, C::Keychain));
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
