//! Directory compare & sync dialog: pure diff/selection state (`CompareState`) and the
//! [`CompareDialog`] modal for reviewing and applying local ↔ remote SFTP folder syncs.

use super::board::plain_error;
use super::model::{format_size, safe_text};
use crate::ui::flex::LayoutExt;
use crate::ui::list::{SCROLLBAR_GUTTER, virtual_list};
use crate::ui::modal::{ModalKey, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::widgets::{Btn, ButtonKind, button, checkbox, segment, segmented};
use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    AnyElement, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render,
    StatefulInteractiveElement, Styled, Task, UniformListScrollHandle, Window, div, px,
};
use nekoterm_core::ssh::runtime;
use nekoterm_core::ssh::sftp::{
    CancellationToken, CompareOptions, CompareResult, DiffEntry, DiffStatus, EntryMeta,
    PlannedAction, RemotePath, SftpClient, SftpError, SyncDirection, SyncOp, compare_dirs,
    plan_sync_result,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// A comparison older than this is not applied: Apply scans again first. Files change under a
/// sync that waits in an open dialog.
pub const SCAN_MAX_AGE: Duration = Duration::from_secs(5 * 60);

/// [`SCAN_MAX_AGE`] in whole minutes, for the texts that name it.
pub fn scan_max_age_minutes() -> u64 {
    SCAN_MAX_AGE.as_secs() / 60
}

/// A moment on both clocks. The steady clock stops while some systems sleep and the wall clock does
/// not, so a result counts as old when either says so.
#[derive(Clone, Copy, Debug)]
pub struct ScanClock {
    pub mono: Instant,
    pub wall: SystemTime,
}

impl ScanClock {
    pub fn now() -> Self {
        Self {
            mono: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// Time from `self` to `now`: the larger of the two clocks' readings.
    pub fn age_at(&self, now: ScanClock) -> Duration {
        let mono = now.mono.saturating_duration_since(self.mono);
        let wall = now.wall.duration_since(self.wall).unwrap_or_default();
        mono.max(wall)
    }

    /// Is a result made at `self` too old to apply at `now`?
    pub fn too_old_at(&self, now: ScanClock) -> bool {
        self.age_at(now) > SCAN_MAX_AGE
    }
}

/// Where a forced rescan (Apply on an old result) is in its life, for the dialog's notice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RescanNotice {
    None,
    /// Apply found the result too old; the new scan is running.
    Redoing,
    /// The new scan is in; the user has not pressed Apply on it yet.
    Redone,
}

/// The line that says sync items were left alone because they changed after the scan (one text for
/// deletes and for copies).
pub fn changed_since_scan_text(count: usize) -> String {
    format!(
        "{count} item{} changed since the scan and {} left alone. Compare again to review {}.",
        if count == 1 { "" } else { "s" },
        if count == 1 { "was" } else { "were" },
        if count == 1 { "it" } else { "them" },
    )
}
/// Current scan lifecycle state of the Compare & Sync dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanPhase {
    Scanning,
    Ready,
    Error(String),
}

/// One displayed row combining a [`DiffEntry`], its [`PlannedAction`], and user check state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompareRow {
    pub entry: DiffEntry,
    pub action: PlannedAction,
    pub checked: bool,
}

impl CompareRow {
    pub fn actionable(&self) -> bool {
        self.action.op != SyncOp::Skip
    }
}

/// Live counts and byte totals of checked sync operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncSummary {
    pub uploads: usize,
    pub upload_bytes: u64,
    pub remote_overwrites: usize,
    pub downloads: usize,
    pub download_bytes: u64,
    pub deletes_remote: usize,
    pub deletes_local: usize,
    pub total_checked: usize,
}

impl SyncSummary {
    pub fn total_deletes(self) -> usize {
        self.deletes_remote + self.deletes_local
    }
}

/// Pure, UI-free state machine for directory comparison and sync selection.
#[derive(Clone, Debug)]
pub struct CompareState {
    pub phase: ScanPhase,
    pub scan_gen: u64,
    pub direction: SyncDirection,
    show_unchanged: bool,
    pub include_hidden: bool,
    pub allow_deletes: bool,
    pub result: Option<CompareResult>,
    rows: Vec<CompareRow>,
    /// When the scan behind `result` finished. `None` while scanning or after an error.
    pub scanned_at: Option<ScanClock>,
    /// Set when Apply found the result too old and started a new scan instead.
    pub rescan_notice: RescanNotice,
    /// Rows the user had unchecked when a forced rescan began: unchecked again in the new result if the
    /// same path is still planned with the same op (a change to the file does not re-include it).
    keep_unchecked: Vec<CompareRow>,
    /// Cached visible row indices into `rows`; invalidated when `rows` or `show_unchanged` changes,
    /// NOT when row checkboxes are toggled.
    cached_visible: Arc<Vec<usize>>,
}

impl Default for CompareState {
    fn default() -> Self {
        Self::new()
    }
}

impl CompareState {
    pub fn new() -> Self {
        Self {
            phase: ScanPhase::Scanning,
            scan_gen: 0,
            direction: SyncDirection::UploadChanges,
            show_unchanged: false,
            include_hidden: false,
            allow_deletes: false,
            result: None,
            rows: Vec::new(),
            scanned_at: None,
            rescan_notice: RescanNotice::None,
            keep_unchecked: Vec::new(),
            cached_visible: Arc::new(Vec::new()),
        }
    }

    pub fn compare_options(&self) -> CompareOptions {
        CompareOptions {
            include_hidden: self.include_hidden,
            ..CompareOptions::default()
        }
    }

    /// Start a new scan generation, invalidating any earlier in-flight scan and clearing
    /// `allow_deletes`, `result`, and `rows` so a refresh never arms deletes on newly found files.
    pub fn begin_scan(&mut self) -> u64 {
        self.scan_gen = self.scan_gen.wrapping_add(1);
        self.phase = ScanPhase::Scanning;
        self.allow_deletes = false;
        self.result = None;
        self.rows.clear();
        self.refresh_visible_indices();
        self.scanned_at = None;
        self.rescan_notice = RescanNotice::None;
        self.keep_unchecked.clear();
        self.scan_gen
    }

    /// [`begin_scan`](Self::begin_scan) for the scan Apply starts when the result is too old: what the user
    /// had unchecked stays unchecked where the same path is planned with the same op, so the second Apply does not copy
    /// files they left out.
    pub fn begin_rescan(&mut self) -> u64 {
        let mut keep = std::mem::take(&mut self.keep_unchecked);
        keep.extend(
            self.rows
                .iter()
                .filter(|r| r.actionable() && !r.checked)
                .cloned(),
        );
        let g = self.begin_scan();
        self.keep_unchecked = keep;
        self.rescan_notice = RescanNotice::Redoing;
        g
    }

    /// Apply a completed scan result. Returns `false` when `scan_gen` is stale and dropped.
    pub fn finish_scan(&mut self, scan_gen: u64, res: Result<CompareResult, String>) -> bool {
        self.finish_scan_at(scan_gen, res, ScanClock::now())
    }

