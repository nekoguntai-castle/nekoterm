//! The Secrets page's account of where saved passwords are, and the decisions around it: the
//! text, whether to offer a move, and whether the auto-lock setting means anything. All pure; the
//! reads and the move itself are the store's (`Store::secret_locations`, `move_secrets_to`).

use nekoterm_core::platform::KeychainNames;
use nekoterm_store::secrets::{BackendKind, ExtraSecretCounts, Held, SecretLocations};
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

/// The one place that names a storage: the encrypted vault, or the OS store by its own name
/// (Windows Credential Manager, the macOS Keychain, the system secret service). Every sentence
/// about where a secret is or goes uses it, so no screen calls one place two things.
pub fn store_name(k: BackendKind, n: KeychainNames) -> &'static str {
    match k {
        BackendKind::Keychain => n.store,
        BackendKind::Vault => "the encrypted vault",
    }
}

/// A storage by a short name that is the same on every OS, for the controls that must fit a
/// narrow pane (the choice buttons and the move button). Sentences and toasts use [`store_name`],
/// which gives the OS's own full name (on Linux "the system secret service (keyring)").
pub fn short_store_name(k: BackendKind) -> &'static str {
    match k {
        BackendKind::Keychain => "the system keychain",
        BackendKind::Vault => "the encrypted vault",
    }
}

/// A storage as the label of a choice button: its short name, first letter capitalised.
pub fn store_choice_label(k: BackendKind) -> String {
    let name = short_store_name(k);
    let name = name.strip_prefix("the ").unwrap_or(name);
    let mut cs = name.chars();
    match cs.next() {
        Some(c) => c.to_uppercase().chain(cs).collect(),
        None => String::new(),
    }
}

/// The line under the storage choice that says what Automatic does.
pub fn automatic_hint(n: KeychainNames) -> String {
    format!(
        "Automatic prefers {} and falls back to {}",
        store_name(BackendKind::Keychain, n),
        store_name(BackendKind::Vault, n)
    )
}

/// The button that reads the OS store (it can ask the user to unlock it).
pub fn check_label(n: KeychainNames) -> String {
    format!("Check {}", store_name(BackendKind::Keychain, n))
}

fn count(n: usize) -> String {
    if n == 1 {
        "1 saved password".to_string()
    } else {
        format!("{n} saved passwords")
    }
}

