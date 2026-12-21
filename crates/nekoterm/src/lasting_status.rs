//! Status that stays on screen while it is true, instead of a toast that says it once.
//!
//! * the system keychain is not being used (every tab's password prompt says so);
//! * [Entries]: states that are shown as a toast that stays until it is closed (a quit that could not
//!   save, saved passwords waiting to leave the keychain, stuck folder checks, a transfer history that
//!   cannot be written);
//!
//! The logging, sync and update parts live next to the code they describe
//! (`streams::logging`, `sync_auto`, `update::status`). Everything here is pure: the decision of
//! what shows and what it says is a function of plain values, tested without gpui.

use crate::ui::display::display_text;
use nekoterm_store::secrets::BackendKind;
use nekoterm_store::settings::SecretBackendChoice;
use std::collections::HashMap;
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

/// The one line of the bar shown while a keychain answer is awaited (next to its Cancel button).
pub const KEYCHAIN_WAIT_LINE: &str = "Waiting for the system keychain. Unlock it there if it asks.";

/// Where the fix for an unusable keychain is (the one place that says it, besides the window).
pub const KEYCHAIN_FIX_PATH: &str = "Menu > Passwords, keys and hosts > Saved passwords...";

/// The most characters of the reason the prompt line carries.
pub const KEYCHAIN_REASON_MAX: usize = 70;