    /// [`finish_scan`](Self::finish_scan) with the time the scan finished given (a clock to test with).
    pub fn finish_scan_at(
        &mut self,
        scan_gen: u64,
        res: Result<CompareResult, String>,
        now: ScanClock,
    ) -> bool {
        if scan_gen != self.scan_gen {
            return false;
        }
        match res {
            Ok(result) => {
                if !result.allows_mirror_deletes() {
                    self.allow_deletes = false;
                }
                self.result = Some(result);
                self.scanned_at = Some(now);
                self.phase = ScanPhase::Ready;
                self.recompute_plan();
                let keep = std::mem::take(&mut self.keep_unchecked);
                let (deferred_deletes, apply_now): (Vec<CompareRow>, Vec<CompareRow>) =
                    if self.allow_deletes {
                        (Vec::new(), keep)
                    } else {
                        keep.into_iter().partition(|k| is_delete_op(k.action.op))
                    };
                self.keep_unchecked = deferred_deletes;
                for row in &mut self.rows {
                    if apply_now.iter().any(|k| {
                        k.entry.rel_path == row.entry.rel_path && k.action.op == row.action.op
                    }) {
                        row.checked = false;
                    }
                }
                if self.rescan_notice == RescanNotice::Redoing {
                    self.rescan_notice = RescanNotice::Redone;
                }
            }
            Err(err) => {
                self.allow_deletes = false;
                self.result = None;
                self.rows.clear();
                self.refresh_visible_indices();
                self.scanned_at = None;
                self.keep_unchecked.clear();
                self.rescan_notice = RescanNotice::None;
                self.phase = ScanPhase::Error(err);
            }
        }
        true
    }

    /// How old the result is at `now`; `None` when there is none.
    pub fn scan_age(&self, now: ScanClock) -> Option<Duration> {
        self.scanned_at.map(|t| t.age_at(now))
    }

    /// Is the result older than [`SCAN_MAX_AGE`]? Then Apply scans again instead of applying it.
    pub fn is_stale(&self, now: ScanClock) -> bool {
        self.scanned_at.is_some_and(|t| t.too_old_at(now))
    }

    /// `Scanned N min ago`, for the dialog header.
    pub fn scan_age_text(&self, now: ScanClock) -> Option<String> {
        let mins = self.scan_age(now)?.as_secs() / 60;
        Some(if mins == 0 {
            "Scanned just now".into()
        } else {
            format!("Scanned {mins} min ago")
        })
    }

    /// True when Mirror deletes may be enabled (Mirror mode AND a complete, non-truncated scan).
    pub fn deletes_permitted(&self) -> bool {
        self.direction.is_mirror()
            && self
                .result
                .as_ref()
                .is_some_and(CompareResult::allows_mirror_deletes)
    }

    /// Switch sync direction. Always clears `allow_deletes` so deletes remain strictly opt-in.
    pub fn set_direction(&mut self, direction: SyncDirection) {
        if self.direction == direction {
            return;
        }
        self.direction = direction;
        self.allow_deletes = false;
        self.keep_unchecked.clear();
        self.recompute_plan();
    }

    /// Enable or disable deletes (only permitted in Mirror modes with a complete scan).
    pub fn set_allow_deletes(&mut self, allow: bool) {
        let effective = allow && self.deletes_permitted();
        if self.allow_deletes == effective {
            return;
        }
        self.allow_deletes = effective;
        self.recompute_plan();
        if self.allow_deletes && !self.keep_unchecked.is_empty() {
            let (apply_now, remaining): (Vec<CompareRow>, Vec<CompareRow>) =
                std::mem::take(&mut self.keep_unchecked)
                    .into_iter()
                    .partition(|k| is_delete_op(k.action.op));
            self.keep_unchecked = remaining;
            for row in &mut self.rows {
                if apply_now
                    .iter()
                    .any(|k| k.entry.rel_path == row.entry.rel_path && k.action.op == row.action.op)
                {
                    row.checked = false;
                }
            }
        }
    }

    pub fn set_show_unchanged(&mut self, show: bool) {
        if self.show_unchanged != show {
            self.show_unchanged = show;
            self.refresh_visible_indices();
        }
    }

    pub fn set_include_hidden(&mut self, include: bool) {
        self.include_hidden = include;
    }

    fn refresh_visible_indices(&mut self) {
        self.cached_visible = Arc::new(
            self.rows
                .iter()
                .enumerate()
                .filter(|(_, r)| self.show_unchanged || r.entry.status != DiffStatus::Same)
                .map(|(i, _)| i)
                .collect(),
        );
    }

    fn recompute_plan(&mut self) {
        let Some(res) = &self.result else {
            self.rows.clear();
            self.refresh_visible_indices();
            return;
        };
        if !res.allows_mirror_deletes() {
            self.allow_deletes = false;
        }
        let allow_deletes = self.allow_deletes && self.direction.is_mirror();
        let planned = plan_sync_result(res, self.direction, allow_deletes);
        let mut by_path: HashMap<String, PlannedAction> = HashMap::with_capacity(planned.len());
        for act in planned {
            by_path.insert(act.rel_path.clone(), act);
        }
        self.rows = res
            .entries
            .iter()
            .filter_map(|entry| {
                let action = by_path.remove(&entry.rel_path)?;
                let checked = action.op != SyncOp::Skip;
                Some(CompareRow {
                    entry: entry.clone(),
                    action,
                    checked,
                })
            })
            .collect();
        self.refresh_visible_indices();
    }

    /// Cached row indices currently visible in the diff table.
    pub fn visible_indices(&self) -> &[usize] {
        &self.cached_visible
    }

    /// Cheaply clone the cached visible indices `Arc` for virtualized rendering.
    pub(crate) fn visible_indices_arc(&self) -> Arc<Vec<usize>> {
        Arc::clone(&self.cached_visible)
    }

    /// Toggle the checked state of a single row (ignored for `Skip` rows).
    pub fn toggle_row(&mut self, idx: usize) {
        if let Some(row) = self.rows.get_mut(idx)
            && row.actionable()
        {
            row.checked = !row.checked;
        }
    }

    /// Check all actionable rows.
    pub fn select_all(&mut self) {
        for row in &mut self.rows {
            if row.actionable() {
                row.checked = true;
            }
        }
    }

    /// Uncheck all rows.
    pub fn select_none(&mut self) {
        for row in &mut self.rows {
            row.checked = false;
        }
    }

    /// Count of rows currently planned as deletes (checked or unchecked) when Mirror + allow_deletes.
    pub fn planned_delete_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| matches!(r.action.op, SyncOp::DeleteRemote | SyncOp::DeleteLocal))
            .count()
    }

    /// Checked actions ordered safely for execution (parent dirs before children for transfers,
    /// children before parent dirs for deletes).
    pub fn checked_actions(&self) -> Vec<PlannedAction> {
        let Some(res) = &self.result else {
            return Vec::new();
        };
        let checked_paths: HashMap<&str, bool> = self
            .rows
            .iter()
            .filter(|r| r.checked && r.actionable())
            .map(|r| (r.entry.rel_path.as_str(), true))
            .collect();
        if checked_paths.is_empty() {
            return Vec::new();
        }
        let allow_deletes = self.allow_deletes && self.deletes_permitted();
        plan_sync_result(res, self.direction, allow_deletes)
            .into_iter()
            .filter(|a| a.op != SyncOp::Skip && checked_paths.contains_key(a.rel_path.as_str()))
            .collect()
    }

    /// Live summary of checked actions.
    pub fn summary(&self) -> SyncSummary {
        let mut s = SyncSummary::default();
        for row in &self.rows {
            if !row.checked || !row.actionable() {
                continue;
            }
            s.total_checked += 1;
            match row.action.op {
                SyncOp::Upload => {
                    s.uploads += 1;
                    s.upload_bytes = s.upload_bytes.saturating_add(row.action.bytes);
                    if !row.action.is_dir && row.entry.remote.is_some() {
                        s.remote_overwrites += 1;
                    }
                }
                SyncOp::Download => {
                    s.downloads += 1;
                    s.download_bytes = s.download_bytes.saturating_add(row.action.bytes);
                }
                SyncOp::DeleteRemote => s.deletes_remote += 1,
                SyncOp::DeleteLocal => s.deletes_local += 1,
                SyncOp::Skip => {}
            }
        }
        s
    }

    pub fn can_apply(&self) -> bool {
        self.phase == ScanPhase::Ready && self.summary().total_checked > 0
    }

    /// Formatted footer summary: `(main_text, optional_danger_delete_text)`.
    pub fn format_summary(&self) -> (String, Option<String>) {
        if self.phase == ScanPhase::Scanning {
            return ("Scanning folders...".into(), None);
        }
        let s = self.summary();
        if s.total_checked == 0 {
            return ("No changes selected".into(), None);
        }
        let mut parts = Vec::new();
        if s.uploads > 0 {
            parts.push(format!(
                "{} upload{} ({})",
                s.uploads,
                if s.uploads == 1 { "" } else { "s" },
                format_size(s.upload_bytes)
            ));
        }
        if s.downloads > 0 {
            parts.push(format!(
                "{} download{} ({})",
                s.downloads,
                if s.downloads == 1 { "" } else { "s" },
                format_size(s.download_bytes)
            ));
        }
        let danger = if s.deletes_remote > 0 {
            Some(format!(
                "{} remote delete{}",
                s.deletes_remote,
                if s.deletes_remote == 1 { "" } else { "s" }
            ))
        } else if s.deletes_local > 0 {
            Some(format!(
                "{} local delete{}",
                s.deletes_local,
                if s.deletes_local == 1 { "" } else { "s" }
            ))
        } else {
            None
        };
        let main = if parts.is_empty() {
            String::new()
        } else {
            parts.join(", ")
        };
        (main, danger)
    }
}