/// The named extras (not bookmark passwords) that are held somewhere, in the order shown.
fn extras(l: &SecretLocations) -> [(&'static str, Held); 2] {
    [
        ("the AI key", l.ai_key),
        ("the remembered sync passphrase", l.sync_passphrase),
    ]
}

fn mcp_token_count(n: usize) -> String {
    if n == 1 {
        "1 MCP server token".to_string()
    } else {
        format!("{n} MCP server tokens")
    }
}

fn discovery_token_count(n: usize) -> String {
    if n == 1 {
        "1 discovery API token".to_string()
    } else {
        format!("{n} discovery API tokens")
    }
}

fn manager_token_count(n: usize) -> String {
    if n == 1 {
        "1 password manager token".to_string()
    } else {
        format!("{n} password manager tokens")
    }
}

fn describe_extra_tokens(
    c: ExtraSecretCounts,
    n: KeychainNames,
    count_fn: fn(usize) -> String,
) -> Option<String> {
    let total = c.total();
    if total == 0 {
        return None;
    }
    let kc = store_name(BackendKind::Keychain, n);
    let vault = store_name(BackendKind::Vault, n);
    Some(match (c.only_keychain, c.only_vault, c.both) {
        (_, 0, 0) => format!("{} in {kc}", count_fn(total)),
        (0, _, 0) => format!("{} in {vault}", count_fn(total)),
        (0, 0, _) => format!("{} in both {kc} and {vault}", count_fn(total)),
        (k, v, b) => {
            let mut parts = Vec::new();
            if k > 0 {
                parts.push(format!("{k} only in {kc}"));
            }
            if v > 0 {
                parts.push(format!("{v} only in {vault}"));
            }
            if b > 0 {
                parts.push(format!("{b} in both"));
            }
            format!("{} ({})", count_fn(total), parts.join(", "))
        }
    })
}

fn describe_mcp_tokens(c: ExtraSecretCounts, n: KeychainNames) -> Option<String> {
    describe_extra_tokens(c, n, mcp_token_count)
}

fn describe_discovery_tokens(c: ExtraSecretCounts, n: KeychainNames) -> Option<String> {
    describe_extra_tokens(c, n, discovery_token_count)
}
fn held_in(h: Held, n: KeychainNames) -> String {
    match h {
        Held::OnlyKeychain => format!("in {}", store_name(BackendKind::Keychain, n)),
        Held::OnlyVault => format!("in {}", store_name(BackendKind::Vault, n)),
        Held::Both => format!(
            "in both {} and {}",
            store_name(BackendKind::Keychain, n),
            store_name(BackendKind::Vault, n)
        ),
        Held::Nowhere => String::new(),
    }
}

/// Where the saved passwords are, in words. Includes a warning when some are not where new ones
/// are saved (they are not found until moved).
pub fn describe_locations(
    l: &SecretLocations,
    chosen: Option<BackendKind>,
    keychain_checked: bool,
    checked_earlier: bool,
    n: KeychainNames,
) -> String {
    let kc = store_name(BackendKind::Keychain, n);
    let vault = store_name(BackendKind::Vault, n);
    let mut text = match (l.only_keychain, l.only_vault, l.both) {
        (0, 0, 0) if !keychain_checked => format!("No passwords are saved in {vault}."),
        (0, v, 0) if !keychain_checked => format!("{} in {vault}.", count(v)),
        (0, 0, 0) => "No passwords are saved yet.".to_string(),
        (_, 0, 0) => format!("{} in {kc}.", count(l.total())),
        (0, _, 0) => format!("{} in {vault}.", count(l.total())),
        (k, v, b) => {
            let mut s = format!(
                "{} in all: {k} only in {kc}, {v} only in {vault}",
                count(l.total())
            );
            if b > 0 {
                s.push_str(&format!(", {b} in both"));
            }
            s.push('.');
            s
        }
    };
    let mut held: Vec<String> = extras(l)
        .iter()
        .filter(|(_, h)| h.is_held())
        .map(|(name, h)| format!("{name} {}", held_in(*h, n)))
        .collect();
    if let Some(mcp_desc) = describe_mcp_tokens(l.mcp_tokens, n) {
        held.push(mcp_desc);
    }
    if let Some(disc_desc) = describe_discovery_tokens(l.discovery_tokens, n) {
        held.push(disc_desc);
    }
    if let Some(m) = describe_extra_tokens(l.external_tokens, n, manager_token_count) {
        held.push(m);
    }
    if !held.is_empty() {
        text.push_str(&format!(" Also saved: {}.", held.join("; ")));
    }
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
                store_name(target, n),
                if away == 1 { "it is" } else { "they are" },
            ));
        }
        let mut away_extras: Vec<String> = extras(l)
            .iter()
            .filter(|(_, h)| h.outside(target))
            .map(|(name, _)| (*name).to_string())
            .collect();
        let mcp_away = if target == BackendKind::Vault && !keychain_checked {
            0
        } else {
            l.mcp_tokens.outside(target)
        };
        if mcp_away > 0 {
            away_extras.push(mcp_token_count(mcp_away));
        }
        let disc_away = if target == BackendKind::Vault && !keychain_checked {
            0
        } else {
            l.discovery_tokens.outside(target)
        };
        if disc_away > 0 {
            away_extras.push(discovery_token_count(disc_away));
        }
        let ext_away = if target == BackendKind::Vault && !keychain_checked {
            0
        } else {
            l.external_tokens.outside(target)
        };
        if ext_away > 0 {
            away_extras.push(manager_token_count(ext_away));
        }
        if !away_extras.is_empty() {
            let plural = away_extras.len() > 1 || mcp_away > 1 || disc_away > 1 || ext_away > 1;
            text.push_str(&format!(
                " {} {} not in {}, where new ones are saved, so {} not found until moved.",
                away_extras.join(" and "),
                if plural { "are" } else { "is" },
                store_name(target, n),
                if plural { "they are" } else { "it is" },
            ));
        }
    }
    if !keychain_checked {
        text.push_str(&format!(
            " What is in {kc} has not been read (it can ask you to unlock it)."
        ));
    } else if checked_earlier {
        text.push_str(&format!(
            " What is in {kc} was checked earlier; passwords saved since are not counted until you check again."
        ));
    }
    text
}

/// The move on offer: where to, and what it brings over (what the chosen storage lacks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoveOffer {
    pub target: BackendKind,
    pub passwords: usize,
    pub ai_key: bool,
    pub sync_passphrase: bool,
    pub mcp_tokens: usize,
    pub discovery_tokens: usize,
    pub external_tokens: usize,
}

