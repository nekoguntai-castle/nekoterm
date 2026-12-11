//! The Secrets page's account of where saved passwords are, and the decisions around it: the
//! text, whether to offer a move, and whether the auto-lock setting means anything. All pure; the
//! reads and the move itself are the store's (`Store::secret_locations`, `move_secrets_to`).

use nekoterm_core::platform::KeychainNames;
use nekoterm_store::secrets::{BackendKind, SecretLocations};
use nekoterm_store::settings::SecretBackendChoice;

/// The backend saved passwords go to now: the explicit choice, or what `Auto` settled on (`None`
/// while `Auto` has not settled).
pub fn chosen_backend(
    choice: SecretBackendChoice,
    resolved: Option<BackendKind>,
) -> Option<BackendKind> {
    match choice {
        SecretBackendChoice::Keychain => Some(BackendKind::Keychain),
        SecretBackendChoice::Vault => Some(BackendKind::Vault),
        SecretBackendChoice::Auto => resolved,
    }
}

fn backend_name(k: BackendKind) -> &'static str {
    match k {
        BackendKind::Keychain => "the system keychain",
        BackendKind::Vault => "the encrypted vault",
    }
}

fn count(n: usize) -> String {
    if n == 1 {
        "1 saved password".to_string()
    } else {
        format!("{n} saved passwords")
    }
}

/// Where the saved passwords are, in words. Includes a warning when some are not where new ones
/// are saved (they are not found until moved).
pub fn describe_locations(
    l: &SecretLocations,
    chosen: Option<BackendKind>,
    keychain_checked: bool,
    checked_earlier: bool,
) -> String {
    let mut text = match (l.only_keychain, l.only_vault, l.both) {
        (0, 0, 0) if !keychain_checked => "No passwords are saved in the vault.".to_string(),
        (0, v, 0) if !keychain_checked => format!("{} in the encrypted vault.", count(v)),
        (0, 0, 0) => "No passwords are saved yet.".to_string(),
        (_, 0, 0) => format!("{} in the system keychain.", count(l.total())),
        (0, _, 0) => format!("{} in the encrypted vault.", count(l.total())),
        (k, v, b) => {
            let mut s = format!(
                "{} in all: {k} only in the system keychain, {v} only in the vault",
                count(l.total())
            );
            if b > 0 {
                s.push_str(&format!(", {b} in both"));
            }
            s.push('.');
            s
        }
    };
    if let Some(target) = chosen {
        // Before the keychain is read nothing is known about what is outside the chosen storage.
        let away = if keychain_checked {
            l.outside(target)
        } else {
            0
        };
        if away > 0 {
            text.push_str(&format!(
                " {} not in {}, where new ones are saved, so {} not found until moved.",
                if away == 1 {
                    "1 is".to_string()
                } else {
                    format!("{away} are")
                },
                backend_name(target),
                if away == 1 { "it is" } else { "they are" },
            ));
        }
    }
    if !keychain_checked {
        text.push_str(" The system keychain has not been read (it can ask you to unlock it).");
    } else if checked_earlier {
        text.push_str(" The keychain was checked earlier; passwords saved since are not counted until you check again.");
    }
    text
}

/// The move to offer: where to, and how many passwords it brings over (those the chosen storage
/// lacks). `None` when nothing is missing from the chosen backend or no backend
/// is chosen yet.
pub fn move_offer(
    l: &SecretLocations,
    chosen: Option<BackendKind>,
    keychain_checked: bool,
) -> Option<(BackendKind, usize)> {
    let target = chosen?;
    // Until the keychain has been read nothing is known about what it holds, so a move into the
    // vault is not offered.
    if target == BackendKind::Vault && !keychain_checked {
        return None;
    }
    // Only what the chosen storage lacks is offered: a password held in both places has
    // nothing a move would bring over, and the move is not offered to settle what it leaves
    // alone (differing copies, copies not proven to be this profile's).
    let n = l.outside(target);
    (n > 0).then_some((target, n))
}