fn is_delete_op(op: SyncOp) -> bool {
    matches!(op, SyncOp::DeleteRemote | SyncOp::DeleteLocal)
}

fn direction_label(dir: SyncDirection) -> &'static str {
    match dir {
        SyncDirection::UploadChanges => "Upload",
        SyncDirection::DownloadChanges => "Download",
        SyncDirection::TwoWayNewest => "Two-way",
        SyncDirection::MirrorToRemote => "Mirror \u{2192} Remote",
        SyncDirection::MirrorToLocal => "Mirror \u{2192} Local",
    }
}

fn direction_tooltip(dir: SyncDirection) -> &'static str {
    match dir {
        SyncDirection::UploadChanges => {
            "Upload local-only, newer, or different-size files to remote"
        }
        SyncDirection::DownloadChanges => {
            "Download remote-only, newer, or different-size files to local"
        }
        SyncDirection::TwoWayNewest => {
            "Copy newer and unique files in both directions (conflicts skipped)"
        }
        SyncDirection::MirrorToRemote => {
            "Upload local changes to remote; optionally delete extra remote items"
        }
        SyncDirection::MirrorToLocal => {
            "Download remote changes to local; optionally delete extra local items"
        }
    }
}

fn status_badge(status: DiffStatus, p: &Palette) -> (&'static str, nekoterm_store::Color) {
    match status {
        DiffStatus::OnlyLocal => ("Only local", p.ok),
        DiffStatus::OnlyRemote => ("Only remote", p.accent_fg),
        DiffStatus::LocalNewer => ("Local newer", p.ok),
        DiffStatus::RemoteNewer => ("Remote newer", p.accent_fg),
        DiffStatus::SizeDiffers => ("Size differs", p.warn),
        DiffStatus::TypeConflict => ("Type conflict", p.danger),
        DiffStatus::NameConflict => ("Name conflict", p.danger),
        DiffStatus::UnsafeLocalName => ("Unsafe name", p.danger),
        DiffStatus::Same => ("Same", p.text_dim),
        DiffStatus::SkippedSymlink => ("Symlink", p.text_dim),
    }
}

fn action_badge(op: SyncOp, p: &Palette) -> (&'static str, nekoterm_store::Color) {
    match op {
        SyncOp::Upload => ("\u{2192} Upload", p.ok),
        SyncOp::Download => ("\u{2190} Download", p.accent_fg),
        SyncOp::DeleteRemote => ("\u{2715} Delete remote", p.danger),
        SyncOp::DeleteLocal => ("\u{2715} Delete local", p.danger),
        SyncOp::Skip => ("Skip", p.text_dim),
    }
}

fn format_meta_size(meta: Option<EntryMeta>) -> String {
    match meta {
        None => "\u{2014}".into(),
        Some(m) if m.is_dir => "Folder".into(),
        Some(m) => format_size(m.size),
    }
}

/// Event emitted by [`CompareDialog`] when the user applies a sync or closes the dialog.
pub enum CompareEvent {
    Apply {
        local_root: PathBuf,
        remote_root: RemotePath,
        actions: Vec<PlannedAction>,
        remote_overwrites: usize,
        /// When the scan the actions were planned from finished.
        scanned_at: ScanClock,
    },
    Close,
}

type ScanMsg = (u64, Result<CompareResult, String>);

pub struct CompareDialog {
    local_root: PathBuf,
    remote_root: RemotePath,
    client: SftpClient,
    prod_lock: bool,
    state: CompareState,
    cancel: Option<CancellationToken>,
    scan_task: Option<tokio::task::JoinHandle<()>>,
    tx: mpsc::UnboundedSender<ScanMsg>,
    _pump: Task<()>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    close_focus: FocusHandle,
    did_focus: bool,
    submitted: bool,
}

impl EventEmitter<CompareEvent> for CompareDialog {}

impl Focusable for CompareDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for CompareDialog {
    fn drop(&mut self) {
        self.cancel_scan();
    }
}