impl MoveOffer {
    /// Everything the move brings over, counting each named extra as one.
    pub fn items(&self) -> usize {
        self.passwords
            + usize::from(self.ai_key)
            + usize::from(self.sync_passphrase)
            + self.mcp_tokens
            + self.discovery_tokens
            + self.external_tokens
    }
}

/// The move to offer. `None` when nothing is missing from the chosen backend or no backend is
/// chosen yet.
pub fn move_offer(
    l: &SecretLocations,
    chosen: Option<BackendKind>,
    keychain_checked: bool,
) -> Option<MoveOffer> {
    let target = chosen?;
    // Until the keychain has been read nothing is known about what it holds, so a move into the
    // vault is not offered.
    if target == BackendKind::Vault && !keychain_checked {
        return None;
    }
    // Only what the chosen storage lacks is offered: a password held in both places has
    // nothing a move would bring over, and the move is not offered to settle what it leaves
    // alone (differing copies, copies not proven to be this profile's).
    let offer = MoveOffer {
        target,
        passwords: l.outside(target),
        ai_key: l.ai_key.outside(target),
        sync_passphrase: l.sync_passphrase.outside(target),
        mcp_tokens: l.mcp_tokens.outside(target),
        discovery_tokens: l.discovery_tokens.outside(target),
        external_tokens: l.external_tokens.outside(target),
    };
    (offer.items() > 0).then_some(offer)
}

/// The toast after the AI key was saved: names the storage it really went to.
pub fn ai_key_saved_text(kind: BackendKind, n: KeychainNames) -> String {
    format!("AI API key saved in {}.", store_name(kind, n))
}