/// What to tell the user after a move, and whether it is a warning. Names no password.
pub fn move_summary(
    report: &nekoterm_store::secrets::MigrationReport,
    target: BackendKind,
) -> (String, bool) {
    let mut text = format!(
        "Moved {} saved password(s) to {}.",
        report.copied,
        backend_name(target)
    );
    if report.choice_changed {
        text.push_str(
            " The storage choice changed while this ran, so nothing was removed from the old place.",
        );
    }
    if report.differ > 0 {
        text.push_str(&format!(
            " {} differ between the two places and were left in both.",
            report.differ
        ));
    }
    if report.unproven > 0 {
        text.push_str(&format!(
            " {} could not be shown to belong to this profile and were left where they are.",
            report.unproven
        ));
    }
    if report.no_record > 0 {
        text.push_str(&format!(
            " {} key passphrase(s) stay in both places: a passphrase has no record to check it against.",
            report.no_record
        ));
    }
    let warn =
        report.choice_changed || report.differ > 0 || report.unproven > 0 || report.no_record > 0;
    (text, warn)
}

/// The button's label for a [`move_offer`].
pub fn move_label(target: BackendKind, n: usize) -> String {
    format!(
        "Move {} to {}",
        if n == 1 {
            "1 saved password".to_string()
        } else {
            format!("{n} saved passwords")
        },
        backend_name(target)
    )
}

/// Whether the auto-lock setting does anything: only a vault locks. It matters when the vault is
/// where passwords go, or when one exists (it holds passwords that auto-lock still protects).
/// `vault_exists` is `None` until it has been read; then the control stays shown rather than
/// vanishing on a guess.
pub fn auto_lock_applies(
    choice: SecretBackendChoice,
    resolved: Option<BackendKind>,
    vault_exists: Option<bool>,
) -> bool {
    match chosen_backend(choice, resolved) {
        Some(BackendKind::Vault) => true,
        // `Auto` that has not settled may settle on the vault.
        None => true,
        Some(BackendKind::Keychain) => vault_exists.unwrap_or(true),
    }
}

/// The words about portability that follow every description of where passwords are kept.
const KEYCHAIN_PORTABILITY: &str = "They are not part of a copy of NekoTerm's data; Import / export can carry those saved with a bookmark, encrypted under an export passphrase.";

/// The Saved passwords window's sentence when passwords are in the OS keychain.
pub fn keychain_window_text(n: KeychainNames) -> String {
    format!(
        "Stored in {}, protected by {}. NekoTerm needs no master password{}. {KEYCHAIN_PORTABILITY}",
        n.store,
        n.protection,
        if n.may_ask_unlock {
            " (the keyring may ask you to unlock it)"
        } else {
            ""
        }
    )
}

/// The Saved passwords window's sentence when passwords are in the encrypted vault, about
/// where it lives (the state, locked or not, comes before it).
pub const VAULT_PORTABILITY: &str = "It lives in NekoTerm's own data under a master password, so it moves with a copy of the data folder; Import / export can also carry those saved with a bookmark, under an export passphrase.";

/// The one line under the storage choice in Settings, for the selected option. `resolved` is
/// what Automatic settled on (`None` while it has not).
pub fn storage_explanation(
    choice: SecretBackendChoice,
    resolved: Option<BackendKind>,
    n: KeychainNames,
) -> String {
    let keychain = || {
        format!(
            "Kept in {} for this account on this computer, protected by {}{}. Not part of a copy of NekoTerm's data; Import / export can carry those saved with a bookmark, under an export passphrase.",
            n.store,
            n.protection,
            if n.may_ask_unlock {
                " (the keyring may ask you to unlock it)"
            } else {
                ""
            }
        )
    };
    let vault = || {
        "Kept encrypted in NekoTerm's own data under a master password, so it moves with a copy of the data folder.".to_string()
    };
    match (choice, resolved) {
        (SecretBackendChoice::Keychain, _) => keychain(),
        (SecretBackendChoice::Vault, _) => vault(),
        (SecretBackendChoice::Auto, Some(BackendKind::Keychain)) => {
            format!("Automatic chose {}. {}", n.store, keychain())
        }
        (SecretBackendChoice::Auto, Some(BackendKind::Vault)) => {
            format!("Automatic chose the encrypted vault. {}", vault())
        }
        (SecretBackendChoice::Auto, None) => format!(
            "Uses {} (NekoTerm needs no master password) when it works, otherwise the encrypted vault.",
            n.store
        ),
    }
}