impl CompareDialog {
    pub fn new(
        local_root: PathBuf,
        remote_root: RemotePath,
        client: SftpClient,
        prod_lock: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let (tx, mut rx) = mpsc::unbounded::<ScanMsg>();
        let pump = cx.spawn(async move |this, cx| {
            while let Some((gen_id, res)) = rx.next().await {
                if this
                    .update(cx, |d, cx| {
                        if d.state.finish_scan(gen_id, res) {
                            d.cancel = None;
                            d.scan_task = None;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let close_focus = cx.focus_handle().tab_stop(true);
        let mut dialog = Self {
            local_root,
            remote_root,
            client,
            prod_lock,
            state: CompareState::new(),
            cancel: None,
            scan_task: None,
            tx,
            _pump: pump,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            close_focus,
            did_focus: false,
            submitted: false,
        };
        dialog.start_scan(cx);
        dialog
    }

    fn cancel_scan(&mut self) {
        if let Some(tok) = self.cancel.take() {
            tok.cancel();
        }
        if let Some(handle) = self.scan_task.take() {
            handle.abort();
        }
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.start_scan_as(false, cx);
    }

    /// `forced`: Apply found the result too old (what the user unchecked stays unchecked).
    fn start_scan_as(&mut self, forced: bool, cx: &mut Context<Self>) {
        self.cancel_scan();
        let gen_id = if forced {
            self.state.begin_rescan()
        } else {
            self.state.begin_scan()
        };
        let tok = CancellationToken::new();
        self.cancel = Some(tok.clone());

        let client = self.client.clone();
        let local_root = self.local_root.clone();
        let remote_root = self.remote_root.clone();
        let opts = self.state.compare_options();
        let tx = self.tx.clone();

        match runtime::spawn(async move {
            let res = compare_dirs(&client, &local_root, &remote_root, &opts, &tok).await;
            match res {
                Ok(r) => {
                    let _ = tx.unbounded_send((gen_id, Ok(r)));
                }
                Err(SftpError::Cancelled) => {
                    // Superseded or closed: nothing to report.
                }
                Err(e) => {
                    let _ = tx.unbounded_send((gen_id, Err(plain_error(&e))));
                }
            }
        }) {
            Ok(h) => {
                self.scan_task = Some(h);
            }
            Err(_) => {
                self.cancel = None;
                self.state
                    .finish_scan(gen_id, Err("Could not start folder comparison.".into()));
            }
        }
        cx.notify();
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        if self.submitted || !self.state.can_apply() {
            return;
        }
        let Some(scanned_at) = self.state.scanned_at else {
            return;
        };
        if scanned_at.too_old_at(ScanClock::now()) {
            // Too old to act on: compare again and let the user look at the new result.
            self.start_scan_as(true, cx);
            return;
        }
        let actions = self.state.checked_actions();
        if actions.is_empty() {
            return;
        }
        let remote_overwrites = self.state.summary().remote_overwrites;
        self.submitted = true;
        self.cancel_scan();
        cx.emit(CompareEvent::Apply {
            local_root: self.local_root.clone(),
            remote_root: self.remote_root.clone(),
            actions,
            remote_overwrites,
            scanned_at,
        });
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        self.submitted = true;
        self.cancel_scan();
        cx.emit(CompareEvent::Close);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.close(cx);
            cx.stop_propagation();
        }
    }

    fn render_diff_rows(
        &self,
        visible: &[usize],
        range: std::ops::Range<usize>,
        me: &Entity<Self>,
        p: Palette,
    ) -> Vec<AnyElement> {
        let mut out = Vec::with_capacity(range.len());
        let hover = p.hover;
        for vis_ix in range {
            let Some(&row_ix) = visible.get(vis_ix) else {
                continue;
            };
            let Some(row) = self.state.rows.get(row_ix) else {
                continue;
            };
            let actionable = row.actionable();
            let (st_label, st_color) = status_badge(row.entry.status, &p);
            let (act_label, act_color) = action_badge(row.action.op, &p);
            let mut path_text = safe_text(row.entry.rel_path.as_bytes());
            if row.action.is_dir {
                path_text.push('/');
            }
            let local_sz = format_meta_size(row.entry.local);
            let remote_sz = format_meta_size(row.entry.remote);
            let me_toggle = me.clone();

            let check_box = div()
                .size(px(14.0))
                .flex_none()
                .flex_center()
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(if !actionable {
                    p.disabled_fg
                } else if row.checked {
                    p.accent
                } else {
                    p.text_dim
                }))
                .bg(hsla(if !actionable {
                    p.disabled_bg
                } else if row.checked {
                    p.accent
                } else {
                    p.input_bg
                }))
                .text_color(hsla(if actionable {
                    p.accent_text
                } else {
                    p.disabled_fg
                }))
                .text_size(px(10.0))
                .child(if row.checked && actionable {
                    "\u{2713}"
                } else {
                    ""
                });

            let mut item = div()
                .id(("compare-row", row_ix))
                .h(px(24.0))
                .w_full()
                .hbox_center()
                .gap(px(8.0))
                .pl(px(8.0))
                .pr(px(SCROLLBAR_GUTTER + 4.0))
                .border_b_1()
                .border_color(hsla(p.border))
                .text_size(px(T_SMALL))
                .text_color(hsla(if actionable { p.text } else { p.text_dim }))
                .child(div().w(px(20.0)).flex_none().child(check_box))
                .child(
                    div()
                        .w(px(94.0))
                        .flex_none()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(st_color))
                        .truncate()
                        .child(st_label),
                )
                .child(
                    div()
                        .w(px(112.0))
                        .flex_none()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(act_color))
                        .truncate()
                        .child(act_label),
                )
                .child(div().flex_1().min_w_0().truncate().child(path_text))
                .child(
                    div()
                        .w(px(76.0))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(local_sz),
                )
                .child(
                    div()
                        .w(px(76.0))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(remote_sz),
                );

            if actionable {
                item = item
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(hover)))
                    .on_click(move |_e: &ClickEvent, _w, cx| {
                        me_toggle.update(cx, |d, cx| {
                            d.state.toggle_row(row_ix);
                            cx.notify();
                        });
                    });
            }
            out.push(item.into_any_element());
        }
        out
    }
}