/// What to tell the user after a move, and whether it is a warning. Names no password.
pub fn move_summary(
    report: &nekoterm_store::secrets::MigrationReport,
    target: BackendKind,
    n: KeychainNames,
) -> (String, bool) {
    let mut text = format!(
        "Moved {} saved item(s) to {}.",
        report.copied,
        store_name(target, n)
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
            " {} could not be shown to belong to this data folder and were left where they are.",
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

/// The button's label for a [`move_offer`]: names the passwords and each extra it brings over.
pub fn move_label(offer: &MoveOffer) -> String {
    let mut parts = Vec::new();
    if offer.passwords > 0 {
        parts.push(count(offer.passwords));
    }
    if offer.ai_key {
        parts.push("the AI key".to_string());
    }
    if offer.sync_passphrase {
        parts.push("the remembered sync passphrase".to_string());
    }
    if offer.mcp_tokens > 0 {
        parts.push(mcp_token_count(offer.mcp_tokens));
    }
    if offer.discovery_tokens > 0 {
        parts.push(discovery_token_count(offer.discovery_tokens));
    }
    if offer.external_tokens > 0 {
        parts.push(manager_token_count(offer.external_tokens));
    }
    let what = match parts.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    };
    format!("Move {what} to {}", short_store_name(offer.target))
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
            ..Default::default()
        }
    }

    fn offer(target: BackendKind, passwords: usize) -> MoveOffer {
        MoveOffer {
            target,
            passwords,
            ai_key: false,
            sync_passphrase: false,
            mcp_tokens: 0,
            discovery_tokens: 0,
            external_tokens: 0,
        }
    }

    #[test]
    fn the_summary_says_where_the_passwords_are() {
        let vault = Some(BackendKind::Vault);
        assert_eq!(
            describe_locations(&l(0, 0, 0), vault, true, false, WIN),
            "No passwords are saved yet."
        );
        assert_eq!(
            describe_locations(&l(0, 3, 0), vault, true, false, WIN),
            "3 saved passwords in the encrypted vault."
        );
        assert_eq!(
            describe_locations(&l(1, 0, 0), None, true, false, WIN),
            "1 saved password in Windows Credential Manager."
        );
        let mixed = describe_locations(&l(2, 1, 1), vault, true, false, WIN);
        assert!(mixed.contains("4 saved passwords in all"), "{mixed}");
        assert!(
            mixed.contains("2 only in Windows Credential Manager"),
            "{mixed}"
        );
        assert!(mixed.contains("1 only in the encrypted vault"), "{mixed}");
        assert!(mixed.contains("1 in both"), "{mixed}");
    }

    #[test]
    fn passwords_left_behind_by_a_switch_are_named() {
        let t = describe_locations(&l(2, 0, 0), Some(BackendKind::Vault), true, false, WIN);
        assert!(t.contains("2 are not in the encrypted vault"), "{t}");
        assert!(t.contains("not found until moved"), "{t}");
        let ok = describe_locations(&l(0, 2, 0), Some(BackendKind::Vault), true, false, WIN);
        assert!(!ok.contains("moved"), "{ok}");
        // No backend chosen yet: nothing is said to be misplaced.
        assert!(!describe_locations(&l(2, 0, 0), None, true, false, WIN).contains("moved"));
    }

    #[test]
    fn until_the_keychain_is_read_nothing_is_claimed_about_it() {
        let t = describe_locations(&l(0, 3, 0), Some(BackendKind::Keychain), false, false, WIN);
        assert!(
            t.contains("3 saved passwords in the encrypted vault"),
            "{t}"
        );
        assert!(t.contains("not been read"), "{t}");
        assert!(
            !t.contains("not in Windows Credential Manager"),
            "nothing is claimed about the keychain: {t}"
        );
        assert!(describe_locations(&l(0, 0, 0), None, false, false, WIN).contains("not been read"));
        // A move into the keychain needs only the vault's names; one into the vault needs the
        // keychain looked at first.
        assert_eq!(
            move_offer(&l(0, 3, 0), Some(BackendKind::Keychain), false),
            Some(offer(BackendKind::Keychain, 3))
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
            Some(offer(BackendKind::Vault, 2))
        );
        assert_eq!(
            move_offer(&l(0, 3, 1), Some(BackendKind::Keychain), true),
            Some(offer(BackendKind::Keychain, 3)),
            "the vault's three come over; the one held in both is not offered"
        );
        assert_eq!(move_offer(&l(2, 0, 0), None, true), None);
        assert_eq!(
            move_label(&offer(BackendKind::Vault, 1)),
            "Move 1 saved password to the encrypted vault"
        );
    }

    /// After a switch to the vault the only thing left in the keychain can be the remembered sync
    /// passphrase: it is named, offered for the move and counted in the label.
    #[test]
    fn a_switch_with_only_a_remembered_sync_passphrase_offers_the_move() {
        let only_sync = SecretLocations {
            sync_passphrase: Held::OnlyKeychain,
            ..Default::default()
        };
        let vault = Some(BackendKind::Vault);
        let o = move_offer(&only_sync, vault, true).expect("a move is offered");
        assert_eq!((o.passwords, o.ai_key, o.sync_passphrase), (0, false, true));
        assert_eq!(
            move_label(&o),
            "Move the remembered sync passphrase to the encrypted vault"
        );
        let t = describe_locations(&only_sync, vault, true, false, WIN);
        assert!(
            t.contains("the remembered sync passphrase in Windows Credential Manager"),
            "{t}"
        );
        assert!(
            t.contains("is not in the encrypted vault, where new ones are saved"),
            "{t}"
        );
        // Not offered before the keychain was read, and not when it is already where it should be.
        assert_eq!(move_offer(&only_sync, vault, false), None);
        assert_eq!(
            move_offer(&only_sync, Some(BackendKind::Keychain), true),
            None
        );
        // Both extras and passwords together.
        let all = SecretLocations {
            only_keychain: 2,
            ai_key: Held::OnlyKeychain,
            sync_passphrase: Held::OnlyKeychain,
            ..Default::default()
        };
        let o = move_offer(&all, vault, true).expect("offered");
        assert_eq!(
            move_label(&o),
            "Move 2 saved passwords, the AI key and the remembered sync passphrase to the encrypted vault"
        );
        assert_eq!(o.items(), 4);
    }

    #[test]
    fn split_mcp_server_tokens_are_described_and_offered_for_both_targets() {
        let split = SecretLocations {
            mcp_tokens: ExtraSecretCounts {
                only_keychain: 1,
                only_vault: 2,
                both: 0,
            },
            ..Default::default()
        };
        let to_vault = move_offer(&split, Some(BackendKind::Vault), true).expect("offer to vault");
        assert_eq!(to_vault.mcp_tokens, 1);
        assert_eq!(
            move_label(&to_vault),
            "Move 1 MCP server token to the encrypted vault"
        );
        let to_kc =
            move_offer(&split, Some(BackendKind::Keychain), true).expect("offer to keychain");
        assert_eq!(to_kc.mcp_tokens, 2);
        assert_eq!(
            move_label(&to_kc),
            "Move 2 MCP server tokens to the system keychain"
        );
        let desc = describe_locations(&split, Some(BackendKind::Keychain), true, false, WIN);
        assert!(desc.contains("3 MCP server tokens"), "{desc}");
        assert!(
            desc.contains("2 MCP server tokens are not in Windows Credential Manager"),
            "{desc}"
        );
    }

    #[test]
    fn the_security_page_names_each_storage_the_same_way() {
        assert_eq!(store_choice_label(BackendKind::Keychain), "System keychain");
        assert_eq!(store_choice_label(BackendKind::Vault), "Encrypted vault");
        assert_eq!(
            automatic_hint(MAC),
            "Automatic prefers the macOS Keychain and falls back to the encrypted vault"
        );
        assert_eq!(check_label(WIN), "Check Windows Credential Manager");
        let none = describe_locations(&l(0, 0, 0), None, false, false, WIN);
        assert!(none.contains("saved in the encrypted vault"), "{none}");
        assert!(!none.contains("the vault."), "{none}");
    }

    /// The storage choice and the move button sit in a narrow pane: their text must not grow
    /// with the OS's own long name for its store (on Linux "the system secret service
    /// (keyring)"), only the sentences and toasts use that.
    #[test]
    fn the_short_labels_do_not_depend_on_the_os_and_stay_within_the_old_lengths() {
        // The functions take no OS names at all, so the width measured on one OS holds on all.
        assert!(store_choice_label(BackendKind::Keychain).len() <= 15);
        assert!(store_choice_label(BackendKind::Vault).len() <= 15);
        let worst = MoveOffer {
            target: BackendKind::Keychain,
            passwords: 12,
            ai_key: false,
            sync_passphrase: false,
            mcp_tokens: 0,
            discovery_tokens: 0,
            external_tokens: 0,
        };
        assert_eq!(
            move_label(&worst),
            "Move 12 saved passwords to the system keychain"
        );
        assert!(
            move_label(&worst).len() <= "Move 12 saved passwords to the encrypted vault".len() + 3
        );
        // The full names stay long for sentences.
        assert!(
            store_name(BackendKind::Keychain, LIN).len()
                > short_store_name(BackendKind::Keychain).len()
        );
    }

    #[test]
    fn one_function_names_each_storage() {
        assert_eq!(store_name(BackendKind::Vault, WIN), "the encrypted vault");
        assert_eq!(
            store_name(BackendKind::Keychain, WIN),
            "Windows Credential Manager"
        );
        assert_eq!(
            store_name(BackendKind::Keychain, LIN),
            "the system secret service (keyring)"
        );
        // The summary after a move and the button use the same names.
        let (t, _) = move_summary(
            &nekoterm_store::secrets::MigrationReport {
                copied: 1,
                ..Default::default()
            },
            BackendKind::Keychain,
            MAC,
        );
        assert!(t.contains("to the macOS Keychain"), "{t}");
        assert_eq!(
            ai_key_saved_text(BackendKind::Keychain, WIN),
            "AI API key saved in Windows Credential Manager."
        );
        assert_eq!(
            ai_key_saved_text(BackendKind::Vault, WIN),
            "AI API key saved in the encrypted vault."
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
        let t = describe_locations(&l(1, 0, 0), None, true, true, WIN);
        assert!(t.contains("checked earlier"), "{t}");
        assert!(!describe_locations(&l(1, 0, 0), None, true, false, WIN).contains("earlier"));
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
            WIN,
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
            WIN,
        );
        assert!(warn);
        assert!(
            t.contains("could not be shown to belong to this data folder"),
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
            WIN,
        );
        assert!(!t.contains("belong to this data folder"), "{t}");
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

    #[test]
    fn saved_password_manager_tokens_are_counted_and_moved() {
        let l = SecretLocations {
            external_tokens: ExtraSecretCounts {
                only_vault: 2,
                ..Default::default()
            },
            ..Default::default()
        };
        let text = describe_locations(
            &l,
            Some(BackendKind::Keychain),
            true,
            false,
            nekoterm_core::platform::keychain_names(),
        );
        assert!(text.contains("2 password manager tokens"), "{text}");
        assert!(text.contains("not found until moved"), "{text}");
        let offer = move_offer(&l, Some(BackendKind::Keychain), true).expect("offer");
        assert_eq!(offer.items(), 2);
        assert!(move_label(&offer).contains("2 password manager tokens"));
    }
}