/// The line a password or passphrase prompt shows while the keychain is not being used.
pub fn keychain_prompt_line(reason: Option<&str>) -> Option<String> {
    let reason = reason?;
    let first = reason.lines().next().unwrap_or("").trim();
    // The reason is the short keychain line (at most 70 characters; anything longer is cut), then
    // the pointer: the whole line stays under 165 characters and fits a quarter pane.
    let pointer = format!(" See {KEYCHAIN_FIX_PATH}");
    let room = KEYCHAIN_REASON_MAX;
    Some(format!(
        "Saved passwords are not being used: {}{pointer}",
        display_text(first, room)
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

/// What a lasting entry is about. One entry per kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// The last quit could not save the session file or the layout (`session.write_failed`).
    QuitFailure,
    /// Saved passwords of deleted bookmarks wait to be removed from the system keychain.
    KeychainPurge,
    /// Folder checks hang on unreachable locations, so new tabs start in the home folder.
    StuckFolders,
    /// The transfer history (ledger) could not be written.
    LedgerWrite,
}

/// A state the person has to be able to see for as long as it is true, and can close.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub kind: Kind,
    pub text: String,
    /// What the owner needs back when the entry is closed (the record to clear).
    pub payload: Option<serde_json::Value>,
    seq: u64,
    acknowledged: bool,
}

impl Entry {
    /// Which version of the entry this is: a window remembers the one it shows.
    pub fn seq(&self) -> u64 {
        self.seq
    }
}

/// The lasting entries of the whole app. Pure: windows ask what is due for them and tell what they
/// show; the decision of what shows where is in here, not in the windows.
#[derive(Debug, Default)]
pub struct Entries {
    items: Vec<Entry>,
    next_seq: u64,
    /// The transfer (or bulk operation) whose ledger write failed: only a good write of the same one
    /// ends the entry, so a failing store is not hidden by other writes that happen to work.
    ledger_failed: Option<String>,
}

impl Entries {
    pub fn get(&self, kind: Kind) -> Option<&Entry> {
        self.items.iter().find(|e| e.kind == kind)
    }

    /// The state is true, with this text. True when this is news: there was no entry, or its text
    /// changed (it then shows again, even if the person closed the earlier one). The same text again
    /// changes nothing, a closed entry stays closed.
    pub fn raise(&mut self, kind: Kind, text: &str, payload: Option<serde_json::Value>) -> bool {
        if let Some(e) = self.items.iter_mut().find(|e| e.kind == kind) {
            if e.text == text {
                return false;
            }
            self.next_seq += 1;
            e.text = text.to_string();
            e.payload = payload;
            e.seq = self.next_seq;
            e.acknowledged = false;
            return true;
        }
        self.next_seq += 1;
        self.items.push(Entry {
            kind,
            text: text.to_string(),
            payload,
            seq: self.next_seq,
            acknowledged: false,
        });
        true
    }

    /// The state ended. True when there was an entry.
    pub fn resolve(&mut self, kind: Kind) -> bool {
        let n = self.items.len();
        self.items.retain(|e| e.kind != kind);
        self.items.len() != n
    }

    /// The person closed it: no window shows it again until the state ends and begins anew (or its
    /// text changes). True when it was open.
    pub fn acknowledge(&mut self, kind: Kind) -> bool {
        match self.items.iter_mut().find(|e| e.kind == kind) {
            Some(e) if !e.acknowledged => {
                e.acknowledged = true;
                true
            }
            _ => false,
        }
    }

    /// [`raise`](Self::raise) while `on`, else [`resolve`](Self::resolve). True when it changed what shows.
    pub fn set_condition(&mut self, kind: Kind, on: bool, text: &str) -> bool {
        if on {
            self.raise(kind, text, None)
        } else {
            self.resolve(kind)
        }
    }

    /// The transfer history was written (`ok`) or not, for `id` (a transfer's id, or a bulk operation's).
    /// A failure raises the entry once (the first failed id is the one that has to work again); a good
    /// write of that id ends it, a good write of another does not. True when that changed what shows.
    pub fn ledger_written(&mut self, id: &str, ok: bool) -> bool {
        if !ok {
            if self.ledger_failed.is_none() {
                self.ledger_failed = Some(id.to_string());
            }
            return self.raise(Kind::LedgerWrite, LEDGER_TEXT, None);
        }
        // A good write of the id that failed, or a good bulk write (clear, start-up), ends it.
        if self.ledger_failed.as_deref() == Some(id) || id == BULK_ID {
            self.ledger_failed = None;
            return self.resolve(Kind::LedgerWrite);
        }
        false
    }

    /// Entries a window that shows `shown` (kind -> version) still has to show.
    pub fn due(&self, shown: &HashMap<Kind, u64>) -> Vec<Entry> {
        self.items
            .iter()
            .filter(|e| !e.acknowledged && shown.get(&e.kind) != Some(&e.seq))
            .cloned()
            .collect()
    }

    /// Kinds that window shows although the entry ended, was closed, or changed: take them back.
    pub fn stale(&self, shown: &HashMap<Kind, u64>) -> Vec<Kind> {
        shown
            .iter()
            .filter(|(k, seq)| {
                !self
                    .items
                    .iter()
                    .any(|e| e.kind == **k && !e.acknowledged && e.seq == **seq)
            })
            .map(|(k, _)| *k)
            .collect()
    }
}

/// What the lasting entry says while the transfer history cannot be written.
pub const LEDGER_TEXT: &str = "The transfer history could not be saved, so finished transfers may be missing from Transfer history after a restart. Transfers themselves are not affected.";

/// The text for saved passwords waiting to leave the system keychain; `None` when none wait.
pub fn keychain_purge_text(n: usize, store: &str) -> Option<String> {
    (n > 0).then(|| {
        format!(
            "{n} old saved password{} of deleted bookmarks could not be removed from {store} yet. Settings > Security has Retry and Forget.",
            if n == 1 { "" } else { "s" }
        )
    })
}

/// The id a bulk ledger operation (clear finished, mark interrupted) is recorded under.
pub const BULK_ID: &str = "*";

impl gpui::Global for Entries {}

/// Log one write of the transfer history (a failure goes to the diagnostics log) and say whether it
/// worked. Callable from any thread; the caller hands the answer to the UI thread, where
/// [`ledger_outcome`] puts it into the entries.
pub fn ledger_write<T, E: std::fmt::Display>(r: Result<T, E>) -> bool {
    if let Err(e) = &r {
        eprintln!("nekoterm: could not save the transfer history: {e}");
    }
    r.is_ok()
}

/// Put the answer of a ledger write for `id` into the entries (UI thread).
pub fn ledger_outcome(cx: &mut gpui::App, id: &str, ok: bool) {
    if with_entries(cx, |e| e.ledger_written(id, ok)) {
        changed(cx);
    }
}

static STARTUP_LEDGER: Mutex<Option<bool>> = Mutex::new(None);

/// The store was opened on its own thread, before any window could take a result: its ledger work
/// at start (marking interrupted transfers) is handed over here, and the first window takes it.
pub fn startup_ledger_write(ok: bool) {
    *STARTUP_LEDGER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ok);
}

