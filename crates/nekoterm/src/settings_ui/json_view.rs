//! "Open settings as JSON" (`docs/ui-design.md`, principle 8 and D4). The store stays the source:
//! the button writes the current settings to `settings.json` in the data folder, opens it in the
//! system's default editor, and while Settings is open watches the file. A saved change goes
//! through `nekoterm_store::settings_json::import_since` (checked against the registry) and then
//! the ordinary settings write, so the rest of the app updates the way it does for any edit. What
//! the file holds and how a bad value is handled are in that module's docs.
//!
//! The file is a snapshot. The text last written or last imported is kept as a baseline, and only
//! keys whose value in the file differs from the baseline are applied, so a change made in
//! Settings after the snapshot is not undone by saving the file. Clicking the button again with
//! unimported edits in the file imports them first; the file is rewritten only after that.
//!
//! The file is the owner's only: written to a temporary name, given the owner-only permissions
//! (`platform::restrict_file`, 0600 on Unix), then renamed over the target, so an editor or the
//! watcher never sees half a file. Editors that truncate and then write can still show a short
//! or empty file, so a changed file is read only after it looked the same on two polls in a row,
//! and an empty or unreadable file is retried on the next poll instead of reported.

use super::{SettingsDialog, Write};
use crate::app::{AppRequest, with_store};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::Btn;
use gpui::{Context, Div, ParentElement, Styled, Task};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// File name inside the data folder.
pub const FILE_NAME: &str = "settings.json";

/// Where the previous file goes when it cannot be compared with what Settings holds.
const BACKUP_NAME: &str = "settings.json.bak";

/// How often the file is looked at while Settings is open.
const POLL: Duration = Duration::from_secs(1);

/// Reads that found nothing usable (empty, locked) before the problem is reported.
const MAX_RETRIES: u32 = 5;

/// What identifies one version of the file: modification time and length.
pub type Stamp = (SystemTime, u64);

/// What one poll tick does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do.
    Idle,
    /// The file changed; wait for the next tick to see whether it is still changing.
    Wait,
    /// The file has the same version as on the previous tick: read it.
    Read,
}

/// The poll decision, pure. `handled` is the version already written by us or imported, `seen`
/// what the previous tick found and is waiting on, `now` what the file is now (`None` when it is
/// missing, for instance during an editor's save-by-rename). Returns the step and the new `seen`.
/// An empty file is never read: it is the middle of a truncating save, or the user emptied it.
pub fn poll_step(
    handled: Option<Stamp>,
    seen: Option<Stamp>,
    now: Option<Stamp>,
) -> (Step, Option<Stamp>) {
    match now {
        None => (Step::Idle, None),
        Some(n) if Some(n) == handled => (Step::Idle, None),
        Some((_, 0)) => (Step::Idle, None),
        Some(n) if seen == Some(n) => (Step::Read, Some(n)),
        Some(n) => (Step::Wait, Some(n)),
    }
}

/// What to do with the result of reading the file.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadOutcome {
    /// Nothing usable yet (a read error such as a sharing violation, or no text): try again on
    /// the next tick without telling the user.
    Retry,
    Import(String),
}

/// Outcome of importing the JSON file, used by `json_found` to decide whether the existing file
/// must be backed up before rewriting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonImportOutcome {
    /// Parsed cleanly with no rejected values or unknown keys.
    Clean,
    /// Parsed cleanly, but at least one key was rejected or unknown.
    Problems,
    /// The file could not be imported at all (syntax error, wrong shape, oversized).
    Failed,
}