/// What "Lock the password vault" says when nothing was unlocked to lock. With the system keychain
/// in use there is no vault at all, which is a different thing to say than "it is locked already".
/// An `Auto` that has not settled resolves to the keychain on Windows and macOS, so it counts as
/// keychain unless a vault exists (`vault_exists`; `None` when unknown counts as no vault).
pub fn nothing_to_lock_text(
    choice: SecretBackendChoice,
    resolved: Option<BackendKind>,
    vault_exists: Option<bool>,
    n: KeychainNames,
) -> String {
    let no_vault = match chosen_backend(choice, resolved) {
        Some(BackendKind::Keychain) => true,
        Some(BackendKind::Vault) => false,
        None => vault_exists != Some(true),
    };
    if no_vault {
        format!(
            "There is no vault to lock: saved passwords are in {}.",
            n.store
        )
    } else {
        "Nothing to lock: the password vault is not unlocked.".to_string()
    }
}

/// Shown in the Saved passwords window while the vault has no master password yet: what happened
/// to passwords saved earlier in the OS store.
pub fn earlier_passwords_note(n: KeychainNames) -> String {
    format!(
        "Passwords saved earlier in {} stay there until you move them (Settings > Security).",
        n.store
    )
}

/// Whether "Use a master password instead..." may start: not while one switch is running.
pub fn may_start_switch(switching: bool) -> bool {
    !switching
}

/// The note shown in place of the auto-lock control when it does nothing.
pub const AUTO_LOCK_NOTE: &str = "Only applies to the encrypted vault";

/// The note for the auto-lock row: `Some` when the control is shown disabled.
pub fn auto_lock_note(applies: bool) -> Option<&'static str> {
    (!applies).then_some(AUTO_LOCK_NOTE)
}

/// Whether a look at the system keychain made earlier still stands, so a plain reload (page
/// re-entry, a settings change) keeps it instead of forgetting it. It stands until a move or a
/// storage change makes it stale. A result that is an error, or was never a keychain read, does
/// not stand.
pub fn keychain_result_stands(readable: bool, keychain_checked: bool, stale: bool) -> bool {
    readable && keychain_checked && !stale
}
#[cfg(test)]
mod tests {
    use super::*;

    fn l(k: usize, v: usize, b: usize) -> SecretLocations {
        SecretLocations {
            only_keychain: k,
            only_vault: v,
            both: b,
        }
    }

    #[test]
    fn the_summary_says_where_the_passwords_are() {
        let vault = Some(BackendKind::Vault);
        assert_eq!(
            describe_locations(&l(0, 0, 0), vault, true, false),
            "No passwords are saved yet."
        );
        assert_eq!(
            describe_locations(&l(0, 3, 0), vault, true, false),
            "3 saved passwords in the encrypted vault."
        );
        assert_eq!(
            describe_locations(&l(1, 0, 0), None, true, false),
            "1 saved password in the system keychain."
        );
        let mixed = describe_locations(&l(2, 1, 1), vault, true, false);
        assert!(mixed.contains("4 saved passwords in all"), "{mixed}");
        assert!(mixed.contains("2 only in the system keychain"), "{mixed}");
        assert!(mixed.contains("1 only in the vault"), "{mixed}");
        assert!(mixed.contains("1 in both"), "{mixed}");
    }

    #[test]
    fn passwords_left_behind_by_a_switch_are_named() {
        let t = describe_locations(&l(2, 0, 0), Some(BackendKind::Vault), true, false);
        assert!(t.contains("2 are not in the encrypted vault"), "{t}");
        assert!(t.contains("not found until moved"), "{t}");
        let ok = describe_locations(&l(0, 2, 0), Some(BackendKind::Vault), true, false);
        assert!(!ok.contains("moved"), "{ok}");
        // No backend chosen yet: nothing is said to be misplaced.
        assert!(!describe_locations(&l(2, 0, 0), None, true, false).contains("moved"));
    }