impl Render for CompareDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.did_focus {
            self.did_focus = true;
            window.focus(&self.close_focus);
        }
        let p = palette::current(cx);
        let me = cx.entity();

        let local_display = safe_text(self.local_root.to_string_lossy().as_bytes());
        let remote_display = safe_text(self.remote_root.as_bytes());

        let header_paths = div()
            .hbox_center()
            .gap(px(8.0))
            .text_size(px(T_SMALL))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(p.side_local))
                    .child(format!("Local: {local_display}")),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(hsla(p.text_dim))
                    .child("\u{2194}"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(p.side_remote))
                    .child(format!("Remote: {remote_display}")),
            );

        let dir_segments = SyncDirection::ALL
            .into_iter()
            .enumerate()
            .map(|(ix, dir)| {
                let selected = self.state.direction == dir;
                segment(
                    ("compare-dir", ix),
                    direction_label(dir),
                    selected,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.state.set_direction(dir);
                        cx.notify();
                    }),
                )
                .tooltip(direction_tooltip(dir))
            })
            .collect();

        let controls_top = div()
            .hbox()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(segmented("compare-direction", &p, dir_segments))
            .child(
                Btn::secondary("compare-refresh", "Refresh", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.start_scan(cx))),
            );

        let is_ready = self.state.phase == ScanPhase::Ready;
        let is_mirror = self.state.direction.is_mirror();
        let planned_deletes = self.state.planned_delete_count();

        let mut options_left = div()
            .hbox()
            .flex_wrap()
            .items_center()
            .gap(px(14.0))
            .child(checkbox(
                "compare-show-unchanged",
                "Show unchanged",
                self.state.show_unchanged,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    let next = !this.state.show_unchanged;
                    this.state.set_show_unchanged(next);
                    cx.notify();
                }),
            ))
            .child(checkbox(
                "compare-include-hidden",
                "Include hidden",
                self.state.include_hidden,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    let next = !this.state.include_hidden;
                    this.state.set_include_hidden(next);
                    this.start_scan(cx);
                }),
            ));

        if is_mirror {
            let permitted = self.state.deletes_permitted();
            let del_label = if !permitted && is_ready {
                "Allow deletes (disabled: incomplete scan)".into()
            } else if self.state.allow_deletes {
                if planned_deletes > 0 {
                    format!(
                        "Allow deletes ({planned_deletes} item{} will be deleted)",
                        if planned_deletes == 1 { "" } else { "s" }
                    )
                } else {
                    "Allow deletes (none to delete)".into()
                }
            } else {
                "Allow deletes".into()
            };
            let del_box = checkbox(
                "compare-allow-deletes",
                del_label,
                self.state.allow_deletes,
                permitted,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    let next = !this.state.allow_deletes;
                    this.state.set_allow_deletes(next);
                    cx.notify();
                }),
            );
            let del_box = if self.state.allow_deletes {
                del_box.text_color(hsla(p.danger))
            } else if !permitted && is_ready {
                del_box.tooltip(crate::ui::tooltip::tooltip(
                    "Mirror deletes are disabled because this scan was truncated or skipped unreadable entries.",
                    p,
                ))
            } else {
                del_box
            };
            options_left = options_left.child(del_box);
        }

        let controls_opts = div()
            .hbox()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(options_left)
            .child(
                div()
                    .hbox_center()
                    .gap(px(6.0))
                    .child(
                        Btn::ghost("compare-select-all", "Select all", &p)
                            .enabled(is_ready)
                            .on(cx.listener(|this, _e, _w, cx| {
                                this.state.select_all();
                                cx.notify();
                            })),
                    )
                    .child(
                        Btn::ghost("compare-select-none", "Select none", &p)
                            .enabled(is_ready)
                            .on(cx.listener(|this, _e, _w, cx| {
                                this.state.select_none();
                                cx.notify();
                            })),
                    ),
            );

        let table_header = div()
            .hbox_center()
            .gap(px(8.0))
            .pl(px(8.0))
            .pr(px(SCROLLBAR_GUTTER + 4.0))
            .h(px(24.0))
            .flex_none()
            .bg(hsla(p.panel))
            .border_b_1()
            .border_color(hsla(p.border))
            .text_size(px(T_CAPTION))
            .text_color(hsla(p.text_dim))
            .child(div().w(px(20.0)).flex_none().child("\u{2713}"))
            .child(div().w(px(94.0)).flex_none().child("Status"))
            .child(div().w(px(112.0)).flex_none().child("Action"))
            .child(div().flex_1().min_w_0().child("Path"))
            .child(
                div()
                    .w(px(76.0))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child("Local"),
            )
            .child(
                div()
                    .w(px(76.0))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child("Remote"),
            );

        let visible_empty = self.state.visible_indices().is_empty();
        let table_body: AnyElement = match &self.state.phase {
            ScanPhase::Scanning => div()
                .size_full()
                .flex_center()
                .text_size(px(T_BODY))
                .text_color(hsla(p.text_dim))
                .child("Scanning local and remote folders...")
                .into_any_element(),
            ScanPhase::Error(err) => div()
                .size_full()
                .p(px(16.0))
                .flex_center()
                .text_size(px(T_BODY))
                .text_color(hsla(p.danger))
                .child(format!("Could not compare folders: {err}"))
                .into_any_element(),
            ScanPhase::Ready if visible_empty => {
                let msg = if self.state.rows.is_empty() {
                    "Both folders are empty."
                } else {
                    "Folders are in sync \u{2014} no differences found."
                };
                div()
                    .size_full()
                    .flex_center()
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text_dim))
                    .child(msg)
                    .into_any_element()
            }
            ScanPhase::Ready => {
                let visible = self.state.visible_indices_arc();
                let count = visible.len();
                let me2 = me.clone();
                virtual_list(
                    "compare-diff-list",
                    count,
                    &self.scroll,
                    &p,
                    move |range, _w, cx| me2.read(cx).render_diff_rows(&visible, range, &me2, p),
                )
                .into_any_element()
            }
        };

        let table = div()
            .vbox()
            .flex_1()
            .min_h(px(80.0))
            .max_h(px(300.0))
            .h(px(260.0))
            .flex_shrink()
            .w_full()
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.bg))
            .overflow_hidden()
            .child(table_header)
            .child(div().flex_1().min_h_0().w_full().child(table_body));

        let mut body = div()
            .vbox()
            .flex_1()
            .gap(px(6.0))
            .min_h_0()
            .flex_shrink()
            .text_color(hsla(p.text));
        if self.prod_lock {
            body = body.child(
                div()
                    .flex_none()
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.danger))
                    .bg(hsla(p.panel))
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.danger))
                    .child("PROD LOCK: This server is marked Production. Applying remote uploads, overwrites, or deletes will ask for extra confirmation."),
            );
        }
        body = body
            .child(header_paths)
            .child(controls_top)
            .child(controls_opts);

        // How old the comparison is, and why Apply scanned again instead of applying it.
        let now = ScanClock::now();
        let age = self.state.scan_age_text(now);
        let notice = match self.state.rescan_notice {
            RescanNotice::None => None,
            RescanNotice::Redoing => Some(format!(
                "This comparison was more than {} minutes old, so it is being redone.",
                scan_max_age_minutes()
            )),
            RescanNotice::Redone => Some(format!(
                "This comparison was more than {} minutes old, so it was redone. Review it and press Apply Sync again.",
                scan_max_age_minutes()
            )),
        };
        if let Some(text) = notice {
            body = body.child(
                div()
                    .flex_none()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.warn))
                    .child(text),
            );
        }
        if let Some(age) = age {
            let (text, color) = if self.state.is_stale(now) {
                (
                    format!("{age}. Apply Sync will compare again first."),
                    hsla(p.warn),
                )
            } else {
                (age, hsla(p.text_dim))
            };
            body = body.child(
                div()
                    .flex_none()
                    .text_size(px(T_SMALL))
                    .text_color(color)
                    .child(text),
            );
        }
        if let Some(res) = &self.state.result
            && (res.truncated || res.incomplete)
        {
            let banner = match (res.truncated, res.incomplete) {
                (true, true) => format!(
                    "Scan truncated and incomplete ({} entries shown, {} skipped) \u{2014} Mirror deletes are disabled.",
                    res.entries.len(),
                    res.skipped_errors
                ),
                (true, false) => format!(
                    "Folder limit reached \u{2014} showing first {} entries. Mirror deletes are disabled.",
                    res.entries.len()
                ),
                (false, true) => format!(
                    "Some folders or entries could not be read ({} skipped) \u{2014} Mirror deletes are disabled.",
                    res.skipped_errors
                ),
                (false, false) => String::new(),
            };
            body = body.child(
                div()
                    .flex_none()
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.warn))
                    .bg(hsla(p.panel))
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.warn))
                    .child(banner),
            );
        }

        body = body.child(table);

        let (summary_main, summary_danger) = self.state.format_summary();
        let summary = self.state.summary();
        let has_deletes = summary.total_deletes() > 0;
        let can_apply = self.state.can_apply();

        let mut summary_row = div()
            .hbox_center()
            .gap(px(6.0))
            .flex_1()
            .min_w_0()
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text_dim));
        if !summary_main.is_empty() {
            summary_row = summary_row.child(div().truncate().child(summary_main.clone()));
        }
        if let Some(del_text) = summary_danger {
            let prefix = if summary_main.is_empty() { "" } else { ", " };
            summary_row = summary_row.child(
                div()
                    .flex_none()
                    .text_color(hsla(p.danger))
                    .child(format!("{prefix}{del_text}")),
            );
        }

        let footer = div()
            .w_full()
            .hbox_center()
            .justify_between()
            .gap(px(10.0))
            .child(summary_row)
            .child(
                div()
                    .hbox()
                    .flex_none()
                    .gap(px(8.0))
                    .child(
                        Btn::secondary("compare-close", "Close", &p)
                            .on(cx.listener(|this, _e, _w, cx| this.close(cx)))
                            .track_focus(&self.close_focus),
                    )
                    .child(button(
                        "compare-apply",
                        "Apply Sync",
                        if has_deletes {
                            ButtonKind::Danger
                        } else {
                            ButtonKind::Primary
                        },
                        can_apply,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.apply(cx)),
                    )),
            )
            .into_any_element();

        dialog_root("compare-dialog", &self.focus, cx.listener(Self::on_key)).child(modal_frame(
            &p,
            window,
            "Compare & Sync".to_string(),
            760.0,
            body.into_any_element(),
            Some(footer),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::ssh::sftp::{ScannedEntry, diff_maps};
    use std::collections::BTreeMap;

    fn file(size: u64, mtime: i64) -> ScannedEntry {
        ScannedEntry::Meta(EntryMeta {
            size_known: true,
            is_dir: false,
            size,
            mtime_secs: Some(mtime),
        })
    }

    fn make_result() -> CompareResult {
        let mut local = BTreeMap::new();
        let mut remote = BTreeMap::new();
        local.insert("only_local.txt".into(), file(100, 100));
        remote.insert("only_remote.txt".into(), file(250, 100));
        local.insert("newer_local.txt".into(), file(400, 200));
        remote.insert("newer_local.txt".into(), file(400, 100));
        local.insert("same.txt".into(), file(50, 100));
        remote.insert("same.txt".into(), file(50, 100));
        let entries = diff_maps(local, remote, &CompareOptions::default());
        CompareResult {
            entries,
            truncated: false,
            incomplete: false,
            skipped_errors: 0,
            local_root: PathBuf::from("local"),
            remote_root: RemotePath::from("/remote"),
            scanned_local: 3,
            scanned_remote: 3,
        }
    }

    #[test]
    fn switching_mode_recomputes_plan_and_clears_allow_deletes() {
        let mut st = CompareState::new();
        let g = st.begin_scan();
        assert!(st.finish_scan(g, Ok(make_result())));
        assert_eq!(st.phase, ScanPhase::Ready);

        // Default UploadChanges: only_local + newer_local checked (500 bytes).
        let s = st.summary();
        assert_eq!(s.uploads, 2);
        assert_eq!(s.upload_bytes, 500);
        assert_eq!(s.downloads, 0);
        assert_eq!(s.total_deletes(), 0);

        // MirrorToRemote starts with allow_deletes = false.
        st.set_direction(SyncDirection::MirrorToRemote);
        assert!(!st.allow_deletes);
        assert_eq!(st.summary().deletes_remote, 0);

        // Turning allow_deletes on adds the remote delete.
        st.set_allow_deletes(true);
        assert!(st.allow_deletes);
        assert_eq!(st.summary().deletes_remote, 1);

        // Switching away from Mirror clears allow_deletes immediately.
        st.set_direction(SyncDirection::DownloadChanges);
        assert!(!st.allow_deletes);
        assert_eq!(st.summary().downloads, 1);
        assert_eq!(st.summary().download_bytes, 250);
        assert_eq!(st.summary().total_deletes(), 0);

        // Attempting to enable allow_deletes outside Mirror is ignored.
        st.set_allow_deletes(true);
        assert!(!st.allow_deletes);

        // Switching between Mirror modes also clears allow_deletes.
        st.set_direction(SyncDirection::MirrorToRemote);
        st.set_allow_deletes(true);
        assert!(st.allow_deletes);
        st.set_direction(SyncDirection::MirrorToLocal);
        assert!(!st.allow_deletes);
        assert_eq!(st.summary().deletes_local, 0);
    }

    #[test]
    fn toggling_rows_updates_summary_and_ignores_skip_rows() {
        let mut st = CompareState::new();
        let g = st.begin_scan();
        st.finish_scan(g, Ok(make_result()));

        // Find `only_local.txt` and `same.txt`.
        let local_idx = st
            .rows
            .iter()
            .position(|r| r.entry.rel_path == "only_local.txt")
            .unwrap();
        let same_idx = st
            .rows
            .iter()
            .position(|r| r.entry.rel_path == "same.txt")
            .unwrap();

        assert_eq!(st.summary().uploads, 2);
        assert_eq!(st.summary().upload_bytes, 500);

        // Uncheck `only_local.txt` (100 bytes).
        st.toggle_row(local_idx);
        assert_eq!(st.summary().uploads, 1);
        assert_eq!(st.summary().upload_bytes, 400);

        // Toggling a `Skip` row (`same.txt`) must remain unchecked.
        st.toggle_row(same_idx);
        assert!(!st.rows[same_idx].checked);
        assert_eq!(st.summary().uploads, 1);

        // Select none disables apply; select all re-enables actionable rows only.
        st.select_none();
        assert!(!st.can_apply());
        assert_eq!(st.summary().total_checked, 0);

        st.select_all();
        assert!(st.can_apply());
        assert_eq!(st.summary().uploads, 2);
        assert!(!st.rows[same_idx].checked);
    }

    fn later(c: ScanClock, secs: u64) -> ScanClock {
        ScanClock {
            mono: c.mono + Duration::from_secs(secs),
            wall: c.wall + Duration::from_secs(secs),
        }
    }

    #[test]
    fn stale_compare_asks_for_rescan() {
        let mut st = CompareState::new();
        let t0 = ScanClock::now();
        // Nothing scanned yet: no age, nothing to rescan.
        assert_eq!(st.scan_age_text(t0), None);
        assert!(!st.is_stale(t0));
        let g = st.begin_scan();
        assert!(st.finish_scan_at(g, Ok(make_result()), t0));
        assert_eq!(st.scan_age_text(t0).unwrap(), "Scanned just now");
        assert_eq!(
            st.scan_age_text(later(t0, 3 * 60 + 20)).unwrap(),
            "Scanned 3 min ago"
        );
        // The limit is five minutes: at it the result still stands, past it a rescan is asked for.
        assert!(!st.is_stale(later(t0, 5 * 60)));
        assert!(st.is_stale(later(t0, 5 * 60 + 1)));
        // A new scan starts over: no age while it runs, and a fresh one after.
        let g = st.begin_scan();
        assert_eq!(st.scan_age_text(later(t0, 900)), None);
        assert!(!st.is_stale(later(t0, 900)));
        let t1 = later(t0, 900);
        assert!(st.finish_scan_at(g, Ok(make_result()), t1));
        assert!(!st.is_stale(later(t1, 60)));
    }

    /// The steady clock stops while some systems sleep; the wall clock does not. Either one saying
    /// "old" is enough.
    #[test]
    fn a_result_is_stale_when_either_clock_says_so() {
        let t0 = ScanClock::now();
        let slept = ScanClock {
            mono: t0.mono + Duration::from_secs(30),
            wall: t0.wall + Duration::from_secs(3600),
        };
        assert!(t0.too_old_at(slept));
        let wall_set_back = ScanClock {
            mono: t0.mono + Duration::from_secs(400),
            wall: t0.wall - Duration::from_secs(3600),
        };
        assert!(t0.too_old_at(wall_set_back));
        let fresh = ScanClock {
            mono: t0.mono + Duration::from_secs(30),
            wall: t0.wall + Duration::from_secs(31),
        };
        assert!(!t0.too_old_at(fresh));
    }

    fn checked_of(st: &CompareState, rel: &str) -> bool {
        st.rows
            .iter()
            .find(|r| r.entry.rel_path == rel)
            .unwrap()
            .checked
    }

    /// Apply on an old result scans again; what the user had left out must stay left out, or the
    /// second Apply copies files they excluded.
    #[test]
    fn a_forced_rescan_keeps_unchecked_rows_unchecked() {
        let mut st = CompareState::new();
        let t0 = ScanClock::now();
        let g = st.begin_scan();
        assert!(st.finish_scan_at(g, Ok(make_result()), t0));
        let idx = st
            .rows
            .iter()
            .position(|r| r.entry.rel_path == "only_local.txt")
            .unwrap();
        st.toggle_row(idx);
        assert!(!checked_of(&st, "only_local.txt"));
        assert!(checked_of(&st, "newer_local.txt"));

        let g = st.begin_rescan();
        assert!(st.finish_scan_at(g, Ok(make_result()), later(t0, 400)));
        assert!(!checked_of(&st, "only_local.txt"));
        assert!(checked_of(&st, "newer_local.txt"));

        // Not a blanket: a plain Refresh checks everything again, as before.
        let g = st.begin_scan();
        assert!(st.finish_scan_at(g, Ok(make_result()), later(t0, 500)));
        assert!(checked_of(&st, "only_local.txt"));

        // A file the user left out stays out when it changed since: a change must not re-include it.
        st.toggle_row(
            st.rows
                .iter()
                .position(|r| r.entry.rel_path == "only_local.txt")
                .unwrap(),
        );
        let g = st.begin_rescan();
        let mut changed = make_result();
        for e in &mut changed.entries {
            if e.rel_path == "only_local.txt" {
                e.local = e.local.map(|m| EntryMeta {
                    size: m.size + 1,
                    ..m
                });
            }
        }
        assert!(st.finish_scan_at(g, Ok(changed), later(t0, 600)));
        assert!(!checked_of(&st, "only_local.txt"));

        // The same when it is the other side that changed.
        st.toggle_row(
            st.rows
                .iter()
                .position(|r| r.entry.rel_path == "newer_local.txt")
                .unwrap(),
        );
        assert!(!checked_of(&st, "newer_local.txt"));
        let g = st.begin_rescan();
        let mut changed = make_result();
        for e in &mut changed.entries {
            if e.rel_path == "newer_local.txt" {
                e.remote = e.remote.map(|m| EntryMeta {
                    mtime_secs: Some(999),
                    ..m
                });
            }
        }
        assert!(st.finish_scan_at(g, Ok(changed), later(t0, 700)));
        assert!(!checked_of(&st, "newer_local.txt"));
    }

    #[test]
    fn a_forced_rescan_keeps_unchecked_delete_rows_unchecked_when_deletes_rearmed() {
        let make_mirror_result = || {
            let mut local = BTreeMap::new();
            let mut remote = BTreeMap::new();
            local.insert("only_local.txt".into(), file(100, 100));
            remote.insert("keep_remote.txt".into(), file(200, 100));
            remote.insert("drop_remote.txt".into(), file(300, 100));
            let entries = diff_maps(local, remote, &CompareOptions::default());
            CompareResult {
                entries,
                truncated: false,
                incomplete: false,
                skipped_errors: 0,
                local_root: PathBuf::from("local"),
                remote_root: RemotePath::from("/remote"),
                scanned_local: 1,
                scanned_remote: 2,
            }
        };

        let mut st = CompareState::new();
        let t0 = ScanClock::now();
        let g = st.begin_scan();
        assert!(st.finish_scan_at(g, Ok(make_mirror_result()), t0));
        st.set_direction(SyncDirection::MirrorToRemote);
        st.set_allow_deletes(true);
        assert!(checked_of(&st, "keep_remote.txt"));
        assert!(checked_of(&st, "drop_remote.txt"));
        assert!(checked_of(&st, "only_local.txt"));

        let keep_idx = st
            .rows
            .iter()
            .position(|r| r.entry.rel_path == "keep_remote.txt")
            .unwrap();
        st.toggle_row(keep_idx);
        assert!(!checked_of(&st, "keep_remote.txt"));

        // Forced rescan resets allow_deletes to false while scanning and finishing.
        let g = st.begin_rescan();
        assert!(st.finish_scan_at(g, Ok(make_mirror_result()), later(t0, 400)));
        assert!(!st.allow_deletes);
        assert!(checked_of(&st, "only_local.txt"));

        // Re-arming deletes preserves the previously unchecked delete row while checking others.
        st.set_allow_deletes(true);
        assert!(
            !checked_of(&st, "keep_remote.txt"),
            "unchecked delete row must stay unchecked after re-arming deletes"
        );
        assert!(
            checked_of(&st, "drop_remote.txt"),
            "other delete rows should be checked"
        );

        // Consumed once applied: toggling allow_deletes off and back on checks everything fresh.
        st.set_allow_deletes(false);
        st.set_allow_deletes(true);
        assert!(checked_of(&st, "keep_remote.txt"));

        // Switching direction clears any deferred unchecked delete entries.
        let keep_idx = st
            .rows
            .iter()
            .position(|r| r.entry.rel_path == "keep_remote.txt")
            .unwrap();
        st.toggle_row(keep_idx);
        let g = st.begin_rescan();
        assert!(st.finish_scan_at(g, Ok(make_mirror_result()), later(t0, 800)));
        st.set_direction(SyncDirection::DownloadChanges);
        st.set_direction(SyncDirection::MirrorToRemote);
        st.set_allow_deletes(true);
        assert!(checked_of(&st, "keep_remote.txt"));
    }

    /// "Is being redone" is only true while the scan runs; after it, the dialog says it was redone
    /// and shows the new age.
    #[test]
    fn the_rescan_notice_follows_the_scan() {
        let mut st = CompareState::new();
        let t0 = ScanClock::now();
        let g = st.begin_scan();
        st.finish_scan_at(g, Ok(make_result()), t0);
        assert_eq!(st.rescan_notice, RescanNotice::None);
        let g = st.begin_rescan();
        assert_eq!(st.rescan_notice, RescanNotice::Redoing);
        st.finish_scan_at(g, Ok(make_result()), later(t0, 400));
        assert_eq!(st.rescan_notice, RescanNotice::Redone);
        assert_eq!(
            st.scan_age_text(later(t0, 400)).unwrap(),
            "Scanned just now"
        );
        // Any other scan (Refresh) clears it; an error does too.
        let g = st.begin_scan();
        assert_eq!(st.rescan_notice, RescanNotice::None);
        st.finish_scan_at(g, Ok(make_result()), later(t0, 500));
        let g = st.begin_rescan();
        st.finish_scan_at(g, Err("boom".into()), later(t0, 600));
        assert_eq!(st.rescan_notice, RescanNotice::None);
    }

    #[test]
    fn items_changed_since_the_scan_are_counted_in_one_sentence() {
        assert_eq!(
            changed_since_scan_text(1),
            "1 item changed since the scan and was left alone. Compare again to review it."
        );
        assert_eq!(
            changed_since_scan_text(3),
            "3 items changed since the scan and were left alone. Compare again to review them."
        );
    }
    #[test]
    fn stale_scan_generation_is_dropped_cleanly() {
        let mut st = CompareState::new();
        let g1 = st.begin_scan();
        let g2 = st.begin_scan();
        assert_ne!(g1, g2);

        // Stale g1 arrives after g2 started -> dropped.
        assert!(!st.finish_scan(g1, Ok(make_result())));
        assert_eq!(st.phase, ScanPhase::Scanning);
        assert!(st.rows.is_empty());

        // Current g2 arrives -> accepted.
        assert!(st.finish_scan(g2, Ok(make_result())));
        assert_eq!(st.phase, ScanPhase::Ready);
        assert!(!st.rows.is_empty());

        // Stale error from g1 after g2 completed -> dropped.
        assert!(!st.finish_scan(g1, Err("late error".into())));
        assert_eq!(st.phase, ScanPhase::Ready);
    }

    #[test]
    fn show_unchanged_filters_same_rows_and_summary_formats_deletes() {
        let mut st = CompareState::new();
        let g = st.begin_scan();
        st.finish_scan(g, Ok(make_result()));

        // Default: `same.txt` hidden.
        assert!(!st.show_unchanged);
        assert_eq!(st.visible_indices().len(), 3);
        st.set_show_unchanged(true);
        assert_eq!(st.visible_indices().len(), 4);

        st.set_direction(SyncDirection::MirrorToRemote);
        st.set_allow_deletes(true);
        let (main, danger) = st.format_summary();
        assert!(main.contains("2 uploads"), "{main}");
        assert_eq!(danger.as_deref(), Some("1 remote delete"));
    }

    #[test]
    fn toggling_checkboxes_preserves_cached_visible_indices_while_filter_and_scan_refresh() {
        let mut st = CompareState::new();
        assert!(st.visible_indices().is_empty());

        let g = st.begin_scan();
        assert!(st.finish_scan(g, Ok(make_result())));
        assert_eq!(st.visible_indices().len(), 3);

        let before_toggles = st.visible_indices_arc();
        let first_actionable = st.rows.iter().position(CompareRow::actionable).unwrap();
        st.toggle_row(first_actionable);
        assert!(
            Arc::ptr_eq(&before_toggles, &st.visible_indices_arc()),
            "toggling a row checkbox must not rebuild cached visible_indices"
        );
        st.select_none();
        assert!(
            Arc::ptr_eq(&before_toggles, &st.visible_indices_arc()),
            "select_none must not rebuild cached visible_indices"
        );
        st.select_all();
        assert!(
            Arc::ptr_eq(&before_toggles, &st.visible_indices_arc()),
            "select_all must not rebuild cached visible_indices"
        );

        // No-op filter change keeps cache intact; actual filter change refreshes it.
        st.set_show_unchanged(false);
        assert!(Arc::ptr_eq(&before_toggles, &st.visible_indices_arc()));

        st.set_show_unchanged(true);
        let after_filter = st.visible_indices_arc();
        assert!(
            !Arc::ptr_eq(&before_toggles, &after_filter),
            "changing show_unchanged must refresh cached visible_indices"
        );
        assert_eq!(after_filter.len(), 4);

        // Starting and finishing a scan refreshes cached visible_indices.
        let g2 = st.begin_scan();
        assert!(st.visible_indices().is_empty());
        assert!(!Arc::ptr_eq(&after_filter, &st.visible_indices_arc()));
        assert!(st.finish_scan(g2, Ok(make_result())));
        assert_eq!(st.visible_indices().len(), 4);
    }

    #[test]
    fn checked_actions_preserves_parent_first_transfers_and_child_first_deletes() {
        let mut local = BTreeMap::new();
        local.insert(
            "up".into(),
            ScannedEntry::Meta(EntryMeta {
                size_known: true,
                is_dir: true,
                size: 0,
                mtime_secs: Some(100),
            }),
        );
        local.insert("up/file.txt".into(), file(50, 100));

        let mut remote = BTreeMap::new();
        remote.insert(
            "old".into(),
            ScannedEntry::Meta(EntryMeta {
                size_known: true,
                is_dir: true,
                size: 0,
                mtime_secs: Some(100),
            }),
        );
        remote.insert("old/leaf.txt".into(), file(25, 100));

        let entries = diff_maps(local, remote, &CompareOptions::default());
        let mut st = CompareState::new();
        let g = st.begin_scan();
        st.finish_scan(
            g,
            Ok(CompareResult {
                entries,
                truncated: false,
                incomplete: false,
                skipped_errors: 0,
                local_root: PathBuf::from("local"),
                remote_root: RemotePath::from("/remote"),
                scanned_local: 2,
                scanned_remote: 2,
            }),
        );
        st.set_direction(SyncDirection::MirrorToRemote);
        st.set_allow_deletes(true);

        let actions = st.checked_actions();
        let pairs: Vec<(&str, SyncOp)> = actions
            .iter()
            .map(|a| (a.rel_path.as_str(), a.op))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("up", SyncOp::Upload),
                ("up/file.txt", SyncOp::Upload),
                ("old/leaf.txt", SyncOp::DeleteRemote),
                ("old", SyncOp::DeleteRemote),
            ]
        );
    }

    #[test]
    fn truncated_or_incomplete_scan_blocks_mirror_deletes_in_ui_state() {
        for (truncated, incomplete) in [(true, false), (false, true), (true, true)] {
            let mut st = CompareState::new();
            let g = st.begin_scan();
            let mut res = make_result();
            res.truncated = truncated;
            res.incomplete = incomplete;
            res.skipped_errors = usize::from(incomplete);
            assert!(st.finish_scan(g, Ok(res)));

            st.set_direction(SyncDirection::MirrorToRemote);
            assert!(!st.deletes_permitted());
            st.set_allow_deletes(true);
            assert!(!st.allow_deletes);
            assert_eq!(st.summary().total_deletes(), 0);
            assert!(
                !st.checked_actions()
                    .iter()
                    .any(|a| matches!(a.op, SyncOp::DeleteRemote | SyncOp::DeleteLocal))
            );
        }
    }

    #[test]
    fn begin_scan_clears_allow_deletes_result_and_rows() {
        let mut st = CompareState::new();
        let g1 = st.begin_scan();
        assert!(st.finish_scan(g1, Ok(make_result())));
        st.set_direction(SyncDirection::MirrorToRemote);
        st.set_allow_deletes(true);
        assert!(st.allow_deletes);
        assert_eq!(st.summary().deletes_remote, 1);

        // Refresh / Include hidden triggers begin_scan(): must clear allow_deletes, result, rows.
        let g2 = st.begin_scan();
        assert!(!st.allow_deletes);
        assert!(st.result.is_none());
        assert!(st.rows.is_empty());
        assert_eq!(st.summary().total_checked, 0);

        // Completing the refreshed scan must NOT arm deletes automatically.
        assert!(st.finish_scan(g2, Ok(make_result())));
        assert!(!st.allow_deletes);
        assert_eq!(st.summary().deletes_remote, 0);
    }

    #[test]
    fn summary_counts_remote_overwrites_distinct_from_new_uploads_and_downloads() {
        let mut st = CompareState::new();
        let g = st.begin_scan();
        assert!(st.finish_scan(g, Ok(make_result())));

        // MirrorToRemote: `only_local.txt` is a new upload (remote=None), while `newer_local.txt`
        // overwrites an existing remote file (remote=Some).
        st.set_direction(SyncDirection::MirrorToRemote);
        let s = st.summary();
        assert_eq!(s.uploads, 2);
        assert_eq!(s.remote_overwrites, 1);
        assert_eq!(s.downloads, 0);

        // MirrorToLocal: downloads only, never counts as remote overwrites.
        st.set_direction(SyncDirection::MirrorToLocal);
        let s = st.summary();
        assert_eq!(s.uploads, 0);
        assert_eq!(s.remote_overwrites, 0);
        assert!(s.downloads > 0);
    }

    #[test]
    fn consecutive_rescans_before_rearming_deletes_preserve_unchecked_delete_rows() {
        let mk_result = || {
            let local = BTreeMap::new();
            let mut remote = BTreeMap::new();
            remote.insert("keep.txt".into(), file(10, 100));
            remote.insert("drop.txt".into(), file(10, 100));
            let entries = diff_maps(local, remote, &CompareOptions::default());
            CompareResult {
                entries,
                truncated: false,
                incomplete: false,
                skipped_errors: 0,
                local_root: PathBuf::from("local"),
                remote_root: RemotePath::from("/remote"),
                scanned_local: 0,
                scanned_remote: 2,
            }
        };
        let mut st = CompareState::new();
        st.set_direction(SyncDirection::MirrorToRemote);
        let g1 = st.begin_scan();
        assert!(st.finish_scan(g1, Ok(mk_result())));
        st.set_allow_deletes(true);
        let keep_idx = st
            .rows
            .iter()
            .position(|r| r.entry.rel_path == "keep.txt")
            .expect("keep.txt delete row");
        st.toggle_row(keep_idx);
        assert!(!st.rows[keep_idx].checked);

        // Two consecutive rescans while allow_deletes stays false after reset.
        let g2 = st.begin_rescan();
        assert!(st.finish_scan(g2, Ok(mk_result())));
        assert!(!st.allow_deletes);
        let g3 = st.begin_rescan();
        assert!(st.finish_scan(g3, Ok(mk_result())));
        assert!(!st.allow_deletes);

        // Re-arming deletes after the second rescan must still keep keep.txt unchecked.
        st.set_allow_deletes(true);
        let keep_row = st
            .rows
            .iter()
            .find(|r| r.entry.rel_path == "keep.txt")
            .expect("keep.txt row");
        let drop_row = st
            .rows
            .iter()
            .find(|r| r.entry.rel_path == "drop.txt")
            .expect("drop.txt row");
        assert!(
            !keep_row.checked,
            "deferred unchecked delete must survive two rescans"
        );
        assert!(drop_row.checked);
    }
}