/// Baseline after an import attempt:
/// - A failed import (parse error, non-object, cross-field error) keeps `previous` unchanged.
/// - Rejected keys keep their `previous` baseline value (or are removed if absent in `previous`)
///   so rejected edits are not baked into the baseline as if they had been accepted.
pub fn next_baseline(previous: &str, text: &str, failed: bool, rejected_keys: &[&str]) -> String {
    if failed {
        return previous.to_string();
    }
    if rejected_keys.is_empty() {
        return text.to_string();
    }
    let Ok(serde_json::Value::Object(mut doc)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        return previous.to_string();
    };
    let prev_map = match serde_json::from_str::<serde_json::Value>(previous) {
        Ok(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    for &key in rejected_keys {
        match prev_map.get(key) {
            Some(v) => {
                doc.insert(key.to_string(), v.clone());
            }
            None => {
                doc.remove(key);
            }
        }
    }
    serde_json::to_string(&serde_json::Value::Object(doc)).unwrap_or_else(|_| previous.to_string())
}

pub fn classify_read(r: Result<String, String>) -> ReadOutcome {
    match r {
        Ok(t) if !t.trim().is_empty() => ReadOutcome::Import(t),
        _ => ReadOutcome::Retry,
    }
}

#[derive(Default)]
struct WatchShared {
    path: Option<PathBuf>,
    handled: Option<Stamp>,
    busy: bool,
    epoch: u64,
}

struct BgCancel(Arc<AtomicBool>);

impl Drop for BgCancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct PendingJsonOpen {
    path: PathBuf,
    backup: Option<String>,
}

#[derive(Default)]
pub struct JsonView {
    path: Option<PathBuf>,
    /// The version of the file already handled (written by us, or imported).
    handled: Option<Stamp>,
    /// The file text as last written or last imported; empty before the first write.
    baseline: String,
    /// Baselines computed by `json_import` waiting for their `write_all` (`seq`) to succeed.
    pending_baselines: Vec<(u64, String)>,
    /// Deferred `open_json` file rewrite/open waiting for in-flight store write(s) to succeed.
    pending_open: Option<PendingJsonOpen>,
    /// Consecutive reads that gave nothing usable.
    retries: u32,
    /// The button's work (read, import, write, open) is running: the poll stays out of the way,
    /// so it can never take our own write for an edit.
    busy: bool,
    /// Monotonic generation bumped on every state transition so stale background reads are dropped.
    epoch: u64,
    /// Receives `Step::Read` events on the UI thread (zero wakeups when the file is unchanged).
    watch: Option<Task<()>>,
    /// Runs the 1 s poll timer and metadata checks strictly on `BackgroundExecutor`.
    bg_watch: Option<Task<()>>,
    bg_cancel: Option<BgCancel>,
    /// State shared with the background watcher so unchanged polls avoid the UI thread.
    shared: Arc<std::sync::Mutex<WatchShared>>,
}

impl JsonView {
    fn bump_sync_watch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.path = self.path.clone();
        g.handled = self.handled;
        g.busy = self.busy;
        g.epoch = self.epoch;
    }

    fn accept_read(&self, epoch: u64) -> bool {
        !self.busy && epoch == self.epoch
    }

    pub(super) fn commit_pending_baseline(&mut self, seq: u64) {
        if let Some(pos) = self.pending_baselines.iter().position(|(s, _)| *s == seq) {
            let (_, base) = self.pending_baselines.remove(pos);
            self.baseline = base;
        }
    }

    pub(super) fn drop_pending_baseline(&mut self, seq: u64) {
        self.pending_baselines.retain(|(s, _)| *s != seq);
    }

    pub(super) fn abort_pending_on_reconcile(
        &mut self,
        persisted: &nekoterm_store::settings::AppSettings,
    ) {
        self.pending_baselines.clear();
        if self.pending_open.take().is_some() {
            self.busy = false;
            self.bump_sync_watch();
        }
        if !self.baseline.is_empty() {
            self.baseline = nekoterm_store::settings_json::export(persisted);
        }
    }
}

pub fn stamp_of(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Write `text` to `path` through a temporary file in the same folder: owner-only from the
/// start, flushed to disk, then renamed over `path`.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let nonce: u64 = nekoterm_store::util::random_bytes::<8>()
        .map(u64::from_le_bytes)
        .unwrap_or_else(|_| u64::from(std::process::id()));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(FILE_NAME);
    let tmp = dir.join(format!("{name}.{}.{nonce:x}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    nekoterm_core::platform::private_file(&mut opts);
    let mut f = opts.open(&tmp)?;
    let written = (|| {
        nekoterm_core::platform::restrict_file(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()
    })();
    drop(f);
    let done = written.and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Read the file, refusing one over the import limit without reading it all.
fn read_limited(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    let f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    f.take(nekoterm_store::settings_json::MAX_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    String::from_utf8(buf).map_err(|_| "the file is not valid UTF-8 text".to_string())
}

/// What the button's first step found.
struct Found {
    path: PathBuf,
    /// The file as it is now: `None` when there is none.
    existing: Option<Result<String, String>>,
}

impl SettingsDialog {
    /// The "Open settings as JSON" button, shown in the header beside the search field.
    pub(super) fn json_button(
        &mut self,
        p: &crate::ui::palette::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        gpui::div().flex_none().child(
            Btn::secondary("settings-open-json", "Open settings as JSON", p)
                .on(cx.listener(|this, _e, _w, cx| this.open_json(cx))),
        )
    }

    fn open_json(&mut self, cx: &mut Context<Self>) {
        if crate::app::is_temporary(cx) {
            self.toast(
                ToastLevel::Warning,
                "The temporary data folder saves nothing, so there is no settings file.",
                cx,
            );
            return;
        }
        if self.json.busy {
            return;
        }
        self.json.busy = true;
        self.json.bump_sync_watch();
        // Settings still waiting in the debounce queue belong in the file.
        self.flush(cx);
        with_store(
            cx,
            |svc| -> Result<Found, String> {
                let dir = svc
                    .store()
                    .path()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                    .ok_or_else(|| "This session has no data folder on disk.".to_string())?;
                let path = dir.join(FILE_NAME);
                let existing = path.exists().then(|| read_limited(&path));
                Ok(Found { path, existing })
            },
            |this, r, cx| match r {
                Some(Ok(found)) => this.json_found(found, cx),
                Some(Err(e)) => {
                    this.json.busy = false;
                    this.json.bump_sync_watch();
                    this.toast(ToastLevel::Error, e, cx);
                }
                None => {
                    this.json.busy = false;
                    this.json.bump_sync_watch();
                }
            },
        );
    }

    /// Second step: take in unimported edits from a file that is already there, then write.
    fn json_found(&mut self, found: Found, cx: &mut Context<Self>) {
        let Found { path, existing } = found;
        let mut backup: Option<String> = None;
        match existing {
            Some(Ok(text)) if !text.trim().is_empty() && text != self.json.baseline => {
                if self.json.baseline.is_empty() {
                    // A file from an earlier run: it cannot be told apart from stale values, so it
                    // is kept as a backup instead of being imported or overwritten silently.
                    if text != nekoterm_store::settings_json::export(&self.s) {
                        backup = Some(text);
                    }
                } else if self.json_import(&text, cx) != JsonImportOutcome::Clean {
                    // The file had a syntax error, wrong shape, rejected values, or unknown keys:
                    // keep it as a backup before rewriting so the user's edits are not lost.
                    backup = Some(text);
                }
            }
            Some(Err(e)) => {
                self.json.busy = false;
                self.json.bump_sync_watch();
                self.toast(
                    ToastLevel::Error,
                    format!(
                        "Could not read {}: {e}. Nothing was changed.",
                        path.display()
                    ),
                    cx,
                );
                return;
            }
            _ => {}
        }
        if self.writes.is_busy() {
            self.json.pending_open = Some(PendingJsonOpen { path, backup });
            return;
        }
        self.finish_json_open(PendingJsonOpen { path, backup }, cx);
    }

    pub(super) fn json_on_writes_settled(&mut self, persisted: bool, cx: &mut Context<Self>) {
        if let Some(open) = self.json.pending_open.take() {
            if persisted {
                self.finish_json_open(open, cx);
            } else {
                self.json.busy = false;
                self.json.bump_sync_watch();
            }
        }
    }

    fn finish_json_open(&mut self, open: PendingJsonOpen, cx: &mut Context<Self>) {
        let PendingJsonOpen { path, backup } = open;
        let text = nekoterm_store::settings_json::export(&self.s);
        let written = text.clone();
        let target = path.clone();
        let bak = backup.is_some();
        with_store(
            cx,
            move |_svc| -> Result<(Option<Stamp>, Option<String>), String> {
                if let Some(old) = &backup {
                    let b = target.with_file_name(BACKUP_NAME);
                    write_atomic(&b, old).map_err(|e| {
                        format!("Could not keep the old file as {}: {e}", b.display())
                    })?;
                }
                write_atomic(&target, &text).map_err(|e| {
                    format!(
                        "Could not replace {} ({e}). If an editor has the file open and locks it, close it there and try again.",
                        target.display()
                    )
                })?;
                // The stamp is taken before the editor starts, so nothing it does is mistaken
                // for our own write.
                let stamp = stamp_of(&target);
                let open_err = nekoterm_core::platform::open_in_editor(&target)
                    .err()
                    .map(|e| format!("Could not open an editor: {e}"));
                Ok((stamp, open_err))
            },
            move |this, r, cx| {
                this.json.busy = false;
                match r {
                    Some(Ok((stamp, open_err))) => {
                        this.json.path = Some(path.clone());
                        this.json.baseline = written;
                        this.json.handled = stamp;
                        this.json.retries = 0;
                        this.json.bump_sync_watch();
                        this.start_json_watch(cx);
                        let mut msg = match open_err {
                            None => "Opened the settings file. Save it to apply changes; \
                                     this stops when Settings is closed."
                                .to_string(),
                            Some(e) => format!("{e}. The file is {}.", path.display()),
                        };
                        if bak {
                            msg.push_str(&format!(" The previous file is kept as {BACKUP_NAME}."));
                        }
                        this.toast(ToastLevel::Info, msg, cx);
                    }
                    Some(Err(e)) => {
                        this.json.bump_sync_watch();
                        this.toast(ToastLevel::Error, e, cx);
                    }
                    None => this.json.bump_sync_watch(),
                }
            },
        );
    }

    fn start_json_watch(&mut self, cx: &mut Context<Self>) {
        if self.json.watch.is_some() {
            return;
        }
        let shared = self.json.shared.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let bg = cx.background_executor().clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(u64, Stamp, Result<String, String>)>(2);
        self.json.bg_cancel = Some(BgCancel(cancel));
        self.json.bg_watch = Some(cx.background_executor().spawn(async move {
            let mut seen: Option<Stamp> = None;
            let mut last_epoch = u64::MAX;
            loop {
                bg.timer(POLL).await;
                if cancel_bg.load(Ordering::Acquire) || tx.is_closed() {
                    break;
                }
                let (path, handled, busy, epoch) = {
                    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    (g.path.clone(), g.handled, g.busy, g.epoch)
                };
                if epoch != last_epoch {
                    seen = None;
                    last_epoch = epoch;
                }
                if busy {
                    seen = None;
                    continue;
                }
                let Some(path) = path else {
                    seen = None;
                    continue;
                };
                let now = stamp_of(&path);
                {
                    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if g.busy || g.epoch != epoch {
                        seen = None;
                        last_epoch = g.epoch;
                        continue;
                    }
                }
                let (step, next_seen) = poll_step(handled, seen, now);
                seen = next_seen;
                let (Step::Read, Some(stamp)) = (step, now) else {
                    continue;
                };
                let read = read_limited(&path);
                {
                    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if g.busy || g.epoch != epoch {
                        seen = None;
                        last_epoch = g.epoch;
                        continue;
                    }
                }
                if tx.send((epoch, stamp, read)).await.is_err() {
                    break;
                }
            }
        }));
        self.json.watch = Some(cx.spawn(async move |this, cx| {
            while let Some((epoch, stamp, read)) = rx.recv().await {
                if this
                    .update(cx, |d, cx| d.json_read_checked(epoch, stamp, read, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn json_read_checked(
        &mut self,
        epoch: u64,
        stamp: Stamp,
        read: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.json.accept_read(epoch) {
            return;
        }
        self.json_read(stamp, read, cx);
        self.json.bump_sync_watch();
    }

    /// The file was read. The version counts as handled only when it was usable, or after enough
    /// retries; until then the next tick reads it again.
    fn json_read(&mut self, stamp: Stamp, read: Result<String, String>, cx: &mut Context<Self>) {
        if self.json.busy {
            return;
        }
        let err = read.as_ref().err().cloned();
        match classify_read(read) {
            ReadOutcome::Retry => {
                self.json.retries += 1;
                if self.json.retries >= MAX_RETRIES {
                    self.json.retries = 0;
                    self.json.handled = Some(stamp);
                    if let Some(e) = err {
                        self.toast(
                            ToastLevel::Error,
                            format!("Could not read the settings file: {e}"),
                            cx,
                        );
                    }
                }
            }
            ReadOutcome::Import(text) => {
                self.json.retries = 0;
                self.json.handled = Some(stamp);
                self.json_import(&text, cx);
            }
        }
    }

    /// Import `text` against the baseline and apply what it changes, then advance the baseline
    /// for accepted keys while keeping rejected keys and failed parses out of the baseline.
    fn json_import(&mut self, text: &str, cx: &mut Context<Self>) -> JsonImportOutcome {
        // Compare against what the dialog holds now, edits still queued included.
        self.flush(cx);
        let mut imp =
            nekoterm_store::settings_json::import_since(&self.s, text, &self.json.baseline);
        // The registry checks type and range; the installed themes are known here.
        let known_theme = crate::app::themes(cx)
            .iter()
            .any(|t| t.id == imp.settings.theme_id);
        if !known_theme && imp.report.applied.iter().any(|k| k == "theme_id") {
            let cur = self.s.clone();
            imp.reject_applied(&cur, "theme_id", "no theme has this id");
        }
        let rejected_keys: Vec<&str> = imp.report.rejected.iter().map(|r| r.key.as_str()).collect();
        let next_base = next_baseline(
            &self.json.baseline,
            text,
            imp.report.failed.is_some(),
            &rejected_keys,
        );
        let report = &imp.report;
        let outcome = if report.failed.is_some() {
            JsonImportOutcome::Failed
        } else if report.has_problems() {
            JsonImportOutcome::Problems
        } else {
            JsonImportOutcome::Clean
        };
        let level = if report.failed.is_some() {
            ToastLevel::Error
        } else if report.has_problems() {
            ToastLevel::Warning
        } else if report.applied.is_empty() {
            ToastLevel::Info
        } else {
            ToastLevel::Success
        };
        let mut summary = report.summary();
        if report.applied.iter().any(|k| k == "font_family") {
            summary.push_str(" The font name is not checked against the installed fonts.");
        }
        if !report.applied.is_empty() {
            let keys: Vec<String> = report.applied.clone();
            let for_store = imp.clone();
            let w: Write = Arc::new(move |s| for_store.apply_to(s));
            imp.apply_to(&mut self.s);
            if keys.iter().any(|k| k == "keybindings") {
                self.keymap = crate::actions::Keymap::from_overrides(&self.s.keybindings);
                self.kb_base = self.s.keybindings.clone();
                // Anything half-done in the shortcut list refers to the old bindings.
                self.key_edit = super::KeyEdit::Idle;
                self.key_msg = None;
            }
            let seq = self.write_all(vec![w], cx);
            self.json.pending_baselines.push((seq, next_base));
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            self.sync_widgets(&refs, cx);
        } else {
            self.json.baseline = next_base;
        }
        cx.emit(AppRequest::Toast(level, summary));
        cx.notify();
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn st(secs: u64, len: u64) -> Stamp {
        (UNIX_EPOCH + Duration::from_secs(secs), len)
    }

    /// E-4: "Edit as JSON" opens the file in a text editor; the file manager would hand it to
    /// whatever the system has registered for .json.
    #[test]
    fn edit_as_json_opens_an_editor_not_the_file_manager() {
        let src = include_str!("json_view.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(prod.contains("platform::open_in_editor("));
        assert!(!prod.contains("open_in_file_manager"));
    }

    #[test]
    fn our_own_write_is_never_read() {
        let ours = Some(st(10, 500));
        assert_eq!(poll_step(ours, None, ours), (Step::Idle, None));
        assert_eq!(poll_step(ours, ours, ours), (Step::Idle, None));
    }

    #[test]
    fn a_change_is_read_only_after_it_is_stable_across_two_ticks() {
        let handled = Some(st(10, 500));
        let a = Some(st(20, 480));
        let (s1, seen) = poll_step(handled, None, a);
        assert_eq!(s1, Step::Wait);
        assert_eq!(seen, a);
        assert_eq!(poll_step(handled, seen, a), (Step::Read, a));
        // Still changing: the wait starts over.
        let b = Some(st(21, 490));
        assert_eq!(poll_step(handled, seen, b), (Step::Wait, b));
    }

    #[test]
    fn an_empty_or_missing_file_is_left_alone() {
        let handled = Some(st(10, 500));
        assert_eq!(
            poll_step(handled, None, Some(st(20, 0))),
            (Step::Idle, None)
        );
        assert_eq!(
            poll_step(handled, Some(st(20, 0)), None),
            (Step::Idle, None)
        );
        // Without a baseline version a new file is also read once stable.
        let a = Some(st(5, 9));
        assert_eq!(poll_step(None, a, a), (Step::Read, a));
    }

    #[test]
    fn an_unreadable_or_blank_file_is_retried_not_reported() {
        assert_eq!(
            classify_read(Err("sharing violation".into())),
            ReadOutcome::Retry
        );
        assert_eq!(classify_read(Ok(String::new())), ReadOutcome::Retry);
        assert_eq!(classify_read(Ok("  \r\n".into())), ReadOutcome::Retry);
        assert_eq!(
            classify_read(Ok("{}".into())),
            ReadOutcome::Import("{}".into())
        );
    }

    #[test]
    fn baseline_diff_import_keeps_a_ui_change_made_after_the_snapshot() {
        use nekoterm_store::settings::AppSettings;
        use nekoterm_store::settings_json::{export, import_since};
        let file = export(&AppSettings::default());
        let now = AppSettings {
            scrollback_lines: 123,
            ..AppSettings::default()
        };
        let edited = file.replace("\"cursor_blink\": false", "\"cursor_blink\": true");
        let imp = import_since(&now, &edited, &file);
        assert_eq!(imp.settings.scrollback_lines, 123);
        assert!(imp.settings.cursor_blink);
    }

    #[test]
    fn failed_import_preserves_the_previous_valid_baseline() {
        use nekoterm_store::settings::AppSettings;
        use nekoterm_store::settings_json::{export, import_since};

        let base = export(&AppSettings::default());
        // User makes a UI edit after opening JSON.
        let now = AppSettings {
            scrollback_lines: 4321,
            ..AppSettings::default()
        };
        // User saves malformed JSON in the external editor.
        let broken = "{ \"cursor_blink\": ";
        let bad = import_since(&now, broken, &base);
        assert!(bad.report.failed.is_some());
        let kept = next_baseline(&base, broken, bad.report.failed.is_some(), &[]);
        assert_eq!(kept, base, "malformed text must not replace the baseline");

        // User fixes the syntax error and saves. Because the valid baseline was kept, the
        // untouched scrollback_lines in the file does NOT overwrite the UI change.
        let fixed = base.replace("\"cursor_blink\": false", "\"cursor_blink\": true");
        let imp = import_since(&now, &fixed, &kept);
        assert!(imp.report.failed.is_none());
        assert_eq!(imp.settings.scrollback_lines, 4321);
        assert!(imp.settings.cursor_blink);
        assert_eq!(next_baseline(&kept, &fixed, false, &[]), fixed);
    }

    #[test]
    fn rejected_keys_are_not_baked_into_the_baseline() {
        use nekoterm_store::settings::AppSettings;
        use nekoterm_store::settings_json::{export, import_since};

        let cur = AppSettings::default();
        let base = export(&cur);
        // Edit both cursor_blink (valid) and theme_id (rejected by caller as unknown theme).
        let edited = base
            .replace("\"cursor_blink\": false", "\"cursor_blink\": true")
            .replace(
                &format!("\"theme_id\": \"{}\"", cur.theme_id),
                "\"theme_id\": \"not-yet-installed\"",
            );
        let mut imp = import_since(&cur, &edited, &base);
        imp.reject_applied(&cur, "theme_id", "no theme has this id");
        let rejected: Vec<&str> = imp.report.rejected.iter().map(|r| r.key.as_str()).collect();
        let next = next_baseline(&base, &edited, false, &rejected);
        // cursor_blink advanced in baseline, so re-importing does not re-apply it,
        // while theme_id stayed at its previous baseline value so once the theme is installed
        // the next save still sees theme_id as changed and applies it.
        let later = import_since(&imp.settings, &edited, &next);
        assert_eq!(later.report.applied, vec!["theme_id"]);
        assert!(later.report.unchanged.is_empty());
    }

    #[test]
    fn write_atomic_replaces_the_file_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        write_atomic(&path, "first").unwrap();
        write_atomic(&path, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec![FILE_NAME.to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        write_atomic(&path, "x").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }

    #[test]
    fn a_failed_write_leaves_the_old_file_and_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        // The target is a directory, so the final rename fails.
        let path = dir.path().join(FILE_NAME);
        std::fs::create_dir(&path).unwrap();
        assert!(write_atomic(&path, "x").is_err());
        let count = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(count, 1);
    }

    #[test]
    fn the_stamp_changes_when_the_content_length_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        assert!(stamp_of(&path).is_none());
        write_atomic(&path, "a").unwrap();
        let a = stamp_of(&path);
        write_atomic(&path, "abc").unwrap();
        assert_ne!(a, stamp_of(&path));
    }

    #[test]
    fn an_oversized_file_is_not_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let big = "x".repeat(nekoterm_store::settings_json::MAX_BYTES + 10);
        std::fs::write(&path, &big).unwrap();
        let t = read_limited(&path).unwrap();
        assert_eq!(t.len(), nekoterm_store::settings_json::MAX_BYTES + 1);
    }

    #[test]
    fn stale_generation_json_read_is_ignored() {
        let mut j = JsonView::default();
        let g0 = j.epoch;
        assert!(j.accept_read(g0));
        j.busy = true;
        j.bump_sync_watch();
        assert!(!j.accept_read(g0), "busy + old generation rejected");
        j.busy = false;
        j.bump_sync_watch();
        assert!(
            !j.accept_read(g0),
            "stale generation rejected after busy clears"
        );
        assert!(j.accept_read(j.epoch), "current generation accepted");
    }

    #[test]
    fn json_baseline_commits_only_on_write_success_and_resets_on_reconcile() {
        let mut j = JsonView::default();
        let persisted = nekoterm_store::settings::AppSettings::default();
        let base0 = nekoterm_store::settings_json::export(&persisted);
        j.baseline = base0.clone();

        let mut edited = persisted.clone();
        edited.font_size = 20.0;
        let base_edited = nekoterm_store::settings_json::export(&edited);

        // Simulate failed write_all(seq=1): pending baseline is dropped and baseline stays at persisted.
        j.pending_baselines.push((1, base_edited.clone()));
        assert_eq!(
            j.baseline, base0,
            "baseline must not advance before write_all succeeds"
        );
        j.drop_pending_baseline(1);
        j.abort_pending_on_reconcile(&persisted);
        assert_eq!(j.baseline, base0);

        // Retrying with the same edit still sees a diff against baseline.
        let imp =
            nekoterm_store::settings_json::import_since(&persisted, &base_edited, &j.baseline);
        assert_eq!(imp.report.applied, vec!["font_size".to_string()]);

        // On write_all(seq=2) success, baseline advances to the committed text.
        j.pending_baselines.push((2, base_edited.clone()));
        j.commit_pending_baseline(2);
        assert_eq!(j.baseline, base_edited);
    }
}