    #[test]
    fn until_the_keychain_is_read_nothing_is_claimed_about_it() {
        let t = describe_locations(&l(0, 3, 0), Some(BackendKind::Keychain), false, false);
        assert!(
            t.contains("3 saved passwords in the encrypted vault"),
            "{t}"
        );
        assert!(t.contains("not been read"), "{t}");
        assert!(
            !t.contains("not in the system keychain"),
            "nothing is claimed about the keychain: {t}"
        );
        assert!(describe_locations(&l(0, 0, 0), None, false, false).contains("not been read"));
        // A move into the keychain needs only the vault's names; one into the vault needs the
        // keychain looked at first.
        assert_eq!(
            move_offer(&l(0, 3, 0), Some(BackendKind::Keychain), false),
            Some((BackendKind::Keychain, 3))
        );
        assert_eq!(
            move_offer(&l(0, 0, 0), Some(BackendKind::Vault), false),
            None
        );
    }

    #[test]
    fn a_move_is_offered_only_when_something_is_elsewhere() {
        assert_eq!(
            move_offer(&l(0, 3, 0), Some(BackendKind::Vault), true),
            None
        );
        assert_eq!(
            move_offer(&l(2, 3, 0), Some(BackendKind::Vault), true),
            Some((BackendKind::Vault, 2))
        );
        assert_eq!(
            move_offer(&l(0, 3, 1), Some(BackendKind::Keychain), true),
            Some((BackendKind::Keychain, 3)),
            "the vault's three come over; the one held in both is not offered"
        );
        assert_eq!(move_offer(&l(2, 0, 0), None, true), None);
        assert_eq!(
            move_label(BackendKind::Vault, 1),
            "Move 1 saved password to the encrypted vault"
        );
    }

    #[test]
    fn auto_lock_is_hidden_only_when_nothing_can_lock() {
        use SecretBackendChoice::*;
        let kc = Some(BackendKind::Keychain);
        assert!(auto_lock_applies(Vault, None, Some(false)));
        assert!(auto_lock_applies(
            Auto,
            Some(BackendKind::Vault),
            Some(false)
        ));
        assert!(
            auto_lock_applies(Auto, None, Some(false)),
            "may settle on the vault"
        );
        assert!(!auto_lock_applies(Keychain, None, Some(false)));
        assert!(!auto_lock_applies(Auto, kc, Some(false)));
        assert!(
            auto_lock_applies(Keychain, None, Some(true)),
            "a vault still holds passwords"
        );
        assert!(
            auto_lock_applies(Keychain, None, None),
            "not read yet: stay shown"
        );
    }

    #[test]
    fn a_keychain_look_is_kept_until_something_changes_the_storage() {
        assert!(keychain_result_stands(true, true, false));
        assert!(
            !keychain_result_stands(true, true, true),
            "stale after a move"
        );
        assert!(!keychain_result_stands(true, false, false), "never read");
        assert!(
            !keychain_result_stands(false, true, false),
            "an error is not a result"
        );
    }

    #[test]
    fn an_old_keychain_look_says_so() {
        let t = describe_locations(&l(1, 0, 0), None, true, true);
        assert!(t.contains("checked earlier"), "{t}");
        assert!(!describe_locations(&l(1, 0, 0), None, true, false).contains("earlier"));
    }

    #[test]
    fn the_move_summary_names_each_thing_left_behind() {
        use nekoterm_store::secrets::MigrationReport;
        let (t, warn) = move_summary(
            &MigrationReport {
                copied: 2,
                ..Default::default()
            },
            BackendKind::Vault,
        );
        assert!(!warn, "{t}");
        let (t, warn) = move_summary(
            &MigrationReport {
                copied: 1,
                unproven: 1,
                no_record: 2,
                choice_changed: true,
                ..Default::default()
            },
            BackendKind::Keychain,
        );
        assert!(warn);
        assert!(
            t.contains("could not be shown to belong to this profile"),
            "{t}"
        );
        assert!(t.contains("key passphrase"), "{t}");
        assert!(t.contains("storage choice changed"), "{t}");
        // A passphrase is not blamed on ownership.
        let (t, _) = move_summary(
            &MigrationReport {
                no_record: 1,
                ..Default::default()
            },
            BackendKind::Vault,
        );
        assert!(!t.contains("belong to this profile"), "{t}");
    }