/// Take what [`startup_ledger_write`] left, once.
pub fn take_startup_ledger() -> Option<bool> {
    STARTUP_LEDGER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

/// The line the Files transfer list and the Transfers panel show while the history cannot be written.
pub fn ledger_line(cx: &gpui::App) -> Option<&'static str> {
    cx.try_global::<Entries>()
        .and_then(|e| e.get(Kind::LedgerWrite))
        .map(|_| LEDGER_TEXT)
}

/// Told to every window when an entry may have changed (they look at what is due for them).
pub struct Tick(u64);

impl gpui::Global for Tick {}

/// Wake every window's sync_lasting_status after the entries changed.
pub fn changed(cx: &mut gpui::App) {
    let n = cx.try_global::<Tick>().map_or(0, |t| t.0);
    cx.set_global(Tick(n.wrapping_add(1)));
}

/// Run `f` on the app's entries (every window reads and writes the same ones; they live in the app,
/// not in the process, so tests that each build an app do not see each other's). Not a change
/// notice by itself: call [`changed`] when `f` changed what shows.
pub fn with_entries<R>(cx: &mut gpui::App, f: impl FnOnce(&mut Entries) -> R) -> R {
    f(cx.default_global::<Entries>())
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
            "Saved passwords are not being used: The keychain did not answer. See Menu > Passwords, keys and hosts > Saved passwords..."
        );
        let long = "x".repeat(500);
        assert!(keychain_prompt_line(Some(&long)).unwrap().chars().count() < 165);
    }

    fn shown(entries: &Entries, kinds: &[Kind]) -> HashMap<Kind, u64> {
        kinds
            .iter()
            .filter_map(|k| entries.get(*k).map(|e| (*k, e.seq())))
            .collect()
    }

    #[test]
    fn an_entry_is_due_in_a_window_until_that_window_shows_it() {
        let mut e = Entries::default();
        assert!(e.raise(Kind::QuitFailure, "could not save", None));
        let none = HashMap::new();
        assert_eq!(e.due(&none).len(), 1);
        let s = shown(&e, &[Kind::QuitFailure]);
        assert!(e.due(&s).is_empty(), "shown here: not due again");
        assert!(e.stale(&s).is_empty());
    }

    #[test]
    fn raising_the_same_text_again_is_not_news_and_new_text_is() {
        let mut e = Entries::default();
        assert!(e.raise(Kind::KeychainPurge, "2 copies", None));
        assert!(!e.raise(Kind::KeychainPurge, "2 copies", None));
        let s = shown(&e, &[Kind::KeychainPurge]);
        assert!(e.raise(Kind::KeychainPurge, "3 copies", None));
        assert_eq!(
            e.due(&s).len(),
            1,
            "the count changed: the toast is replaced"
        );
        assert_eq!(e.stale(&s), vec![Kind::KeychainPurge]);
    }

    #[test]
    fn closing_it_silences_it_for_every_window_until_the_text_changes() {
        let mut e = Entries::default();
        e.raise(Kind::StuckFolders, "stuck", None);
        assert!(e.acknowledge(Kind::StuckFolders));
        assert!(
            e.due(&HashMap::new()).is_empty(),
            "no other window shows it either"
        );
        assert!(
            !e.raise(Kind::StuckFolders, "stuck", None),
            "still the same state"
        );
        assert!(e.due(&HashMap::new()).is_empty());
        e.resolve(Kind::StuckFolders);
        assert!(
            e.raise(Kind::StuckFolders, "stuck", None),
            "a new episode is news again"
        );
        assert_eq!(e.due(&HashMap::new()).len(), 1);
    }

    #[test]
    fn a_resolved_entry_takes_its_toast_back() {
        let mut e = Entries::default();
        e.raise(Kind::LedgerWrite, "history not saved", None);
        let s = shown(&e, &[Kind::LedgerWrite]);
        assert!(e.resolve(Kind::LedgerWrite));
        assert_eq!(e.stale(&s), vec![Kind::LedgerWrite]);
        assert!(e.due(&s).is_empty());
        assert!(!e.resolve(Kind::LedgerWrite));
    }

    #[test]
    fn a_condition_sets_and_clears_its_entry() {
        let mut e = Entries::default();
        assert!(e.set_condition(Kind::StuckFolders, true, "stuck"));
        assert!(!e.set_condition(Kind::StuckFolders, true, "stuck"));
        assert!(e.set_condition(Kind::StuckFolders, false, "stuck"));
        assert!(e.get(Kind::StuckFolders).is_none());
        assert!(!e.set_condition(Kind::StuckFolders, false, "stuck"));
    }

    #[test]
    fn the_purge_text_counts_and_names_the_store() {
        assert_eq!(keychain_purge_text(0, "the keychain"), None);
        let one = keychain_purge_text(1, "Keychain Access").unwrap();
        assert!(one.contains("1 old saved password"), "{one}");
        assert!(one.contains("Keychain Access"), "{one}");
        let two = keychain_purge_text(2, "Keychain Access").unwrap();
        assert!(two.contains("2 old saved passwords"), "{two}");
    }

    #[test]
    fn ledger_failures_are_one_entry_that_a_later_good_write_ends() {
        let mut e = Entries::default();
        assert!(e.ledger_written("a", false));
        assert!(!e.ledger_written("a", false), "not news again");
        assert!(e.get(Kind::LedgerWrite).is_some());
        assert!(e.ledger_written("a", true));
        assert!(e.get(Kind::LedgerWrite).is_none());
        assert!(!e.ledger_written("a", true));
    }

    #[test]
    fn a_good_write_of_another_transfer_does_not_end_the_ledger_entry() {
        let mut e = Entries::default();
        assert!(e.ledger_written("a", false));
        // Another transfer's write worked (a store that fails on and off must not flap the entry).
        assert!(!e.ledger_written("b", true));
        assert!(e.get(Kind::LedgerWrite).is_some());
        // A second failure of another id keeps waiting for the first.
        assert!(!e.ledger_written("b", false));
        assert!(!e.ledger_written("b", true));
        assert!(e.get(Kind::LedgerWrite).is_some());
        assert!(e.ledger_written("a", true));
        assert!(e.get(Kind::LedgerWrite).is_none());
    }

    #[test]
    fn a_good_bulk_write_ends_the_ledger_entry_and_so_does_the_startup_answer() {
        let mut e = Entries::default();
        e.ledger_written("a", false);
        assert!(e.ledger_written(BULK_ID, true));
        assert!(e.get(Kind::LedgerWrite).is_none());
        // The start-up answer is a bulk write: a failure there is raised, a good one later ends it.
        assert!(e.ledger_written(BULK_ID, false));
        assert!(e.get(Kind::LedgerWrite).is_some());
        assert!(e.ledger_written(BULK_ID, true));
        assert!(e.get(Kind::LedgerWrite).is_none());
    }

    #[test]
    fn closing_the_ledger_entry_keeps_it_closed_while_the_same_failure_goes_on() {
        let mut e = Entries::default();
        e.ledger_written("a", false);
        e.acknowledge(Kind::LedgerWrite);
        assert!(!e.ledger_written("a", false));
        assert!(e.due(&HashMap::new()).is_empty());
    }
}