    const WIN: KeychainNames = KeychainNames {
        store: "Windows Credential Manager",
        protection: "your Windows sign-in",
        may_ask_unlock: false,
    };
    const MAC: KeychainNames = KeychainNames {
        store: "the macOS Keychain",
        protection: "your Mac login",
        may_ask_unlock: false,
    };
    const LIN: KeychainNames = KeychainNames {
        store: "the system secret service (keyring)",
        protection: "your desktop login",
        may_ask_unlock: true,
    };

    #[test]
    fn the_window_text_names_the_store_and_what_protects_it() {
        let t = keychain_window_text(WIN);
        assert!(t.starts_with(
            "Stored in Windows Credential Manager, protected by your Windows sign-in."
        ));
        assert!(t.contains("NekoTerm needs no master password."), "{t}");
        assert!(keychain_window_text(LIN).contains("may ask you to unlock"));
        assert!(!t.contains("may ask"));
        assert!(t.contains("Import / export"), "{t}");
        assert!(
            keychain_window_text(MAC).contains("the macOS Keychain, protected by your Mac login")
        );
        assert!(
            keychain_window_text(LIN)
                .contains("secret service (keyring), protected by your desktop login")
        );
        assert!(!keychain_window_text(WIN).contains("kept in the system keychain"));
    }

    #[test]
    fn the_settings_line_follows_the_selected_option() {
        use SecretBackendChoice::*;
        let kc = storage_explanation(Keychain, None, WIN);
        assert!(
            kc.contains("Windows Credential Manager") && kc.contains("Import / export"),
            "{kc}"
        );
        let v = storage_explanation(Vault, Some(BackendKind::Keychain), WIN);
        assert!(
            v.contains("master password") && v.contains("copy of the data folder"),
            "{v}"
        );
        assert!(!v.contains("Credential Manager"), "{v}");
        let a = storage_explanation(Auto, None, MAC);
        assert!(
            a.contains("the macOS Keychain") && a.contains("otherwise the encrypted vault"),
            "{a}"
        );
        let ak = storage_explanation(Auto, Some(BackendKind::Keychain), LIN);
        assert!(
            ak.starts_with("Automatic chose the system secret service"),
            "{ak}"
        );
        let av = storage_explanation(Auto, Some(BackendKind::Vault), WIN);
        assert!(
            av.starts_with("Automatic chose the encrypted vault."),
            "{av}"
        );
    }

    #[test]
    fn the_auto_lock_note_shows_only_when_it_does_nothing() {
        assert_eq!(auto_lock_note(true), None);
        assert_eq!(
            auto_lock_note(false),
            Some("Only applies to the encrypted vault")
        );
    }

    #[test]
    fn locking_with_no_vault_says_where_the_passwords_are() {
        use SecretBackendChoice::*;
        let k = Some(BackendKind::Keychain);
        assert_eq!(
            nothing_to_lock_text(Keychain, None, Some(true), WIN),
            "There is no vault to lock: saved passwords are in Windows Credential Manager."
        );
        assert!(nothing_to_lock_text(Auto, k, None, MAC).contains("the macOS Keychain"));
        let locked = "Nothing to lock: the password vault is not unlocked.";
        assert_eq!(nothing_to_lock_text(Vault, k, None, WIN), locked);
        assert_eq!(nothing_to_lock_text(Auto, None, Some(true), WIN), locked);
        assert_eq!(
            nothing_to_lock_text(Auto, Some(BackendKind::Vault), None, WIN),
            locked
        );
    }

    #[test]
    fn an_unsettled_auto_with_no_vault_has_no_vault_to_lock() {
        use SecretBackendChoice::*;
        for exists in [Some(false), None] {
            assert!(
                nothing_to_lock_text(Auto, None, exists, WIN)
                    .starts_with("There is no vault to lock"),
            );
        }
    }

    #[test]
    fn the_earlier_passwords_note_names_the_store_and_the_switch_runs_once() {
        assert_eq!(
            earlier_passwords_note(WIN),
            "Passwords saved earlier in Windows Credential Manager stay there until you move them (Settings > Security)."
        );
        assert!(may_start_switch(false));
        assert!(!may_start_switch(true));
    }
}
