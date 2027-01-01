//! The Files pane: one remote folder listing, the operations on it and the transfer strip.
//!
//! The pane lives inside an [`SshView`](crate::ssh_view::SshView) in "files" mode: that view makes
//! the connection (trust, unlock and password prompts, reconnect) and hands this view each SFTP
//! session it gets. This view keeps what must outlive a reconnect: the listing, the selection and
//! the transfer queue with the ledgers of its partial files, so a transfer that was running when
//! the connection dropped can be retried and resumes where it was.
//!
//! Everything a server says (names, paths, error text) is untrusted and is drawn through
//! [`model::safe_name`]; operations use the real bytes.

/// The button that clears every finished transfer from the list (strip and History view).
pub(crate) const CLEAR_FINISHED_LABEL: &str = "Clear finished";

/// The button on one finished transfer: it removes that row only. Not "Clear", which is the
/// list-wide button's word.
pub(crate) const REMOVE_ROW_LABEL: &str = "Remove";

pub mod board;
pub mod chmod;
pub mod compare;
pub mod dest;
pub mod dialogs;
pub mod drag;
pub mod edit;
mod flight_batch;
pub(crate) mod flight_undo;
#[cfg(all(test, unix))]
mod flight_view_tests;
pub mod inline_edit;
pub mod local;
pub mod menu;
pub mod model;
pub mod ops;
pub mod pins;
pub mod preview;
pub mod preview_model;
pub mod registry;
pub mod rows;
pub mod search;
pub mod server_copy;
#[cfg(all(test, unix))]
pub(crate) mod server_tests;
pub mod symlink;

use crate::app::{AppRequest, ConfirmSpec, DialogKind, PromptSpec};
use crate::flight_recorder::{ConnectionStamp, FileOp, FileRecord, UndoHook, UndoRecord};
use crate::transfer_strip::StripRoute;
use crate::transfers_view::{SmallBtnStyle, ledger_error_banner, small_btn, transfer_progress_bar};
use crate::ui::flex::LayoutExt;
use crate::ui::list::{scroll_to, virtual_list};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::panes::PaneId;
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use board::{
    BatchAnswers, Board, CloseDecision, ConflictQueue, Direction, Pending, Row, RowState,
    close_decision, plain_error,
};
use dialogs::{ConflictChoice, ConflictDialog};
use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use futures::future::BoxFuture;
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, ClipboardItem, Context, Entity, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, PathPromptOptions, Render, ScrollHandle,
    StatefulInteractiveElement, Styled, Subscription, Task, UniformListScrollHandle, Window, div,
    px,
};
use model::{
    FileEntry, Layout, Listing, LoadState, Mods, OpFolder, Selection, SortKey, TypeFind,
    breadcrumbs, check_new_name, copyable_path, format_eta, format_rate, format_size, kind_label,
    path_text, safe_text,
};
use nekoterm_core::ssh::runtime;
use nekoterm_core::ssh::sftp::{
    CancellationToken, ClientProvider, ConflictDecision, ConflictPolicy, ConflictRequest,
    EndpointId, EntryMeta, FileOutcome, FileType, KeptTracker, LocalNameRules, Location, NowKind,
    PlannedAction, QueueEvent, RemotePath, ResumeCheckpoint, SftpClient, SftpError, SkipReason,
    StatusCode, SyncOp, TransferId, TransferOptions, TransferQueue, TransferResult, TransferSpec,
    TransferState, build_mkdir_targets, build_transfer_specs, changed_since_scan, local_mkdir_rel,
    local_remove_batch, remote_delete_scans, sanitize_component,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The UI repaints for progress at most this often (the engine reports about as often per transfer).
const REPAINT_EVERY: Duration = Duration::from_millis(100);
/// How long clearing a failed row waits for its partial files to be removed.
const SWEEP_BOUND: Duration = Duration::from_secs(12);
/// How long closing the app waits for the clean-up of partial files after cancelling transfers.
pub const SHUTDOWN_BOUND: Duration = Duration::from_secs(5);

/// The folder that holds `edit-tmp` and `edit-kept` (`None` under `--temporary`).
pub(crate) fn edit_data_dir(cx: &gpui::App) -> Option<PathBuf> {
    let temporary = crate::app::is_temporary(cx);
    let store_dir = crate::app::services(cx).and_then(|s| {
        s.store()
            .path()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
    });
    let default_dir = (!temporary)
        .then(|| nekoterm_store::default_data_dir().ok())
        .flatten();
    edit::resolve_edit_root(store_dir, default_dir, temporary)
}
/// Minimum interval between progress checkpoints written to `transfer_ledger`.
const LEDGER_PROGRESS_INTERVAL: Duration = Duration::from_secs(2);

/// Snapshot of one live SFTP transfer row for the unified Transfers view.
#[derive(Clone, Debug)]
pub struct LiveSftpSnapshot {
    pub transfer_id: TransferId,
    pub ledger_id: String,
    pub host_key: String,
    pub host_label: String,
    pub name: String,
    pub direction: nekoterm_store::TransferDirection,
    pub state: RowState,
    pub online: bool,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub rate: f64,
    pub eta: Option<Duration>,
    pub error: Option<String>,
    /// A single file that finished without being copied (see [`board::SkipKind`]).
    pub skipped: Option<board::SkipKind>,
    /// "Resumed from ..." when the transfer continued a partial file.
    pub resume_text: Option<String>,
    /// The list it shows under (recorded when it started).
    pub route: StripRoute,
    pub local_path: String,
    pub remote_path: String,
    pub is_dir: bool,
    pub created_at: i64,
}

#[derive(Clone, Debug)]
struct SftpLedgerMeta {
    ledger_id: String,
    local_path: String,
    remote_path: String,
    is_dir: bool,
    write_seq: u64,
    created_at: i64,
    last_saved: Option<Instant>,
}

/// Compute `(done_bytes, partial_name, checkpoint_acked, local_dev, local_ino)` for a ledger
/// upsert. Never inflates `checkpoint_acked` above `cp.acked` (pipelined out-of-order writes can
/// advance `row_bytes_done` past contiguous acks) and never persists single-file checkpoint data
/// for directory/tree transfers.
pub(crate) fn checkpoint_fields_for_ledger(
    is_dir: bool,
    row_bytes_done: u64,
    cp: Option<&ResumeCheckpoint>,
) -> (u64, String, u64, Option<u64>, Option<u64>) {
    if is_dir {
        return (row_bytes_done, String::new(), 0, None, None);
    }
    match cp {
        Some(c) => (
            row_bytes_done,
            String::from_utf8_lossy(&c.partial_name).into_owned(),
            c.acked,
            c.local_id.map(|(d, _)| d),
            c.local_id.map(|(_, i)| i),
        ),
        None => (row_bytes_done, String::new(), 0, None, None),
    }
}

pub(crate) fn resume_checkpoint_from_entry(
    entry: &nekoterm_store::TransferLedgerEntry,
    is_dir: bool,
) -> Option<ResumeCheckpoint> {
    (!is_dir && !entry.partial_name.is_empty() && entry.checkpoint_acked > 0).then(|| {
        ResumeCheckpoint {
            partial_name: entry.partial_name.as_bytes().to_vec(),
            acked: entry.checkpoint_acked,
            local_id: entry.local_dev.zip(entry.local_ino),
        }
    })
}

fn has_unfinished_ledger_id_in(
    board: &Board,
    ledger_meta: &HashMap<TransferId, SftpLedgerMeta>,
    ledger_id: &str,
) -> bool {
    !ledger_id.is_empty()
        && ledger_meta.iter().any(|(tid, meta)| {
            meta.ledger_id == ledger_id && board.row(*tid).is_some_and(|r| !r.state.is_finished())
        })
}

fn build_cancelled_ledger_entries(
    private: bool,
    host_key: &str,
    host_label: &str,
    board: &Board,
    ledger_meta: &mut HashMap<TransferId, SftpLedgerMeta>,
) -> Vec<nekoterm_store::TransferLedgerEntry> {
    if private {
        return Vec::new();
    }
    let now = nekoterm_store::util::now_ms();
    let mut out = Vec::new();
    for row in &board.rows {
        if row.state.is_finished() {
            continue;
        }
        let Some(mut meta) = ledger_meta.remove(&row.id) else {
            continue;
        };
        meta.write_seq = meta.write_seq.saturating_add(1);
        out.push(nekoterm_store::TransferLedgerEntry {
            id: meta.ledger_id,
            protocol: nekoterm_store::TransferProtocol::Sftp,
            direction: match row.direction {
                Direction::Download => nekoterm_store::TransferDirection::Download,
                Direction::Upload => nekoterm_store::TransferDirection::Upload,
            },
            host_key: host_key.to_string(),
            host_label: host_label.to_string(),
            name: row.name.clone(),
            local_path: meta.local_path,
            remote_path: meta.remote_path,
            total_bytes: row.bytes_total,
            done_bytes: row.bytes_done,
            checkpoint_acked: 0,
            is_dir: meta.is_dir,
            status: nekoterm_store::TransferStatus::Cancelled,
            error_text: String::new(),
            partial_name: String::new(),
            local_dev: None,
            local_ino: None,
            write_seq: meta.write_seq,
            created_at: meta.created_at,
            updated_at: now,
        });
    }
    out
}

/// What the one toolbar of the docked Files view can do on a browser right now (a button for
/// something it cannot do is drawn disabled).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BarState {
    pub up: bool,
    pub refresh: bool,
    pub home: bool,
    pub upload: bool,
    pub download: bool,
    pub new_folder: bool,
    pub rename: bool,
    pub delete: bool,
    pub copy_path: bool,
    /// Hidden files are shown (the menu entry has a check).
    pub hidden_on: bool,
    /// The list of drives can be shown (Windows, local side).
    pub drives: bool,
    /// The current remote folder can be pinned/unpinned.
    pub pin: bool,
    /// The current remote folder is already pinned.
    pub pinned: bool,
    /// The remote view is a Private session (pinning disabled).
    pub pin_private: bool,
    /// Quick-Preview can be opened for the current selection (or closed when open).
    pub preview: bool,
    /// Quick-Preview pane is currently open.
    pub preview_open: bool,
    /// Clicking TogglePreview will close Quick-Preview (rather than switching to another file).
    pub preview_will_close: bool,
}

/// A command of the toolbar (or its "..." menu), for the browser it acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarAction {
    Up,
    Refresh,
    Home,
    TogglePinCurrent,
    /// Space: toggle inline Quick-Preview for the selected remote file.
    TogglePreview,
    Upload,
    UploadFolder,
    Download,
    NewFolder,
    NewSymlink,
    Rename,
    Delete,
    CopyPath,
    ToggleHidden,
    Drives,
    /// Ctrl+L: the path line becomes the path field.
    EditPath,
    /// Ctrl+F: the filter box opens.
    Filter,
    /// Compare & sync the local folder with the remote folder.
    CompareSync,
}

/// Must a Files conflict question wait? Yes while a dialog is open in the window that hosts the
/// view, while the host is unknown, or when its window is gone; another window's dialog does not
/// hold it back.
fn must_wait_for_modals(host: Option<gpui::WindowId>, cx: &App) -> bool {
    crate::ui::focus::WindowGates::question_must_wait(host, cx)
}

/// Payload emitted when the user asks to copy remote items directly to another connected server.
#[derive(Clone)]
pub struct CopyToServerRequest {
    pub items: Vec<(Vec<u8>, FileType)>,
    pub from_dir: RemotePath,
    pub src_client: SftpClient,
    pub src_label: String,
    pub src_owner: u64,
    pub preferred_target: Option<(u64, RemotePath)>,
}

pub enum FilesEvent {
    /// A request for the root (a dialog, a toast).
    App(AppRequest),
    /// The folder (and so the pane's title) changed.
    TitleChanged,
    /// A transfer failed: a pane nobody is looking at asks for attention.
    Attention,
    /// Esc with nothing left to cancel or clear: the keyboard goes back to the terminal.
    Leave,
    /// A right click on a row: the window draws the menu.
    Menu(menu::MenuRequest),
    /// Unfinished transfer count (`unfinished_transfers()`) changed.
    TransfersChanged,
    /// A local folder was modified by downloads or Compare & Sync operations.
    LocalChanged(PathBuf),
    /// Copy selected remote items directly to another connected server's SFTP browser.
    CopyToServer(CopyToServerRequest),
    /// A finished file operation, for the pane's flight recorder.
    Flight(Box<FileRecord>),
}

/// The state of the connection under the pane, as the SSH view reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    Connecting,
    Up,
    /// The connection ended and nothing is coming back by itself.
    Down(String),
    /// The connection ended and an automatic reconnect is scheduled or under way: edit sessions
    /// wait for it (uploads resume on the new connection). When the reconnect gives up the link
    /// becomes `Down` and the sessions are stopped, keeping every file the server does not have.
    WaitingReconnect(String),
}

impl Link {
    /// The link after the connection was lost; `reconnect_pending`: an automatic reconnect is
    /// scheduled or running for this pane.
    pub fn lost(why: String, reconnect_pending: bool) -> Link {
        if reconnect_pending {
            Link::WaitingReconnect(why)
        } else {
            Link::Down(why)
        }
    }

    /// The link when the pane no longer has an automatic reconnect pending (it gave up, was
    /// cancelled, or was declined): a link that was waiting for it is down for good. `None`: no
    /// change.
    pub fn without_reconnect(&self) -> Option<Link> {
        match self {
            Link::WaitingReconnect(why) => Some(Link::Down(why.clone())),
            _ => None,
        }
    }

    /// No connection under the pane, whether or not one is coming back.
    pub fn is_lost(&self) -> bool {
        matches!(self, Link::Down(_) | Link::WaitingReconnect(_))
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The session the queue hands to a (re)starting transfer: the current one. While the pane has
/// none (the connection is down and a reconnect may wait for a password) a transfer that asks
/// *waits* here instead of failing: a failure would use up one of its automatic retries every few
/// seconds and the transfer would be failed for good before the user could type the password. A
/// pane that is closing does not wait (its clean-up must not hang on a connection that is not coming).
struct Slot {
    cur: Mutex<Option<SftpClient>>,
    version: tokio::sync::watch::Sender<u64>,
    closing: AtomicBool,
}

impl Slot {
    fn new() -> Slot {
        Slot {
            cur: Mutex::new(None),
            version: tokio::sync::watch::channel(0).0,
            closing: AtomicBool::new(false),
        }
    }
    fn get(&self) -> Option<SftpClient> {
        let g = self
            .cur
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.clone().filter(|c| !c.is_closed())
    }
    fn set(&self, c: Option<SftpClient>) {
        *self
            .cur
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = c;
        self.version.send_modify(|v| *v += 1);
    }
    fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.version.send_modify(|v| *v += 1);
    }
}

struct SlotProvider(Arc<Slot>);

impl ClientProvider for SlotProvider {
    fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>> {
        Box::pin(async move {
            loop {
                // Look at the version first: a session set after this line wakes the wait.
                let mut seen = self.0.version.subscribe();
                if let Some(c) = self.0.get() {
                    return Ok(c);
                }
                if self.0.closing.load(Ordering::SeqCst) || seen.changed().await.is_err() {
                    return Err(SftpError::ConnectionLost(
                        "the pane is not connected".into(),
                    ));
                }
            }
        })
    }
}

enum Msg {
    /// The listing of generation `gn` resolved its path (`..` and links followed).
    Resolved(u64, RemotePath),
    Batch(u64, Vec<FileEntry>),
    Done(u64, usize),
    /// The bound of [`model::MAX_LISTED`] was reached.
    Cut(u64),
    ListFailed(u64, SftpError),
    Home(u64, Result<RemotePath, SftpError>),
    OpDone {
        folder: OpFolder,
        what: &'static str,
        result: Result<(), SftpError>,
        select: Option<Vec<u8>>,
        affected_path: Option<RemotePath>,
        /// What the flight recorder is told with the result.
        record: Option<Box<FileRecord>>,
    },
    DeleteDone {
        id: u64,
        result: Result<(), SftpError>,
    },
    /// The queue was asked whether a cancelled transfer still has partial files being removed;
    /// it answers at once when no clean-up was started.
    Cleaned(TransferId),
    /// A failed row's partial files were removed (or could not be): what is left, if anything.
    Swept {
        id: TransferId,
        result: Result<Vec<String>, String>,
    },
    LinkTarget {
        folder: OpFolder,
        name: Vec<u8>,
        path: RemotePath,
        result: Result<bool, SftpError>,
    },
    PropertiesLinkTarget {
        seq: u64,
        folder: OpFolder,
        entry: FileEntry,
        path_text: String,
        target: Result<Vec<u8>, ()>,
    },
    EditStarted {
        id: u64,
        epoch: u64,
        remote_path: RemotePath,
        display_name: String,
        local_path: PathBuf,
        /// The start was confirmed for Production (EditSession::prod_confirmed).
        prod_confirmed: bool,
        /// The lock-on period (`FilesView::prod_period`) the confirmation was given in.
        prod_period: u64,
        result: Result<edit::DownloadedEdit, edit::EditStartError>,
    },
    EditUploaded {
        id: u64,
        epoch: u64,
        stamp: edit::LocalStamp,
        hash: [u8; 32],
        snapshot_path: PathBuf,
        result: Result<edit::EditUploadOutcome, SftpError>,
    },
    SyncOpsDone {
        id: u64,
        local_root: PathBuf,
        remote_root: RemotePath,
        pending_specs: Vec<TransferSpec>,
        removed: usize,
        mkdirs: usize,
        failed: usize,
        /// Deletes left undone because the item changed after the scan.
        skipped_changed: usize,
        first_error: Option<String>,
        cancelled: bool,
        touched_local: bool,
    },
    PreviewLoaded {
        seq: u64,
        attach_epoch: u64,
        nav_epoch: u64,
        content: preview::PreviewContent,
        stamp: Option<preview_model::FileStamp>,
    },
}

struct SyncOpsRun {
    id: u64,
    owner: Option<PaneId>,
    cancel: CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for SyncOpsRun {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

struct DeleteRun {
    id: u64,
    /// The terminal this browser showed when the delete started.
    owner: Option<PaneId>,
    folder: OpFolder,
    paths: Vec<RemotePath>,
    counts: Arc<ops::DeleteCounts>,
    label: String,
    _task: AbortOnDrop,
}

type FolderCb = Box<dyn FnOnce(&mut FilesView, Vec<PathBuf>, &mut Context<FilesView>)>;

/// The pane's title: the host, and the folder once there is one. The host is text from the
/// bookmark or an address typed in Quick connect, so it is cleaned like any other chrome text.
pub fn files_title(host: &str, cwd: &[u8]) -> String {
    let host = crate::ui::display::display_text(host, 80);
    let path = path_text(cwd);
    if path.is_empty() {
        format!("Files \u{2014} {host}")
    } else {
        format!("Files \u{2014} {host}:{path}")
    }
}

struct PendingUpload {
    /// Confirmed remote directory, or `None` to upload into the SFTP home directory once resolved.
    into: Option<RemotePath>,
    paths: Vec<PathBuf>,
    /// The list the upload shows under, decided when it was dropped.
    route: StripRoute,
}

/// Where a docked browser was for one terminal: folder, scroll offset, selection (by name) and
/// filter text (see `files_place`). Kept for this session only.
#[derive(Clone, Debug)]
pub struct Place {
    pub path: RemotePath,
    pub scroll_y: f32,
    pub sel: Selection,
    pub filter: String,
}

/// A place being restored: applied when the listing of generation `gn` is complete.
#[derive(Debug)]
struct Restoring {
    gn: u64,
    place: Place,
    /// The home folder was already tried as a fallback (`files_place::restore_fallback`).
    home_tried: bool,
    /// Why this is a fallback: shown once the listing is complete.
    note: Option<String>,
}

/// Why the SFTP Prod lock is on for a Files view: shown with the lock, so a lock that follows
/// another tab is not a mystery (audit 2 K8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProdLockReason {
    /// The browser's own tab (its bookmark, folder or profile) carries the Production label.
    OwnTab { label: String },
    /// Another open SSH tab to the same host carries it: the files are the same, so the docked
    /// browser locks too (fail-safe). `tab` is that tab's label as the tab bar shows it.
    SameHostTab { label: String, tab: String },
}

/// The SFTP Prod lock of a Files view, with its reason ([`files_prod_lock`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProdLockInfo {
    pub reason: ProdLockReason,
}

impl ProdLockInfo {
    /// The line shown beside the lock badge.
    pub fn reason_text(&self) -> String {
        match &self.reason {
            ProdLockReason::OwnTab { label } => format!("This tab is marked {label}"),
            ProdLockReason::SameHostTab { label, tab } => {
                format!("Another tab to this host (\"{tab}\") is marked {label}")
            }
        }
    }
}

/// The one rule for a Files view's Prod lock: off when the setting is off; else on when the
/// view's own tab is Production, or (docked browsers) when one of `same_host` (the other open SSH
/// tabs to its host, with their tab labels) is. The reason names which.
pub fn files_prod_lock(
    lock_on: bool,
    own: &crate::prod_shield::PaneEnv,
    same_host: &[(String, crate::prod_shield::PaneEnv)],
) -> Option<ProdLockInfo> {
    if !lock_on {
        return None;
    }
    let label = |e: &crate::prod_shield::PaneEnv| {
        e.label_name
            .clone()
            .unwrap_or_else(|| "Production".to_string())
    };
    if own.is_production {
        return Some(ProdLockInfo {
            reason: ProdLockReason::OwnTab { label: label(own) },
        });
    }
    same_host
        .iter()
        .find(|(_, e)| e.is_production)
        .map(|(tab, e)| ProdLockInfo {
            reason: ProdLockReason::SameHostTab {
                label: label(e),
                tab: tab.clone(),
            },
        })
}

pub struct FilesView {
    host: String,
    link: Link,
    slot: Arc<Slot>,
    queue: TransferQueue,
    ep: EndpointId,
    cwd: RemotePath,
    /// Where the running listing is going (None: none running). Equal to `cwd` for a refresh.
    pending_cwd: Option<RemotePath>,
    home: Option<RemotePath>,
    listing: Listing,
    sel: Selection,
    find: TypeFind,
    list_task: Option<AbortOnDrop>,
    /// Monotonic epoch incremented on every `attach` and disconnect so stale `Msg::Home` results
    /// from an older connection are dropped.
    attach_epoch: u64,
    home_task: Option<AbortOnDrop>,
    tx: mpsc::UnboundedSender<Msg>,
    _pump: Task<()>,
    _events: Task<()>,
    path_field: Entity<TextField>,
    _path_sub: Subscription,
    _path_blur: Option<(gpui::WindowId, Subscription)>,
    /// The filter box above the list.
    filter_field: Entity<TextField>,
    _filter_sub: Subscription,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    panel_scroll: ScrollHandle,
    board: Board,
    /// What `sync_transfers_event` last told the window (see `transfers_signature`).
    last_transfers: u64,
    panel_open: bool,
    batch_seq: u64,
    batch_of: HashMap<TransferId, u64>,
    /// Batches made by Compare & Sync, with how many of their copies were left alone because the
    /// destination changed after the scan (counted as each report comes in). When the last transfer
    /// of a batch ends, that count is shown in one toast.
    compare_batches: HashMap<u64, usize>,
    /// The list each batch (one user action) shows under, recorded when the action started; its
    /// transfers take it (`Row::route`). Kept while a row of the batch is on the board, and for
    /// the newest batch (a question about it may still be open).
    batch_routes: HashMap<u64, StripRoute>,
    /// Where this browser's own starts go (its drop target, its buttons): the Server list for
    /// the terminal it shows when docked (set by the root), its own transfer list in a Files pane.
    list_route: StripRoute,
    answers: BatchAnswers,
    /// Where each transfer puts its item (to find its partial files when a failed row is cleared).
    dests: HashMap<TransferId, ops::DestInfo>,
    /// Persistent ledger metadata per live SFTP transfer (empty for Private / temporary sessions).
    ledger_meta: HashMap<TransferId, SftpLedgerMeta>,
    /// Cloned store handle for non-private/non-temporary sessions so `shutdown` / `Drop` can
    /// persist `Cancelled` status for unfinished rows without needing a GPUI context.
    ledger_store: Option<nekoterm_store::Store>,
    /// How many times a folder was entered: with the path it says which visit an operation was for.
    nav_epoch: u64,
    conflicts: ConflictQueue<ConflictRequest>,
    conflict_dialog: Option<(Entity<ConflictDialog>, Subscription)>,
    chmod_dialog: Option<(Entity<chmod::ChmodDialog>, Subscription)>,
    symlink_dialog: Option<(Entity<symlink::SymlinkDialog>, Subscription)>,
    compare_dialog: Option<(Entity<compare::CompareDialog>, Subscription)>,
    search_dialog: Option<(Entity<search::RemoteSearchDialog>, Subscription)>,
    inline_edit_dialog: Option<(Entity<inline_edit::InlineEditDialog>, Subscription)>,
    archive_cancel: Option<nekoterm_core::ssh::sftp::CancellationToken>,
    archive_gen: u64,
    reveal_on_download_batch: Option<(u64, PathBuf)>,
    view_owner_id: registry::OwnerId,
    edit_conflict_dialogs: HashMap<u64, (Entity<edit::EditConflictDialog>, Subscription)>,
    edit_conflict_seq: HashMap<u64, u64>,
    conflict_retry: bool,
    /// The window this view was last drawn in: a conflict question waits for that window's dialogs,
    /// not for another window's. Identity only; set when the view is drawn.
    host_window: Option<gpui::WindowId>,
    /// Tests: a dialog counted as open (`open_dialog_entities`) without building one.
    #[cfg(all(test, not(windows)))]
    dialog_for_test: Option<gpui::EntityId>,
    private: bool,
    edits: edit::EditManager,
    edit_watch: Option<Task<()>>,
    edit_poll_busy: bool,
    /// What the last stop on close kept (the sentence and the folder), for the owner to say in a
    /// toast (`FilesView::take_kept_on_close`).
    kept_on_close: Option<(String, PathBuf)>,
    /// `user@host:port` of the live connection and the bookmark's name, for the `.nekoterm-origin`
    /// file beside a kept edit (told by the SSH view that owns this browser).
    origin_connection: Option<String>,
    origin_bookmark: Option<String>,
    edit_poll_epoch: u64,
    properties_seq: u64,
    delete: Option<DeleteRun>,
    delete_seq: u64,
    sync_ops: Option<SyncOpsRun>,
    sync_ops_seq: u64,
    attention: bool,
    repaint_pending: bool,
    last_dir: Option<PathBuf>,
    resume_key: Vec<u8>,
    /// A line under the list: the result of the last operation or the reason a listing failed.
    status: Option<(String, bool)>,
    /// Give the keyboard back to the list at the next draw (after the path bar was used).
    refocus: bool,
    /// A name to select once the listing that follows an operation is complete.
    want_select: Option<Vec<u8>>,
    /// A terminal's place being restored (`restore_place`); dropped by any other listing.
    restoring: Option<Restoring>,
    /// Every transfer was told to stop and the engine is removing the partial files.
    shutting_down: bool,
    /// The pane's width as last painted (decides how many columns a row has).
    width: Rc<std::cell::Cell<f32>>,
    /// Docked in the left panel, with the server's name for its path line: the compact layout
    /// (one path line, name and size; the shared toolbar holds the buttons). None in a pane.
    docked: Option<String>,
    /// The path line is the path field (after a click on it or Ctrl+L) until Enter or Esc.
    editing_path: bool,
    /// The shared toolbar acts on this browser (its path line is marked).
    marked: bool,
    /// The list's height as last painted (docked only; see `list_height`).
    list_h: Rc<std::cell::Cell<f32>>,
    /// Docked: closes this browser (the × on its path line).
    dock_close: Option<rows::CrumbFn>,
    /// Confirmed terminal-drop uploads waiting for SFTP connect or remote home resolution.
    pending_uploads: Vec<PendingUpload>,
    /// Canonical host key, cached pinned folders, and monotonic load epoch.
    pin_state: pins::PinState,
    /// Store event subscription cleaned up in `Drop`.
    pins_sub: Option<(
        nekoterm_store::Store,
        nekoterm_store::settings::SubscriptionId,
    )>,
    _pins_events_task: Option<Task<()>>,
    /// SFTP Prod-Lock state synced from `Root::sync_files_prod_locks`.
    prod_lock: Option<ProdLockInfo>,
    /// Counts the lock-on periods: a question belongs to the one it was asked in.
    prod_period: u64,
    /// Monotonic generation bumped on session attach/detach/shutdown to discard stale async
    /// download destination plans.
    download_plan_gen: u64,
    /// Inline Quick-Preview state, abort handle, and GPU texture retirement queue.
    preview: preview::PreviewState,
    /// The road of the attached session (told by the SSH view), for the flight recorder's undo.
    flight_route: Option<crate::route_identity::RouteIdentity>,
    /// The stop flag of each running undo, and whether it was this browser closing that set it.
    flight_stops: Vec<(Arc<AtomicBool>, Arc<AtomicBool>)>,
    /// The terminal a docked browser shows (`Root::set_dock_owner`).
    flight_owner: Option<PaneId>,
    /// Finished transfers by batch, for the one timeline entry a batch has.
    flight_batches: BTreeMap<u64, flight_batch::Batch>,
    /// The terminal each open external edit was started from.
    flight_edit_owners: HashMap<u64, Option<PaneId>>,
}

impl EventEmitter<FilesEvent> for FilesView {}

impl Focusable for FilesView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn random_key() -> Vec<u8> {
    let mut b = vec![0u8; 16];
    if getrandom::fill(&mut b).is_err() {
        // No random source: a key from the clock still keeps names apart between runs.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        b = t.to_le_bytes().to_vec();
    }
    b
}

impl FilesView {
    pub fn new(
        host: String,
        queue: TransferQueue,
        private: bool,
        pin_host_key: Option<String>,
        cx: &mut Context<Self>,
    ) -> FilesView {
        let pin_host_key = if private { None } else { pin_host_key };
        let slot = Arc::new(Slot::new());
        let ep = queue.add_endpoint(Arc::new(SlotProvider(slot.clone())), 2);
        let (tx, mut rx) = mpsc::unbounded::<Msg>();
        let pump = cx.spawn(async move |this, cx| {
            while let Some(m) = rx.next().await {
                if this.update(cx, |v, cx| v.on_msg(m, cx)).is_err() {
                    break;
                }
            }
        });
        let events = queue.events();
        let events_task = cx.spawn(async move |this, cx| {
            loop {
                let ev = events.recv().await;
                if this.update(cx, |v, cx| v.on_queue_event(ev, cx)).is_err() {
                    break;
                }
            }
        });
        let filter_field = cx.new(|cx| {
            TextField::new("files-filter", cx)
                .placeholder("Filter this folder (or just type a name to jump)")
        });
        let filter_sub = cx.subscribe(&filter_field, |this, f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {
                let t = f.read(cx).text().to_string();
                this.listing.set_filter(&t);
                this.sel.prune(&this.listing);
                cx.notify();
            }
            FieldEvent::Submit => this.focus_list_soon(cx),
            FieldEvent::Cancel => {
                this.clear_filter(cx);
                this.focus_list_soon(cx);
            }
        });
        let path_field = cx.new(|cx| TextField::new("files-path", cx));
        let sub = cx.subscribe(&path_field, |this, _f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Submit => {
                this.editing_path = false;
                this.path_submitted(cx)
            }
            FieldEvent::Cancel => {
                this.editing_path = false;
                this.reset_path_text(cx);
                this.focus_list_soon(cx);
            }
            FieldEvent::Changed => {}
        });
        let temporary = crate::app::is_temporary(cx);
        let mut edits = match edit_data_dir(cx) {
            // The start-up sweep is the app's (`Root::start_edit_sweep`), not a view's.
            Some(dir) => {
                edit::note_kept_root(&dir);
                edit::EditManager::new(&dir)
            }
            None => edit::EditManager::new_ephemeral(),
        };
        // One registry for every file browser of the app: one edit per remote file.
        edits.use_registry(cx.default_global::<registry::SharedRegistry>().clone());
        let resume_key = if private || temporary {
            random_key()
        } else {
            crate::app::services(cx)
                .and_then(|s| s.sftp_resume_key())
                .map(|k| k.to_vec())
                .unwrap_or_else(random_key)
        };
        let ledger_store = if private || temporary {
            None
        } else {
            crate::app::services(cx).map(|s| s.store().clone())
        };
        let mut view = FilesView {
            host,
            link: Link::Connecting,
            slot,
            queue,
            ep,
            cwd: RemotePath::default(),
            pending_cwd: None,
            home: None,
            listing: Listing::default(),
            sel: Selection::default(),
            find: TypeFind::default(),
            list_task: None,
            attach_epoch: 0,
            home_task: None,
            tx,
            _pump: pump,
            _events: events_task,
            path_field,
            _path_sub: sub,
            _path_blur: None,
            filter_field,
            _filter_sub: filter_sub,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            panel_scroll: ScrollHandle::new(),
            board: Board::default(),
            last_transfers: 0,
            panel_open: false,
            batch_seq: 0,
            batch_routes: HashMap::new(),
            list_route: StripRoute::FilesPane,
            batch_of: HashMap::new(),
            compare_batches: HashMap::new(),
            answers: BatchAnswers::default(),
            dests: HashMap::new(),
            ledger_meta: HashMap::new(),
            ledger_store,
            nav_epoch: 0,
            conflicts: ConflictQueue::default(),
            conflict_dialog: None,
            chmod_dialog: None,
            symlink_dialog: None,
            compare_dialog: None,
            search_dialog: None,
            inline_edit_dialog: None,
            archive_cancel: None,
            archive_gen: 0,
            reveal_on_download_batch: None,
            view_owner_id: registry::next_owner(),
            edit_conflict_dialogs: HashMap::new(),
            edit_conflict_seq: HashMap::new(),
            conflict_retry: false,
            host_window: None,
            #[cfg(all(test, not(windows)))]
            dialog_for_test: None,
            private,
            edits,
            edit_watch: None,
            edit_poll_busy: false,
            kept_on_close: None,
            origin_connection: None,
            origin_bookmark: None,
            edit_poll_epoch: 0,
            properties_seq: 0,
            delete: None,
            delete_seq: 0,
            sync_ops: None,
            sync_ops_seq: 0,
            attention: false,
            repaint_pending: false,
            last_dir: None,
            resume_key,
            status: None,
            refocus: false,
            want_select: None,
            restoring: None,
            shutting_down: false,
            width: Rc::new(std::cell::Cell::new(0.0)),
            docked: None,
            editing_path: false,
            marked: false,
            list_h: Rc::new(std::cell::Cell::new(0.0)),
            dock_close: None,
            pending_uploads: Vec::new(),
            pin_state: pins::PinState::new(private, pin_host_key),
            pins_sub: None,
            _pins_events_task: None,
            prod_lock: None,
            prod_period: 0,
            download_plan_gen: 0,
            preview: preview::PreviewState::new(),
            flight_route: None,
            flight_stops: Vec::new(),
            flight_owner: None,
            flight_batches: BTreeMap::new(),
            flight_edit_owners: HashMap::new(),
        };
        view.ensure_pins_subscription(cx);
        view.reload_pinned_paths(cx);
        view
    }

    // ------------------------------------------------------------ flight recorder

    pub fn set_flight_route(&mut self, route: crate::route_identity::RouteIdentity) {
        self.flight_route = Some(route);
    }

    /// The connection this browser works on now; `None` while it is not up.
    pub(crate) fn flight_identity(&self) -> Option<ConnectionStamp> {
        self.current_client()?;
        Some(ConnectionStamp {
            route: self.flight_route.clone()?,
            connection: self.origin_connection.clone()?,
        })
    }

    /// The lock-on period while Prod-Lock is on here.
    pub(crate) fn flight_lock_period(&self) -> Option<u64> {
        self.prod_lock.is_some().then_some(self.prod_period)
    }

    pub(crate) fn set_flight_owner(&mut self, owner: Option<PaneId>) {
        self.flight_owner = owner;
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn flight_owner_for_test(&self) -> Option<PaneId> {
        self.flight_owner
    }

    /// Prod-Lock turned on: the running undos must not write any more.
    pub(crate) fn abort_flight_undos(&mut self) {
        for (stop, _) in self.flight_stops.drain(..) {
            stop.store(true, Ordering::Release);
        }
    }

    /// This browser is going: as above, and they say so.
    fn close_flight_undos(&mut self) {
        for (stop, closed) in self.flight_stops.drain(..) {
            // One stopped before this keeps its own reason.
            if !stop.load(Ordering::Acquire) {
                closed.store(true, Ordering::Release);
                stop.store(true, Ordering::Release);
            }
        }
    }

    /// Run one undo on this browser's session. The caller has checked that this is the session the
    /// change was made on (`flight_identity`); `confirmed` is the lock-on period the Production
    /// question was answered in.
    pub(crate) fn flight_undo(
        &mut self,
        hook: UndoHook,
        confirmed: Option<u64>,
        log_pane: (PaneId, bool),
        cx: &mut Context<Self>,
    ) -> Result<Task<Result<(), String>>, String> {
        if self.prod_lock.is_some()
            && !dialogs::edit_start_confirmation_holds(
                confirmed.is_some(),
                true,
                confirmed.unwrap_or_default(),
                self.prod_period,
            )
        {
            return Err("Production lock changed; retry the action.".into());
        }
        let Some(client) = self.current_client() else {
            return Err("Not connected.".into());
        };
        let paths = match &hook {
            UndoHook::Rename { from, to, .. } => vec![from.clone(), to.clone()],
            UndoHook::Edit { path, .. } => vec![path.clone()],
        };
        // The same claim the editors take, so none of them writes the file meanwhile.
        let registry = cx
            .try_global::<registry::SharedRegistry>()
            .cloned()
            .unwrap_or_default();
        let owner = registry::next_owner();
        let server =
            registry::server_key(self.origin_connection.as_deref().unwrap_or(""), &self.host);
        for path in &paths {
            if let Err(holder) = registry.with(|r| r.claim(owner, &server, path, &self.host)) {
                registry.with(|r| r.release_owner(owner));
                return Err(registry::already_editing_text(
                    &safe_text(path.as_bytes()),
                    &holder,
                ));
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        self.flight_stops.retain(|(s, _)| Arc::strong_count(s) > 1);
        self.flight_stops.push((stop.clone(), closed.clone()));
        flight_undo::RunningUndos::add(
            self.origin_connection.clone().unwrap_or_default(),
            log_pane.0,
            log_pane.1,
            &stop,
            cx,
        );
        let Ok(job) = runtime::spawn(flight_undo::run_undo(client, hook, stop)) else {
            registry.with(|r| r.release_owner(owner));
            return Err("Background SSH runtime is unavailable.".into());
        };
        Ok(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(job)
                .await
                .unwrap_or_else(|_| Err("The undo was interrupted.".into()));
            let result = flight_undo::stop_reason(result, closed.load(Ordering::Acquire));
            registry.with(|r| r.release_owner(owner));
            let _ = this.update(cx, |v, cx| v.refresh(cx));
            result
        }))
    }

    // ------------------------------------------------------------ connection

    /// A new SFTP session (the first, or after a reconnect). The listing is read again.
    pub fn attach(&mut self, client: SftpClient, cx: &mut Context<Self>) {
        self.attach_epoch = self.attach_epoch.wrapping_add(1);
        self.download_plan_gen = self.download_plan_gen.wrapping_add(1);
        let epoch = self.attach_epoch;
        self.home_task = None;
        self.home = None;
        self.preview.close();
        self.slot.set(Some(client.clone()));
        self.edits_link_up();
        self.link = Link::Up;
        self.status = None;
        let tx = self.tx.clone();
        match runtime::spawn(async move {
            let r = client.home().await;
            let _ = tx.unbounded_send(Msg::Home(epoch, r));
        }) {
            Ok(h) => self.home_task = Some(AbortOnDrop(h)),
            Err(_) => {
                self.drain_home_waiting_uploads(
                    "Could not start the remote home lookup; queued upload was cancelled.",
                    cx,
                );
            }
        }
        if !self.cwd.is_empty() {
            let p = self.cwd.clone();
            self.start_list(p, true, cx);
        }
        self.flush_pending_uploads(cx);
        cx.notify();
    }

    /// The connection is up again (`attach` and `set_link` both come here): files with changes
    /// the server does not have are uploaded again.
    fn edits_link_up(&mut self) {
        self.edits.rearm_unsent();
    }

    pub fn set_link(&mut self, link: Link, cx: &mut Context<Self>) {
        let step = edit::link_step(self.link == Link::Up, &link);
        if link != Link::Up {
            self.attach_epoch = self.attach_epoch.wrapping_add(1);
            self.download_plan_gen = self.download_plan_gen.wrapping_add(1);
            self.properties_seq = self.properties_seq.wrapping_add(1);
            self.home_task = None;
            if link.is_lost()
                && let Some(text) = discard_uploads_for_lost_link(&mut self.pending_uploads)
            {
                self.toast(ToastLevel::Warning, text, cx);
            }
            if self.editing_path {
                self.editing_path = false;
                self.reset_path_text(cx);
            }
            self.slot.set(None);
            self.preview.close();
            self.close_chmod_dialog(cx);
            self.close_symlink_dialog(cx);
            self.close_compare_dialog(cx);
            self.close_search_dialog(cx);
            self.close_inline_edit_dialog(cx);
            if let Some(tok) = self.archive_cancel.take() {
                tok.cancel();
            }
            self.sync_ops = None;
            self.close_edit_conflict_dialogs_for_link_change(cx);
            // A listing running on the dead session ends with what it has.
            if self.listing.state == LoadState::Loading {
                self.list_task = None;
                self.listing.abandon();
                self.pending_cwd = None;
            }
            // Connecting does nothing to edits: they wait, and the connection coming back
            // uploads what was not sent. Only a connection that ended stops them, and then a
            // file the server does not have is kept, never removed.
            if step == edit::LinkStep::StopKeepingUnsent && self.edits.has_any() {
                self.stop_edits_keeping_unsent("Disconnected: stopped local editing.", cx);
            }
        }
        if step == edit::LinkStep::Resume {
            self.edits_link_up();
        }
        self.link = link;
        self.sync_transfers_event(cx);
        cx.notify();
    }

    pub fn has_attention(&self) -> bool {
        self.attention
    }

    pub fn title(&self) -> String {
        files_title(&self.host, self.cwd.as_bytes())
    }

    /// Current remote directory as UTF-8, if known and non-empty.
    pub fn cwd_str(&self) -> Option<&str> {
        std::str::from_utf8(self.cwd.as_bytes())
            .ok()
            .filter(|s| !s.is_empty())
    }

    /// True while the user is typing a path in the path field.
    pub fn is_editing_path(&self) -> bool {
        self.editing_path
    }

    /// True while an SFTP session is attached and active.
    pub fn is_connected(&self) -> bool {
        self.link == Link::Up
    }

    /// True if any terminal-drop uploads are still waiting for SFTP connect or home resolution.
    pub fn has_pending_uploads(&self) -> bool {
        !self.pending_uploads.is_empty()
    }

    /// Anything not finished: uploads waiting to start, or transfers not done. A reconnect over
    /// another route drops the browser; this says whether that costs the user work.
    pub fn has_unfinished_work(&self) -> bool {
        !self.pending_uploads.is_empty() || self.board.unfinished() > 0
    }

    /// Start uploading `paths` into `into` (or remote home when `None`), queueing until SFTP
    /// attaches or home resolves if the connection is still coming up.
    ///
    /// Returns `true` if the upload was started or queued, or `false` if rejected (e.g. down,
    /// empty, queue full, or home lookup failed to spawn).
    pub fn queue_or_upload_paths(
        &mut self,
        into: Option<RemotePath>,
        paths: Vec<PathBuf>,
        route: StripRoute,
        cx: &mut Context<Self>,
    ) -> bool {
        if paths.is_empty() {
            return false;
        }
        let target = into.filter(|p| !p.is_empty());
        match &self.link {
            Link::Up => match target {
                Some(dir) => {
                    self.upload_paths(dir, paths, route, cx);
                    true
                }
                None => {
                    if let Some(home) = self.home.clone() {
                        self.upload_paths(home, paths, route, cx);
                        true
                    } else if self.pending_uploads.len()
                        >= crate::drop_escape::MAX_PENDING_DROP_UPLOADS
                    {
                        self.toast(
                            ToastLevel::Warning,
                            "Too many uploads are already queued for this connection.".into(),
                            cx,
                        );
                        false
                    } else {
                        self.pending_uploads.push(PendingUpload {
                            into: None,
                            paths,
                            route,
                        });
                        self.ensure_home_lookup(cx);
                        !self.pending_uploads.is_empty()
                    }
                }
            },
            Link::Connecting => {
                if self.pending_uploads.len() >= crate::drop_escape::MAX_PENDING_DROP_UPLOADS {
                    self.toast(
                        ToastLevel::Warning,
                        "Too many uploads are already queued for this connection.".into(),
                        cx,
                    );
                    return false;
                }
                self.pending_uploads.push(PendingUpload {
                    into: target,
                    paths,
                    route,
                });
                true
            }
            Link::Down(_) | Link::WaitingReconnect(_) => {
                self.toast(
                    ToastLevel::Warning,
                    "The connection is down, so nothing was uploaded.".into(),
                    cx,
                );
                false
            }
        }
    }

    fn drain_home_waiting_uploads(&mut self, msg: &str, cx: &mut Context<Self>) {
        if let Some(text) = discard_uploads_waiting_for_home(&mut self.pending_uploads, msg) {
            self.toast(ToastLevel::Warning, text, cx);
        }
    }

    fn ensure_home_lookup(&mut self, cx: &mut Context<Self>) {
        if self.home_task.is_some() || self.home.is_some() {
            return;
        }
        let Some(client) = self.slot.get() else {
            self.drain_home_waiting_uploads(
                "Could not resolve the remote home folder; queued upload was cancelled.",
                cx,
            );
            return;
        };
        let epoch = self.attach_epoch;
        let tx = self.tx.clone();
        match runtime::spawn(async move {
            let r = client.home().await;
            let _ = tx.unbounded_send(Msg::Home(epoch, r));
        }) {
            Ok(h) => self.home_task = Some(AbortOnDrop(h)),
            Err(_) => {
                self.drain_home_waiting_uploads(
                    "Could not start the remote home lookup; queued upload was cancelled.",
                    cx,
                );
            }
        }
    }

    fn flush_pending_uploads(&mut self, cx: &mut Context<Self>) {
        if self.link != Link::Up || self.pending_uploads.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_uploads);
        let mut waiting_home = Vec::new();
        for item in pending {
            match item.into {
                Some(dir) => self.upload_paths(dir, item.paths, item.route, cx),
                None => {
                    if let Some(home) = self.home.clone() {
                        self.upload_paths(home, item.paths, item.route, cx);
                    } else {
                        waiting_home.push(item);
                    }
                }
            }
        }
        if !waiting_home.is_empty() {
            self.pending_uploads = waiting_home;
            self.ensure_home_lookup(cx);
        }
    }

    /// Docked in the left panel (`Some(server name)`): the compact layout, with `close` behind a
    /// × on the path line; None: a pane.
    pub fn set_docked(&mut self, label: Option<String>, close: Option<rows::CrumbFn>) {
        self.docked = label;
        self.dock_close = close;
    }

    /// Where this browser's own starts go from now on (see `list_route`).
    pub fn set_list_route(&mut self, route: StripRoute) {
        self.list_route = route;
    }

    #[cfg(all(test, not(windows)))]
    pub fn list_route(&self) -> StripRoute {
        self.list_route
    }

    #[cfg(all(test, not(windows)))]
    pub fn add_row_for_test(&mut self, row: Row) {
        self.board.add(row);
    }

    /// Count `id` as an open dialog of this view (`open_dialog_entities`).
    #[cfg(all(test, not(windows)))]
    pub fn set_dialog_open_for_test(&mut self, id: gpui::EntityId) {
        self.dialog_for_test = Some(id);
    }

    /// The Prod lock as it was last set (`set_prod_lock`).
    #[cfg(all(test, not(windows)))]
    pub fn prod_lock_for_test(&self) -> Option<&ProdLockInfo> {
        self.prod_lock.as_ref()
    }

    /// The folder shown, as if a listing of it had come.
    #[cfg(all(test, not(windows)))]
    pub fn set_cwd_for_test(&mut self, path: &str) {
        self.cwd = RemotePath::new(path.as_bytes().to_vec());
        self.pending_cwd = None;
    }

    /// The routes of the transfers that still run (for the count on the rail).
    pub fn running_routes(&self) -> Vec<StripRoute> {
        self.board
            .rows
            .iter()
            .filter(|r| !r.state.is_finished())
            .map(|r| r.route)
            .collect()
    }

    /// The docked list's height as last painted (None before the first paint or in a pane).
    pub fn list_height(&self) -> Option<f32> {
        let h = self.list_h.get();
        (self.docked.is_some() && h > 0.0).then_some(h)
    }

    /// The toolbar marks the browser it acts on.
    pub fn set_marked(&mut self, on: bool) {
        self.marked = on;
    }

    /// What the shared toolbar of the docked view can do here.
    pub fn bar_state(&self) -> BarState {
        let connected = self.link == Link::Up;
        let picked = self.sel.visible_count(&self.listing);
        let (pin, pinned, pin_private) = pins::bar_pin_state(
            self.private,
            connected,
            self.pin_state.host_key().is_some(),
            self.cwd.as_bytes(),
            self.pin_state.pins(),
        );
        let preview_open = self.preview.is_open();
        let preview = preview_open || (connected && self.previewable_target(None).is_some());
        let preview_will_close = self.preview_button_closes();
        BarState {
            up: self.cwd.parent().is_some(),
            refresh: connected,
            home: connected && self.home.is_some(),
            upload: connected,
            download: connected && picked > 0,
            new_folder: connected,
            rename: connected && picked == 1,
            delete: connected && picked > 0,
            copy_path: true,
            hidden_on: self.listing.show_hidden(),
            drives: false,
            pin,
            pinned,
            pin_private,
            preview,
            preview_open,
            preview_will_close,
        }
    }

    /// A command of the shared toolbar (a disabled one does nothing).
    pub fn bar(&mut self, a: BarAction, window: &mut Window, cx: &mut Context<Self>) {
        let s = self.bar_state();
        match a {
            BarAction::Up if s.up => self.go_up(cx),
            BarAction::Refresh if s.refresh => self.refresh(cx),
            BarAction::Home if s.home => self.go_home(cx),
            BarAction::TogglePinCurrent if s.pin => self.toggle_pin_current(cx),
            BarAction::TogglePreview if s.preview => self.toggle_preview(cx),
            BarAction::Upload if s.upload => self.upload_files_picker(cx),
            BarAction::UploadFolder if s.upload => self.upload_folder_picker(cx),
            BarAction::Download if s.download => self.download_selected(cx),
            BarAction::NewFolder if s.new_folder => self.new_folder_prompt(cx),
            BarAction::NewSymlink if s.new_folder => self.show_symlink_dialog(None, cx),
            BarAction::Rename if s.rename => self.rename_prompt(cx),
            BarAction::Delete if s.delete => self.delete_prompt(cx),
            BarAction::CopyPath => self.copy_path(cx),
            BarAction::ToggleHidden => {
                let on = !self.listing.show_hidden();
                self.listing.set_show_hidden(on);
                cx.notify();
            }
            BarAction::EditPath => {
                self.ensure_path_blur(window, cx);
                self.editing_path = true;
                let f = self.path_field.clone();
                f.update(cx, |f, cx| {
                    f.select_all(cx);
                    f.focus(window);
                });
                cx.notify();
            }
            BarAction::Filter => {
                let f = self.filter_field.clone();
                f.update(cx, |f, cx| {
                    f.select_all(cx);
                    f.focus(window);
                });
                cx.notify();
            }
            BarAction::CompareSync if self.can_compare() => self.open_compare_picker(cx),
            _ => {}
        }
    }

    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        vec![
            self.focus.clone(),
            self.path_field.read(cx).focus_handle(cx),
            self.filter_field.read(cx).focus_handle(cx),
        ]
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn filter_focus(&self, cx: &App) -> FocusHandle {
        self.filter_field.read(cx).focus_handle(cx)
    }

    pub fn pinned_paths(&self) -> &[nekoterm_store::PinnedPath] {
        self.pin_state.pins()
    }

    fn ensure_pins_subscription(&mut self, cx: &mut Context<Self>) {
        if self.private || self.pin_state.host_key().is_none() || self.pins_sub.is_some() {
            return;
        }
        let Some(svc) = crate::app::services(cx) else {
            return;
        };
        let store = svc.store().clone();
        let (ptx, mut prx) = mpsc::unbounded::<()>();
        let sub_id = store.subscribe_events(move |ev| {
            if matches!(ev, nekoterm_store::StoreEvent::PinnedPathsChanged) {
                let _ = ptx.unbounded_send(());
            }
        });
        let task = cx.spawn(async move |this, cx| {
            while prx.next().await.is_some() {
                while prx.try_recv().is_ok() {}
                if this.update(cx, |v, cx| v.reload_pinned_paths(cx)).is_err() {
                    break;
                }
            }
        });
        self.pins_sub = Some((store, sub_id));
        self._pins_events_task = Some(task);
    }

    /// Update the canonical host key used for pinned folders (e.g. after "Save as bookmark" or
    /// retargeting). Clears prior pins, invalidates any in-flight load, ensures the store event
    /// subscription is active, and reloads pins for the new host key.
    pub fn set_pin_host_key(&mut self, key: Option<String>, cx: &mut Context<Self>) {
        if !self.pin_state.set_host_key(self.private, key) {
            return;
        }
        if self.pin_state.host_key().is_none() {
            if let Some((store, id)) = self.pins_sub.take() {
                store.unsubscribe_events(id);
            }
            self._pins_events_task = None;
        } else {
            self.ensure_pins_subscription(cx);
            self.reload_pinned_paths(cx);
        }
        cx.notify();
    }

    pub fn reload_pinned_paths(&mut self, cx: &mut Context<Self>) {
        self.ensure_pins_subscription(cx);
        let Some((host_key, epoch)) = self.pin_state.begin_load(self.private) else {
            return;
        };
        crate::app::with_store(
            cx,
            move |svc| svc.store().list_pinned_paths(&host_key),
            move |this, res, cx| {
                if let Some(Ok(list)) = res
                    && this.pin_state.apply_loaded(this.private, epoch, list)
                {
                    cx.notify();
                }
            },
        );
    }

    pub fn jump_to_pin(&mut self, pin_id: &str, cx: &mut Context<Self>) {
        if let Some(pin) = self.pin_state.pins().iter().find(|p| p.id == pin_id) {
            let path = pin.path.clone();
            self.go(RemotePath::new(path.into_bytes()), cx);
        }
    }

    pub fn toggle_pin_current(&mut self, cx: &mut Context<Self>) {
        if self.private {
            return;
        }
        let Some(host_key) = self.pin_state.host_key().map(str::to_string) else {
            return;
        };
        let Some(path) = pins::cwd_string(self.cwd.as_bytes()) else {
            self.toast(
                ToastLevel::Warning,
                "This folder path cannot be pinned.".into(),
                cx,
            );
            return;
        };
        crate::app::with_store(
            cx,
            move |svc| svc.store().toggle_pinned_path(&host_key, &path, ""),
            |this, res, cx| match res {
                Some(Ok(_)) => {
                    if this.pins_sub.is_none() {
                        this.reload_pinned_paths(cx);
                    }
                }
                Some(Err(e)) => {
                    this.toast(
                        ToastLevel::Warning,
                        crate::app::describe_store_error(&e),
                        cx,
                    );
                }
                None => {}
            },
        );
    }

    fn remove_pin(&mut self, id: String, cx: &mut Context<Self>) {
        if self.private {
            return;
        }
        crate::app::with_store(
            cx,
            move |svc| svc.store().remove_pinned_path(&id),
            |this, res, cx| match res {
                Some(Ok(())) => {
                    if this.pins_sub.is_none() {
                        this.reload_pinned_paths(cx);
                    }
                }
                Some(Err(e)) => {
                    this.toast(
                        ToastLevel::Warning,
                        crate::app::describe_store_error(&e),
                        cx,
                    );
                }
                None => {}
            },
        );
    }

    fn rename_pin_prompt(&mut self, pin: nekoterm_store::PinnedPath, cx: &mut Context<Self>) {
        if self.private {
            return;
        }
        let this = cx.weak_entity();
        let id = pin.id.clone();
        let safe_path = path_text(pin.path.as_bytes());
        self.prompt(
            PromptSpec {
                title: "Rename pinned folder".into(),
                label: format!("Label for {safe_path} (leave empty to use the folder name):"),
                initial: pin.label,
                allow_empty: true,
                shown: None,
                confirm_label: "Save".into(),
                then: Rc::new(move |label, _w, cx| {
                    let id = id.clone();
                    let _ = this.update(cx, |v, cx| v.rename_pin(id, label, cx));
                }),
            },
            cx,
        );
    }

    fn rename_pin(&mut self, id: String, label: String, cx: &mut Context<Self>) {
        if self.private {
            return;
        }
        crate::app::with_store(
            cx,
            move |svc| svc.store().rename_pinned_path(&id, &label),
            |this, res, cx| match res {
                Some(Ok(())) => {
                    if this.pins_sub.is_none() {
                        this.reload_pinned_paths(cx);
                    }
                }
                Some(Err(e)) => {
                    this.toast(
                        ToastLevel::Warning,
                        crate::app::describe_store_error(&e),
                        cx,
                    );
                }
                None => {}
            },
        );
    }

    pub fn paused_transfers(&self) -> usize {
        self.board.paused()
    }

    pub fn unfinished_transfers(&self) -> usize {
        self.board.unfinished()
    }

    pub fn host_key(&self) -> Option<&str> {
        self.pin_state.host_key()
    }

    pub fn is_private(&self) -> bool {
        self.private
    }

    pub fn link_state(&self) -> &Link {
        &self.link
    }

    pub fn live_transfer_snapshots(&self) -> Vec<LiveSftpSnapshot> {
        self.live_transfer_snapshots_where(|_, _| true)
    }

    /// The snapshots of the rows `keep` takes (given the row and its ledger id), without
    /// copying the others (the strips skip finished rows that already left them).
    pub fn live_transfer_snapshots_where(
        &self,
        keep: impl Fn(&Row, &str) -> bool,
    ) -> Vec<LiveSftpSnapshot> {
        let host_key = self.pin_state.host_key().unwrap_or("").to_string();
        let online = self.link == Link::Up;
        self.board
            .rows
            .iter()
            .filter_map(|r| {
                let meta = self.ledger_meta.get(&r.id);
                let ledger_id = meta
                    .map(|m| m.ledger_id.clone())
                    .unwrap_or_else(|| format!("sftp-live:{}", r.id.0));
                if !keep(r, &ledger_id) {
                    return None;
                }
                Some(LiveSftpSnapshot {
                    transfer_id: r.id,
                    ledger_id,
                    host_key: host_key.clone(),
                    host_label: self.host.clone(),
                    name: r.name.clone(),
                    direction: match r.direction {
                        Direction::Download => nekoterm_store::TransferDirection::Download,
                        Direction::Upload => nekoterm_store::TransferDirection::Upload,
                    },
                    state: r.state.clone(),
                    online,
                    bytes_done: r.bytes_done,
                    bytes_total: r.bytes_total,
                    rate: r.rate,
                    eta: r.eta,
                    error: r.error.clone(),
                    skipped: r.skipped,
                    resume_text: r.resume_text(),
                    route: r.route,
                    local_path: meta.map(|m| m.local_path.clone()).unwrap_or_default(),
                    remote_path: meta.map(|m| m.remote_path.clone()).unwrap_or_default(),
                    is_dir: meta
                        .map(|m| m.is_dir)
                        .or_else(|| self.dests.get(&r.id).map(|d| d.is_dir))
                        .unwrap_or(false),
                    created_at: meta.map(|m| m.created_at).unwrap_or(0),
                })
            })
            .collect()
    }

    pub fn pause_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.pause(id, cx);
    }

    pub fn resume_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.resume(id, cx);
    }

    pub fn cancel_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.cancel(id, cx);
    }

    pub fn retry_transfer(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.retry(id, cx);
    }

    pub fn clear_clean_finished_rows(&mut self, cx: &mut Context<Self>) {
        for id in self.board.clear_finished() {
            self.queue.forget(id);
            self.batch_of.remove(&id);
            self.dests.remove(&id);
            self.ledger_meta.remove(&id);
        }
        self.sync_transfers_event(cx);
        cx.notify();
    }

    /// Resume or retry a persisted SFTP transfer ledger entry on this connected (or reconnecting)
    /// non-private `FilesView`, seeding its verified [`ResumeCheckpoint`] when present.
    pub fn resume_from_ledger(
        &mut self,
        entry: nekoterm_store::TransferLedgerEntry,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.private {
            return Err("Cannot resume persisted transfers in a Private tab.".into());
        }
        if self.has_unfinished_ledger_id(&entry.id) {
            return Err(format!(
                "\"{}\" is already in progress.",
                crate::ui::display::display_text(&entry.name, 80)
            ));
        }
        if entry.local_path.is_empty() || entry.remote_path.is_empty() {
            return Err("Transfer paths are incomplete and cannot be resumed.".into());
        }
        let local = PathBuf::from(&entry.local_path);
        let remote = RemotePath::new(entry.remote_path.as_bytes().to_vec());
        let (direction, source, destination, dest_info, is_dir) = match entry.direction {
            nekoterm_store::TransferDirection::Download => {
                if let Some(parent) = local.parent()
                    && !parent.as_os_str().is_empty()
                    && !parent.is_dir()
                {
                    return Err(format!(
                        "Destination folder \"{}\" no longer exists.",
                        parent.display()
                    ));
                }
                let is_dir = entry.is_dir;
                (
                    Direction::Download,
                    Location::Remote(self.ep, remote),
                    Location::Local(local.clone()),
                    ops::DestInfo {
                        at: ops::Where::Local(local),
                        is_dir,
                    },
                    is_dir,
                )
            }
            nekoterm_store::TransferDirection::Upload => {
                if !local.exists() {
                    return Err(format!(
                        "Source file \"{}\" no longer exists.",
                        local.display()
                    ));
                }
                let is_dir = entry.is_dir || local.is_dir();
                (
                    Direction::Upload,
                    Location::Local(local),
                    Location::Remote(self.ep, remote.clone()),
                    ops::DestInfo {
                        at: ops::Where::Remote(remote),
                        is_dir,
                    },
                    is_dir,
                )
            }
        };
        let checkpoint = resume_checkpoint_from_entry(&entry, is_dir);
        let batch = self.new_batch(self.list_route);
        let label = entry.name.clone();
        self.enqueue_with_ledger(
            batch,
            direction,
            label,
            source,
            destination,
            dest_info,
            Some((entry.id, entry.created_at, entry.write_seq)),
            checkpoint,
            cx,
        )
    }

    fn has_unfinished_ledger_id(&self, ledger_id: &str) -> bool {
        has_unfinished_ledger_id_in(&self.board, &self.ledger_meta, ledger_id)
    }

    /// Rows, their states and the link, as one number: the window's transfer strips and the
    /// Transfers view must hear when a row is added, removed (a dismiss, a clear, a trim) or
    /// changes state, or when the link goes up or down (a retrying row moves only while it is up);
    /// progress alone does not count.
    fn transfers_signature(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.board.rows.len().hash(&mut h);
        for r in &self.board.rows {
            r.id.0.hash(&mut h);
            std::mem::discriminant(&r.state).hash(&mut h);
            r.clean_up.hash(&mut h);
        }
        (self.link == Link::Up).hash(&mut h);
        h.finish()
    }

    fn sync_transfers_event(&mut self, cx: &mut Context<Self>) {
        let n = self.transfers_signature();
        if n != self.last_transfers {
            self.last_transfers = n;
            cx.emit(FilesEvent::TransfersChanged);
        }
    }

    /// Every custom dialog entity currently open for this pane (the root closes them with the pane).
    pub fn open_dialog_entities(&self) -> Vec<gpui::EntityId> {
        let mut ids = Vec::new();
        if let Some((d, _)) = &self.conflict_dialog {
            ids.push(d.entity_id());
        }
        if let Some((d, _)) = &self.chmod_dialog {
            ids.push(d.entity_id());
        }
        if let Some((d, _)) = &self.symlink_dialog {
            ids.push(d.entity_id());
        }
        if let Some((d, _)) = &self.compare_dialog {
            ids.push(d.entity_id());
        }
        if let Some((d, _)) = &self.search_dialog {
            ids.push(d.entity_id());
        }
        if let Some((d, _)) = &self.inline_edit_dialog {
            ids.push(d.entity_id());
        }
        for (d, _) in self.edit_conflict_dialogs.values() {
            ids.push(d.entity_id());
        }
        #[cfg(all(test, not(windows)))]
        ids.extend(self.dialog_for_test);
        ids
    }

    /// True when connected and showing a resolved remote folder that can be compared.
    pub fn can_compare(&self) -> bool {
        self.link == Link::Up && !self.cwd.is_empty()
    }

    pub fn close_decision(&self) -> CloseDecision {
        let base = close_decision(&self.board.rows);
        let active_edits = self.edits.sessions().len() + self.edits.pending_count();
        let pending_uploads = self.pending_uploads.len();
        let sync_ops_running = usize::from(self.sync_ops.is_some());
        let in_flight: Vec<RemotePath> = self
            .edits
            .sessions()
            .iter()
            .filter(|s| s.in_flight)
            .map(|s| s.remote_path.clone())
            .collect();
        let unsent: Vec<String> = self
            .edits
            .unsent_files()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        combine_close_decision(base, active_edits, unsent, in_flight, sync_ops_running)
            .with_extra_queued(pending_uploads)
    }

    /// Build `Cancelled` ledger entries for all unfinished tracked SFTP transfers and remove them
    /// from `ledger_meta` so `shutdown()` and `Drop` never double-write.
    fn take_cancelled_ledger_entries(&mut self) -> Vec<nekoterm_store::TransferLedgerEntry> {
        let host_key = self.pin_state.host_key().unwrap_or("").to_string();
        build_cancelled_ledger_entries(
            self.private,
            &host_key,
            &self.host,
            &self.board,
            &mut self.ledger_meta,
        )
    }

    /// Close any open Quick-Preview and release all retired GPU image textures on `window`.
    pub fn drop_gpu_images(&mut self, window: &mut Window) {
        self.preview.close();
        self.preview.drain_retired_images(window);
    }

    /// Close any open Quick-Preview and return all retired GPU image textures for deferred
    /// window cleanup when this view is dropped without a `Window` reference.
    pub fn take_gpu_images(&mut self) -> Vec<Arc<gpui::RenderImage>> {
        self.preview.close();
        self.preview.take_retired_images()
    }

    /// Stop every edit for good (pane or window closing): a file the server does not have is
    /// moved to the kept folder first, never removed. No toast: the close question named it.
    fn stop_edits_keeping_quietly(&mut self) -> edit::StopOutcome {
        let (stop, report) = self.edits.stop_all_keeping(std::time::SystemTime::now());
        if !report.kept.is_empty() || !report.failed.is_empty() {
            eprintln!(
                "remote edit: kept {} unsent file(s) in the edit-kept folder on close, {} could not be moved",
                report.kept.len(),
                report.failed.len()
            );
            // The owner of this view (the pane's close) says it in a toast with Open folder.
            if let Some(dir) = report.dir.clone() {
                self.kept_on_close =
                    Some((edit::stopped_text("Closed the file browser.", &report), dir));
            }
        }
        stop
    }

    /// The live connection of this browser (`user@host:port`), recorded beside kept edits.
    pub fn set_origin_connection(&mut self, connection: String) {
        self.origin_connection = Some(connection);
        self.refresh_origin();
    }

    /// The origin of running edits follows what this browser now knows (the bookmark's name
    /// arrives after the connection is up; a reconnect may be as another user).
    fn refresh_origin(&mut self) {
        self.edits.set_origin(edit::EditOrigin {
            host: self.host.clone(),
            connection: self.origin_connection.clone().unwrap_or_default(),
            bookmark: self.origin_bookmark.clone(),
        });
    }

    /// The name of the bookmark this connection came from, recorded beside kept edits.
    pub fn set_origin_bookmark(&mut self, name: Option<String>) {
        self.origin_bookmark = name;
        self.refresh_origin();
    }

    /// What the stop on close kept: the toast text and the folder (once).
    pub fn take_kept_on_close(&mut self) -> Option<(String, PathBuf)> {
        self.kept_on_close.take()
    }

    /// For a browser about to be dropped without a question (the connection target changed):
    /// keep what the server does not have and say where, in a sentence for a notice.
    pub fn keep_unsent_before_drop(&mut self, lead: &str) -> Option<String> {
        if self.edits.is_empty() {
            return None;
        }
        self.edit_watch = None;
        self.edit_poll_busy = false;
        self.edit_poll_epoch = self.edit_poll_epoch.wrapping_add(1);
        let (stop, report) = self.edits.stop_all_keeping(std::time::SystemTime::now());
        if let Some(dir) = stop.old_session_dir.clone() {
            let root = stop.edit_tmp_root.clone();
            let handles = stop.upload_handles;
            let work = async move {
                if !handles.is_empty() {
                    let _ =
                        tokio::time::timeout(SHUTDOWN_BOUND, futures::future::join_all(handles))
                            .await;
                }
                let _ = tokio::task::spawn_blocking(move || edit::cleanup_session_dir(&dir, &root))
                    .await;
            };
            let _ = runtime::spawn(work);
        }
        // The caller shows this sentence as a notice: the folder is announced.
        if let Some(dir) = &report.dir {
            edit::mark_announced(dir);
        }
        (!report.kept.is_empty() || !report.failed.is_empty())
            .then(|| edit::stopped_text(lead, &report))
    }

    /// Cancel every transfer, sync-ops task, and edit session and wait (at most `bound`) for
    /// cancelled work and the engine to remove partial/temporary files before closing `self.slot`.
    pub fn shutdown(&mut self, bound: Duration) -> oneshot::Receiver<bool> {
        self.shutting_down = true;
        self.download_plan_gen = self.download_plan_gen.wrapping_add(1);
        self.preview.close();
        self.edit_watch = None;
        self.edit_poll_busy = false;
        self.edit_poll_epoch = self.edit_poll_epoch.wrapping_add(1);
        let cancelled_ledger = self.take_cancelled_ledger_entries();
        let ledger_store = self.ledger_store.clone();
        let sync_handle = self.sync_ops.take().and_then(|mut s| {
            s.cancel.cancel();
            s.handle.take()
        });
        let stop = self.stop_edits_keeping_quietly();
        // Collect failed transfers to sweep AFTER `q.shutdown` finishes cancelling and cleaning
        // active transfers, then clean them sequentially so overlapping destinations never conflict.
        let failed_to_sweep = self.board.to_sweep();
        let (tx, rx) = oneshot::channel();
        let q = self.queue.clone();
        let slot = self.slot.clone();
        let old_dir_async = stop.old_session_dir.clone();
        let root_async = stop.edit_tmp_root.clone();
        let mut handles = stop.upload_handles;
        if let Some(h) = sync_handle {
            handles.push(h);
        }
        let cancelled_async = cancelled_ledger.clone();
        let store_async = ledger_store.clone();
        let spawned = runtime::spawn(async move {
            let deadline = tokio::time::Instant::now() + bound;
            if let Some(store) = store_async
                && !cancelled_async.is_empty()
            {
                let _ = tokio::task::spawn_blocking(move || {
                    for entry in &cancelled_async {
                        crate::lasting_status::ledger_write(store.upsert_transfer(entry));
                    }
                })
                .await;
            }
            let edit_ok = if handles.is_empty() {
                true
            } else {
                tokio::time::timeout_at(deadline, futures::future::join_all(handles))
                    .await
                    .is_ok()
            };
            if let Some(dir) = old_dir_async {
                let _ = tokio::task::spawn_blocking(move || {
                    edit::cleanup_session_dir(&dir, &root_async)
                })
                .await;
            }
            slot.close();
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let mut queue_ok = q.shutdown(rem).await;
            for id in failed_to_sweep {
                if q.clean_failed(id).is_ok()
                    && tokio::time::timeout_at(deadline, q.wait_cleaned(id))
                        .await
                        .is_err()
                {
                    queue_ok = false;
                }
            }
            let _ = tx.send(edit_ok && queue_ok);
        });
        if spawned.is_err() {
            // No runtime: nothing async is running either.
            if let Some(store) = ledger_store {
                for entry in &cancelled_ledger {
                    crate::lasting_status::ledger_write(store.upsert_transfer(entry));
                }
            }
            if let Some(dir) = stop.old_session_dir {
                edit::cleanup_session_dir(&dir, &stop.edit_tmp_root);
            }
            self.slot.close();
            let (tx2, rx2) = oneshot::channel();
            let _ = tx2.send(true);
            return rx2;
        }
        rx
    }

    /// Folders where a partial file may stay if the clean-up of this pane does not finish.
    pub fn leftover_places(&self) -> Vec<String> {
        match self.close_decision() {
            CloseDecision::Ask { places, .. } => places,
            CloseDecision::Close => Vec::new(),
        }
    }

    /// The folder shown now, as what an operation started here is for.
    fn here(&self) -> OpFolder {
        OpFolder {
            dir: self.cwd.clone(),
            epoch: self.nav_epoch,
        }
    }

    // ------------------------------------------------------------ messages

    fn on_msg(&mut self, m: Msg, cx: &mut Context<Self>) {
        match m {
            Msg::Home(epoch, _) if epoch != self.attach_epoch => {}
            Msg::Home(_, Ok(h)) => {
                self.home_task = None;
                self.home = Some(h.clone());
                if self.cwd.is_empty() && self.pending_cwd.is_none() {
                    self.start_list(h, false, cx);
                }
                self.flush_pending_uploads(cx);
                cx.notify();
            }
            Msg::Home(_, Err(e)) => {
                self.home_task = None;
                self.drain_home_waiting_uploads(
                    "Could not resolve the remote home folder; queued upload was cancelled.",
                    cx,
                );
                self.say(
                    format!("Could not find the home folder: {}", plain_error(&e)),
                    true,
                );
                if self.cwd.is_empty() {
                    self.start_list(RemotePath::from("/"), false, cx);
                }
                cx.notify();
            }
            Msg::Resolved(gn, p) => {
                if gn == self.listing.generation() && self.pending_cwd.is_some() {
                    self.pending_cwd = Some(p);
                }
            }
            Msg::Batch(gn, entries) => {
                if !self.listing.batch(gn, entries) {
                    return;
                }
                // The first rows of a navigation (or initial unbuffered listing) replace the old
                // folder's rows and establish `self.cwd` immediately so interactive rows never
                // operate against an empty `cwd`.
                if self.pending_cwd.as_ref().is_some_and(|p| *p != self.cwd)
                    && (!self.listing.is_buffered() || self.listing.promote(gn))
                {
                    self.enter_pending(cx);
                }
                cx.notify();
            }
            Msg::Done(gn, rejected) => {
                if !self.listing.finish(gn, rejected) {
                    return;
                }
                crate::stats::trace(&format!(
                    "files-list-done entries={}",
                    self.listing.received
                ));
                self.list_finished(cx);
            }
            Msg::Cut(gn) => {
                if self.listing.cut_off(gn) {
                    self.list_finished(cx);
                }
            }
            Msg::ListFailed(gn, e) => {
                let target = self.pending_cwd.clone();
                if !self.listing.fail(gn, plain_error(&e)) {
                    return;
                }
                if self.cwd.is_empty() {
                    self.listing.clear_entries();
                    self.sel.clear();
                }
                self.pending_cwd = None;
                self.list_task = None;
                let shown = target.map(|t| path_text(t.as_bytes())).unwrap_or_default();
                let why = format!("Could not open {shown}: {}", plain_error(&e));
                self.say(why.clone(), true);
                self.reset_path_text(cx);
                // A terminal's place that is gone must not leave the previous terminal's folder
                // on screen as this one's.
                self.restore_failed(gn, &why, cx);
                cx.notify();
            }
            Msg::OpDone {
                folder,
                what,
                result,
                select,
                affected_path,
                record,
            } => {
                if let Some(mut r) = record {
                    if let Err(e) = &result {
                        r.error = Some(plain_error(e));
                        r.undo = None;
                    }
                    // Without the look after the rename there is nothing safe to undo.
                    if r.undo.as_ref().is_some_and(|u| {
                        matches!(&u.hook, UndoHook::Rename { item, .. } if item.get().is_none())
                    }) {
                        r.undo = None;
                    }
                    cx.emit(FilesEvent::Flight(r));
                }
                // The result may come after the user went to another folder: it then says so and
                // leaves the folder shown, its selection and its listing alone.
                let here = folder.is_shown(&self.cwd, self.nav_epoch);
                let place = path_text(folder.dir.as_bytes());
                if result.is_ok()
                    && let Some(path) = affected_path
                {
                    self.preview.close_if_path_matches(&path);
                }
                match result {
                    Ok(()) if here => {
                        self.say(format!("{what}: done."), false);
                        self.want_select = select;
                        let p = self.cwd.clone();
                        self.start_list(p, true, cx);
                    }
                    Ok(()) => self.toast(ToastLevel::Info, format!("{what}: done in {place}."), cx),
                    Err(e) if here => self.say(format!("{what} failed: {}", plain_error(&e)), true),
                    Err(e) => self.toast(
                        ToastLevel::Warning,
                        format!("{what} in {place} failed: {}", plain_error(&e)),
                        cx,
                    ),
                }
                cx.notify();
            }
            Msg::DeleteDone { id, result } => {
                if self.delete.as_ref().map(|d| d.id) != Some(id) {
                    return;
                }
                let Some(run) = self.delete.take() else {
                    return;
                };
                {
                    let mut names: Vec<String> = run
                        .paths
                        .iter()
                        .take(5)
                        .map(|p| safe_text(p.as_bytes()))
                        .collect();
                    if run.paths.len() > names.len() {
                        names.push(format!("and {} more", run.paths.len() - names.len()));
                    }
                    let mut r = FileRecord::new(FileOp::Delete, names.join(", "));
                    r.owner = run.owner;
                    r.error = match &result {
                        Err(e) => Some(plain_error(e)),
                        Ok(()) if run.counts.failed() > 0 => run.counts.first_problem(),
                        Ok(()) => None,
                    };
                    cx.emit(FilesEvent::Flight(Box::new(r)));
                }
                if run.counts.removed() > 0 || result.is_ok() {
                    self.preview.close_if_any_path_matches(&run.paths);
                }
                let text = ops::delete_summary(
                    run.counts.removed_for_summary(result.is_ok()),
                    run.counts.failed(),
                    run.counts.first_problem().as_deref(),
                    result.as_ref().err(),
                );
                let bad = run.counts.failed() > 0 || result.is_err();
                if run.folder.is_shown(&self.cwd, self.nav_epoch) {
                    self.say(text, bad);
                    self.sel.clear();
                    let p = self.cwd.clone();
                    self.start_list(p, true, cx);
                } else {
                    let place = path_text(run.folder.dir.as_bytes());
                    self.toast(
                        if bad {
                            ToastLevel::Warning
                        } else {
                            ToastLevel::Info
                        },
                        format!("In {place}: {text}"),
                        cx,
                    );
                }
                cx.notify();
            }
            Msg::Cleaned(id) => {
                if self.board.cleaned(id) {
                    crate::stats::trace(&format!("files-row-cleaned id={}", id.0));
                    self.prune_finished_history();
                    self.sync_transfers_event(cx);
                    cx.notify();
                }
            }
            Msg::Swept { id, result } => {
                let info = self.dests.get(&id).cloned();
                let left = info.as_ref().and_then(|i| ops::leftover_text(i, &result));
                // Unknown destination: nothing can be said about it, so nothing is claimed.
                let left = match (left, &info) {
                    (None, None) => Some("It is not known where its partial files are.".into()),
                    (l, _) => l,
                };
                crate::stats::trace(&format!(
                    "files-row-swept id={} left={}",
                    id.0,
                    left.is_some()
                ));
                if self.board.swept(id, left.clone()) {
                    self.queue.forget(id);
                    self.dests.remove(&id);
                    self.batch_of.remove(&id);
                } else if let Some(t) = left {
                    self.toast(ToastLevel::Warning, t, cx);
                }
                self.sync_transfers_event(cx);
                cx.notify();
            }
            Msg::LinkTarget {
                folder,
                name,
                path,
                result,
            } => {
                // A click in a folder the user has left must not take them somewhere now.
                if !folder.is_shown(&self.cwd, self.nav_epoch) {
                    return;
                }
                match result {
                    Ok(true) => self.go(path, cx),
                    Ok(false) => self.say(
                        format!(
                            "\"{}\" is a link to a file. Select it and use Download.",
                            safe_text(&name)
                        ),
                        false,
                    ),
                    Err(e) => self.say(
                        format!(
                            "\"{}\" could not be followed: {}",
                            safe_text(&name),
                            plain_error(&e)
                        ),
                        true,
                    ),
                }
            }
            Msg::PropertiesLinkTarget {
                seq,
                folder,
                entry,
                path_text,
                target,
            } => {
                if seq != self.properties_seq
                    || self.link != Link::Up
                    || !folder.is_shown(&self.cwd, self.nav_epoch)
                {
                    return;
                }
                let details = menu::properties_with_target(
                    &entry,
                    &path_text,
                    Some(target.as_deref().map_err(|_| ())),
                );
                self.open_properties_dialog(details, cx);
            }
            Msg::EditStarted {
                id,
                epoch,
                remote_path,
                display_name,
                local_path,
                prod_confirmed,
                prod_period,
                result,
            } => match result {
                // The editor did not start: no edit session (nothing would save), so no
                // "Editing locally" bar. The copy is removed like any other failed start.
                Ok(dl) if dl.open_err.is_some() => {
                    let err = dl.open_err.unwrap_or_default();
                    let stale = epoch != self.edits.epoch();
                    self.edits.cancel_pending(&remote_path, id);
                    if let Some(dir) = local_path.parent() {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                    if !stale {
                        self.toast(
                            ToastLevel::Warning,
                            edit::editor_failed_message(&display_name, &err),
                            cx,
                        );
                    }
                }
                Ok(dl) => {
                    self.refresh_origin();
                    let activated = self.edits.activate(
                        id,
                        epoch,
                        remote_path,
                        display_name.clone(),
                        local_path,
                        dl.baseline,
                        dl.local_stamp,
                        dl.local_hash,
                    );
                    if activated {
                        if dialogs::edit_start_confirmation_holds(
                            prod_confirmed,
                            self.prod_lock.is_some(),
                            prod_period,
                            self.prod_period,
                        ) {
                            self.edits.mark_prod_confirmed(id);
                        }
                        self.start_edit_watch(cx);
                        self.toast(
                            ToastLevel::Info,
                            format!(
                                "Editing {display_name} locally. Save in your editor to upload."
                            ),
                            cx,
                        );
                        cx.notify();
                    }
                }
                Err(e) => {
                    let stale =
                        epoch != self.edits.epoch() || matches!(e, edit::EditStartError::Cancelled);
                    self.edits.cancel_pending(&remote_path, id);
                    if let Some(dir) = local_path.parent() {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                    if !stale {
                        self.toast(
                            ToastLevel::Warning,
                            format!("Could not edit {display_name}: {}", e.plain_message()),
                            cx,
                        );
                    }
                }
            },
            Msg::EditUploaded {
                id,
                epoch,
                stamp,
                hash,
                snapshot_path,
                result,
            } => {
                self.edits.finish_upload(id, epoch);
                let Some(session) = self.edits.find_by_id_mut(id) else {
                    let _ = std::fs::remove_file(&snapshot_path);
                    return;
                };
                if session.epoch != epoch {
                    let _ = std::fs::remove_file(&snapshot_path);
                    return;
                }
                let replaced_while_running = session.end_upload();
                let display_name = session.display_name.clone();
                let remote_path = session.remote_path.clone();
                let local_path = session.local_path.clone();
                let baseline = session.remote_baseline;
                {
                    let mut r =
                        FileRecord::new(FileOp::ExternalEdit, safe_text(remote_path.as_bytes()));
                    r.owner = self.flight_edit_owners.get(&id).copied().flatten();
                    r.error = match &result {
                        Ok(edit::EditUploadOutcome::Uploaded { .. }) => None,
                        Ok(edit::EditUploadOutcome::Conflict(_)) => {
                            Some("Not uploaded: the server file changed".into())
                        }
                        Err(e) => Some(plain_error(e)),
                    };
                    cx.emit(FilesEvent::Flight(Box::new(r)));
                }
                match result {
                    Ok(edit::EditUploadOutcome::Uploaded {
                        new_baseline,
                        warning,
                    }) => {
                        let _ = std::fs::remove_file(&snapshot_path);
                        if let Some(old_c) = session.conflict.take() {
                            let _ = std::fs::remove_file(&old_c.snapshot_path);
                        }
                        session.remote_baseline = new_baseline;
                        session.local_handled = Some(stamp);
                        session.local_seen = None;
                        session.local_hash = hash;
                        self.edits.mark_uploaded(id, stamp);
                        self.close_edit_conflict_dialog(id, cx);
                        match warning {
                            Some(w) => {
                                self.toast(ToastLevel::Warning, format!("{display_name}: {w}"), cx)
                            }
                            None => self.toast(
                                ToastLevel::Success,
                                format!("Uploaded {display_name}"),
                                cx,
                            ),
                        }
                        if remote_path.parent().as_ref() == Some(&self.cwd)
                            && self.listing.state != LoadState::Loading
                        {
                            self.refresh(cx);
                        }
                    }
                    Ok(edit::EditUploadOutcome::Conflict(kind)) => {
                        session.local_handled = Some(stamp);
                        session.local_seen = None;
                        session.local_now = Some(stamp);
                        session.unsent_reason = Some(edit::UnsentReason::Declined);
                        let msg = match &kind {
                            edit::RemoteConflict::Changed { .. } => format!(
                                "\"{display_name}\" changed on the server while you were editing it. Not uploaded so server changes are not lost."
                            ),
                            edit::RemoteConflict::Removed => format!(
                                "\"{display_name}\" was removed on the server while you were editing it. Not uploaded."
                            ),
                            edit::RemoteConflict::NotAFile => format!(
                                "\"{display_name}\" is no longer a regular file on the server. Not uploaded."
                            ),
                        };
                        let snapshot = match kind {
                            edit::RemoteConflict::Changed { size, mtime } => Some((size, mtime)),
                            edit::RemoteConflict::Removed => None,
                            edit::RemoteConflict::NotAFile => {
                                session.unsent_reason = Some(edit::UnsentReason::ServerChanged);
                                let _ = std::fs::remove_file(&snapshot_path);
                                if let Some(old_c) = session.conflict.take() {
                                    let _ = std::fs::remove_file(&old_c.snapshot_path);
                                }
                                self.close_edit_conflict_dialog(id, cx);
                                self.toast(ToastLevel::Warning, msg, cx);
                                cx.notify();
                                return;
                            }
                        };
                        if let Some(old_c) = session.conflict.replace(edit::ActiveConflict {
                            local_stamp: stamp,
                            local_hash: hash,
                            snapshot_path: snapshot_path.clone(),
                        }) && old_c.snapshot_path != snapshot_path
                        {
                            let _ = std::fs::remove_file(&old_c.snapshot_path);
                        }
                        self.toast(ToastLevel::Warning, msg.clone(), cx);
                        self.open_edit_conflict_dialog(
                            id,
                            epoch,
                            remote_path,
                            local_path,
                            snapshot_path,
                            baseline,
                            snapshot,
                            stamp,
                            hash,
                            format!("{msg} Overwrite the remote file with your local copy?"),
                            cx,
                        );
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&snapshot_path);
                        if let Some(old_c) = session.conflict.take() {
                            let _ = std::fs::remove_file(&old_c.snapshot_path);
                        }
                        // Mark this stamp handled so a failed upload does not auto-retry every
                        // 2 seconds in an infinite toast loop; saving again in the editor retries.
                        // An upload that began on a connection since replaced failed with it:
                        // leave the file unhandled so the new connection uploads it.
                        session.local_handled = if replaced_while_running {
                            session.uploaded
                        } else {
                            Some(stamp)
                        };
                        session.local_seen = None;
                        session.local_now = Some(stamp);
                        session.unsent_reason = Some(edit::UnsentReason::Failed);
                        // A cut connection leaves it open whether the server got this version.
                        session.upload_unknown = edit::upload_error_unsure(&e);
                        self.close_edit_conflict_dialog(id, cx);
                        self.toast(
                            ToastLevel::Warning,
                            format!("Upload of {display_name} failed: {}", plain_error(&e)),
                            cx,
                        );
                    }
                }
                cx.notify();
            }
            Msg::SyncOpsDone {
                id,
                local_root,
                remote_root,
                pending_specs,
                removed,
                mkdirs,
                failed,
                skipped_changed,
                first_error,
                cancelled,
                touched_local,
            } => {
                if self.sync_ops.as_ref().map(|s| s.id) != Some(id) {
                    return;
                }
                let flight_owner = self.sync_ops.take().and_then(|s| s.owner);
                if removed > 0 || failed > 0 {
                    let mut r = FileRecord::new(
                        FileOp::Delete,
                        format!(
                            "Compare & Sync: {removed} deleted under {}",
                            safe_text(remote_root.as_bytes())
                        ),
                    );
                    r.owner = flight_owner;
                    r.error = (failed > 0).then(|| {
                        first_error
                            .clone()
                            .unwrap_or_else(|| format!("{failed} failed"))
                    });
                    cx.emit(FilesEvent::Flight(Box::new(r)));
                }
                let had_transfers = !pending_specs.is_empty();
                if !cancelled && self.link == Link::Up && had_transfers {
                    self.enqueue_compare_specs(&local_root, pending_specs, cx);
                }
                if touched_local {
                    cx.emit(FilesEvent::LocalChanged(local_root));
                }
                if cancelled {
                    self.toast(
                        ToastLevel::Info,
                        format!(
                            "Directory sync cancelled ({removed} deleted, {mkdirs} folder{} created).",
                            plural(mkdirs as u64),
                        ),
                        cx,
                    );
                } else if failed > 0 {
                    let detail = first_error
                        .as_deref()
                        .map(|e| format!(" First problem: {e}"))
                        .unwrap_or_default();
                    self.toast(
                        ToastLevel::Warning,
                        format!(
                            "Sync completed with {failed} error{} ({removed} deleted, {mkdirs} folder{} created).{detail}",
                            plural(failed as u64),
                            plural(mkdirs as u64),
                        ),
                        cx,
                    );
                } else if !had_transfers && (removed > 0 || mkdirs > 0) {
                    self.toast(
                        ToastLevel::Info,
                        format!(
                            "Sync complete: {removed} item{} deleted, {mkdirs} folder{} created.",
                            plural(removed as u64),
                            plural(mkdirs as u64),
                        ),
                        cx,
                    );
                }
                if skipped_changed > 0 {
                    self.toast(
                        ToastLevel::Warning,
                        compare::changed_since_scan_text(skipped_changed),
                        cx,
                    );
                }
                if remote_root == self.cwd && self.listing.state != LoadState::Loading {
                    self.refresh(cx);
                }
                cx.notify();
            }
            Msg::PreviewLoaded {
                seq,
                attach_epoch,
                nav_epoch,
                content,
                stamp,
            } => {
                if self.preview.accept_result_stamped(
                    seq,
                    attach_epoch,
                    nav_epoch,
                    self.attach_epoch,
                    self.nav_epoch,
                    content,
                    stamp,
                ) {
                    if self.listing.state == LoadState::Done {
                        let listing = &self.listing;
                        self.preview.note_listing_row(&self.cwd, |raw| {
                            let e = listing.entry_by_raw(raw)?;
                            Some(preview_model::FileStamp {
                                size: e.size,
                                mtime: e.mtime,
                            })
                        });
                    }
                    cx.notify();
                }
            }
        }
    }

    fn list_finished(&mut self, cx: &mut Context<Self>) {
        self.list_task = None;
        if self.pending_cwd.as_ref().is_some_and(|p| *p != self.cwd) {
            self.enter_pending(cx);
        }
        self.pending_cwd = None;
        self.sel.prune(&self.listing);
        let listing = &self.listing;
        self.preview
            .close_if_missing_in_dir(&self.cwd, listing.capped, listing.stopped, |raw| {
                listing.contains_raw(raw)
            });
        self.preview.note_listing_row(&self.cwd, |raw| {
            let e = listing.entry_by_raw(raw)?;
            Some(preview_model::FileStamp {
                size: e.size,
                mtime: e.mtime,
            })
        });
        // For the end-to-end scripts: the text a name that is not plain is drawn as.
        if crate::stats::enabled() {
            for r in (0..self.listing.len()).take(2_000) {
                if let Some(e) = self.listing.at(r).filter(|e| e.altered) {
                    crate::stats::trace(&format!("files-name-drawn {}", e.shown()));
                }
            }
        }
        if let Some(n) = self.want_select.take()
            && let Some(row) = self.listing.row_of(&n)
        {
            self.sel.click(row, Mods::None, &self.listing);
            scroll_to(&self.scroll, row);
        }
        self.finish_restore(cx);
        if self.listing.capped {
            self.say(
                format!(
                    "Only the first {} entries are shown. This folder has more; they are not listed.",
                    model::MAX_LISTED
                ),
                true,
            );
        } else if self.listing.stopped {
            self.say(
                format!(
                    "Listing stopped: {} entries were read.",
                    self.listing.received
                ),
                false,
            );
        } else if self.listing.rejected > 0 {
            self.say(
                format!(
                    "{} name{} from the server could not be used and {} left out.",
                    self.listing.rejected,
                    plural(self.listing.rejected as u64),
                    if self.listing.rejected == 1 {
                        "was"
                    } else {
                        "were"
                    }
                ),
                true,
            );
        }
        cx.notify();
    }

    /// The pending folder became the current one.
    /// Empty the filter box (a new folder shows all of its names).
    fn clear_filter(&mut self, cx: &mut Context<Self>) {
        if !self.filter_field.read(cx).text().is_empty() {
            self.filter_field.update(cx, |f, cx| f.set_text("", cx));
        }
        self.listing.set_filter("");
    }

    fn enter_pending(&mut self, cx: &mut Context<Self>) {
        let moved = self.pending_cwd.as_ref().is_some_and(|p| *p != self.cwd);
        if let Some(p) = self.pending_cwd.clone() {
            self.cwd = p;
        }
        self.nav_epoch += 1;
        if moved {
            self.properties_seq = self.properties_seq.wrapping_add(1);
            self.preview.close();
            self.clear_filter(cx);
        }
        self.sel.clear();
        self.find.reset();
        self.status = None;
        self.reset_path_text(cx);
        cx.emit(FilesEvent::TitleChanged);
    }

    fn say(&mut self, text: String, error: bool) {
        self.status = Some((text, error));
    }

    // ------------------------------------------------------------ navigation

    /// Show the folder `path` (it is made canonical by the server first).
    pub fn go(&mut self, path: RemotePath, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        self.preview.close();
        if self.editing_path {
            self.editing_path = false;
            self.reset_path_text(cx);
        }
        self.start_list(path, true, cx);
    }

    // ------------------------------------------------------------ a terminal's place

    fn scroll_y(&self) -> f32 {
        f32::from(self.scroll.0.borrow().base_handle.offset().y)
    }

    fn set_scroll_y(&self, y: f32) {
        let h = self.scroll.0.borrow().base_handle.clone();
        let x = h.offset().x;
        h.set_offset(gpui::point(x, px(y)));
    }

    /// Where this browser is, to keep for the terminal it was showing (`files_place`). A place
    /// still being restored is that place as it was saved. While a navigation is under way it is
    /// where the user was going, with nothing selected (the selection and the filter are the old
    /// folder's). None before the first folder is known.
    pub fn place(&self, cx: &App) -> Option<Place> {
        if let Some(r) = &self.restoring
            && r.gn == self.listing.generation()
            && self.pending_cwd.is_some()
        {
            return Some(r.place.clone());
        }
        let target = self.pending_cwd.clone().unwrap_or_else(|| self.cwd.clone());
        if target.is_empty() {
            return None;
        }
        if target != self.cwd {
            return Some(Place {
                path: target,
                scroll_y: 0.0,
                sel: Selection::default(),
                filter: String::new(),
            });
        }
        Some(Place {
            path: target,
            scroll_y: self.scroll_y(),
            sel: self.sel.clone(),
            filter: self.filter_field.read(cx).text().to_string(),
        })
    }

    /// Forget what belonged to the terminal shown before: its selection, filter, a selection an
    /// operation wanted, a restore in flight; results of operations started before come back as a
    /// note instead of acting on this view (a new visit). The folder shown stays.
    fn leave_place(&mut self, cx: &mut Context<Self>) {
        // A path being typed ends here, as a click elsewhere ends it (the switch does not wait
        // for it: see `files_place::BrowserFacts::editing_path`).
        self.editing_path = false;
        self.reset_path_text(cx);
        self.restoring = None;
        self.want_select = None;
        self.nav_epoch += 1;
        self.properties_seq = self.properties_seq.wrapping_add(1);
        self.preview.close();
        self.sel.clear();
        self.find.reset();
        self.clear_filter(cx);
    }

    /// A terminal seen for the first time: the folder shown stays, nothing of the terminal
    /// before is carried over.
    pub fn fresh_place(&mut self, cx: &mut Context<Self>) {
        self.leave_place(cx);
        cx.notify();
    }

    /// Show a terminal's saved place: list its folder, then put back the selection (names no
    /// longer there are not selected), the filter and the scroll offset, each only if the user has
    /// not changed it while the listing came. Another navigation before the listing is complete
    /// drops the restore.
    pub fn restore_place(&mut self, place: Place, cx: &mut Context<Self>) {
        self.leave_place(cx);
        self.set_scroll_y(0.0);
        self.list_for_restore(place, false, None, cx);
        cx.notify();
    }

    /// Start the listing of a restore and remember what to put back when it is complete.
    fn list_for_restore(
        &mut self,
        place: Place,
        home_tried: bool,
        note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.go(place.path.clone(), cx);
        self.note_restore(place, home_tried, note);
    }

    /// The listing of `place.path` has just been started (if it could be): it is a restore.
    fn note_restore(&mut self, place: Place, home_tried: bool, note: Option<String>) {
        if self.pending_cwd.as_ref() == Some(&place.path) {
            self.restoring = Some(Restoring {
                gn: self.listing.generation(),
                place,
                home_tried,
                note,
            });
        }
    }

    /// The listing of a restore failed (the folder was removed, or is not readable now): go to
    /// its parent, from the root to the home folder once, saying why. True when it was a restore.
    fn restore_failed(&mut self, gn: u64, why: &str, cx: &mut Context<Self>) -> bool {
        let Some(r) = self.restoring.take_if(|r| r.gn == gn) else {
            return false;
        };
        let Some(next) =
            crate::files_place::restore_fallback(&r.place.path, self.home.as_ref(), r.home_tried)
        else {
            return false;
        };
        let home_tried = r.home_tried || self.home.as_ref() == Some(&next);
        let note = format!("{why} (showing {} instead)", path_text(next.as_bytes()));
        let place = Place {
            path: next,
            scroll_y: 0.0,
            sel: Selection::default(),
            filter: String::new(),
        };
        self.list_for_restore(place, home_tried, Some(note), cx);
        true
    }

    /// The listing of a restore is complete: put back what the user has not changed meanwhile.
    fn finish_restore(&mut self, cx: &mut Context<Self>) {
        let Some(r) = self.restoring.take() else {
            return;
        };
        if r.gn != self.listing.generation() {
            return;
        }
        if let Some(n) = r.note {
            self.say(n, true);
        }
        let p = r.place;
        if self.sel.is_empty() {
            self.sel = p.sel.restored_against(&self.listing);
        }
        if !p.filter.is_empty() && self.filter_field.read(cx).text().is_empty() {
            self.filter_field
                .update(cx, |f, cx| f.set_text(&p.filter, cx));
            self.listing.set_filter(&p.filter);
        }
        if self.scroll_y() == 0.0 {
            // gpui clamps an offset past the end of a shorter list.
            self.set_scroll_y(p.scroll_y);
        }
    }

    fn start_list(&mut self, path: RemotePath, keep: bool, cx: &mut Context<Self>) {
        self.restoring = None;
        let Some(client) = self.slot.get() else {
            self.say("Not connected.".into(), true);
            cx.notify();
            return;
        };
        let gn = self.listing.begin(keep);
        crate::stats::trace("files-list-start");
        self.pending_cwd = Some(path.clone());
        self.find.reset();
        let tx = self.tx.clone();
        self.list_task = runtime::spawn(list_task(client, path, gn, tx))
            .ok()
            .map(AbortOnDrop);
        cx.notify();
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.cwd.is_empty() {
            return;
        }
        let p = self.cwd.clone();
        self.start_list(p, true, cx);
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        if self.editing_path {
            self.editing_path = false;
            self.reset_path_text(cx);
            cx.notify();
        }
        if let Some(p) = self.cwd.parent() {
            self.go(p, cx);
        }
    }

    fn go_home(&mut self, cx: &mut Context<Self>) {
        if self.editing_path {
            self.editing_path = false;
            self.reset_path_text(cx);
            cx.notify();
        }
        match self.home.clone() {
            Some(h) => self.go(h, cx),
            None => self.say("The home folder is not known yet.".into(), true),
        }
    }

    fn stop_listing(&mut self, cx: &mut Context<Self>) {
        if self.listing.state != LoadState::Loading {
            return;
        }
        let gn = self.listing.generation();
        self.list_task = None;
        // A navigation or refresh that has shown nothing yet is simply given up; a live one keeps
        // its rows.
        if self.listing.is_buffered() && !self.listing.promote(gn) {
            self.listing.abandon();
            self.pending_cwd = None;
            self.say("Listing cancelled.".into(), false);
            self.reset_path_text(cx);
        } else if self.listing.stop(gn) {
            self.list_finished(cx);
        }
        cx.notify();
    }

    fn path_submitted(&mut self, cx: &mut Context<Self>) {
        let text = self.path_field.read(cx).text().trim().to_string();
        self.focus_list_soon(cx);
        if text.is_empty() || text == path_text(self.cwd.as_bytes()) {
            self.refresh(cx);
            return;
        }
        let target = if let Some(rest) = text.strip_prefix("~/") {
            self.home.as_ref().map(|h| h.join(rest.as_bytes()))
        } else if text == "~" {
            self.home.clone()
        } else if text.starts_with('/') {
            Some(RemotePath::from(text))
        } else {
            Some(self.cwd.join(text.as_bytes()))
        };
        match target {
            Some(t) => self.go(t, cx),
            None => self.say("The home folder is not known yet.".into(), true),
        }
    }

    fn ensure_path_blur(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wid = window.window_handle().window_id();
        if self._path_blur.as_ref().is_some_and(|(id, _)| *id == wid) {
            return;
        }
        let handle = self.path_field.read(cx).focus_handle(cx);
        let sub = cx.on_blur(&handle, window, |this, _window, cx| {
            if this.editing_path {
                this.editing_path = false;
                this.reset_path_text(cx);
                cx.notify();
            }
        });
        self._path_blur = Some((wid, sub));
    }

    fn reset_path_text(&mut self, cx: &mut Context<Self>) {
        let t = path_text(self.cwd.as_bytes());
        self.path_field.update(cx, |f, cx| f.set_text(&t, cx));
    }

    fn focus_list_soon(&mut self, cx: &mut Context<Self>) {
        self.refocus = true;
        cx.notify();
    }

    // ------------------------------------------------------------ selection and keys

    /// A click on the entry named `name`, the one that was drawn where the user clicked: the row
    /// number may have changed since (a re-sort, a refresh), the entry is what was meant.
    fn row_clicked(&mut self, name: &[u8], mods: Mods, count: usize, cx: &mut Context<Self>) {
        let Some(row) = self.listing.row_of(name) else {
            return;
        };
        self.sel.click(row, mods, &self.listing);
        self.find.reset();
        if count >= 2 && mods == Mods::None {
            self.open_row(row, cx);
        }
        cx.notify();
    }

    fn open_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(e) = self.listing.at(row).cloned() else {
            return;
        };
        let path = self.cwd.join(&e.raw);
        match e.kind {
            FileType::Dir => self.go(path, cx),
            FileType::Symlink => {
                let Some(c) = self.slot.get() else { return };
                let tx = self.tx.clone();
                let name = e.raw.to_vec();
                let folder = self.here();
                let _ = runtime::spawn(async move {
                    let result = c.stat(&path).await.map(|a| a.is_dir());
                    let _ = tx.unbounded_send(Msg::LinkTarget {
                        folder,
                        name,
                        path,
                        result,
                    });
                });
            }
            _ => self.say(
                "Files are not opened here. Select the file and use Download.".into(),
                false,
            ),
        }
    }

    fn move_cursor(&mut self, to: usize, extend: bool, cx: &mut Context<Self>) {
        self.sel.move_to(to, extend, &self.listing);
        scroll_to(&self.scroll, to);
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keys typed in the path bar bubble up to here: they are the bar's, not the list's (and
        // stopping them would keep the typed text from reaching the bar).
        if !self.focus.is_focused(window) {
            return;
        }
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        if !m.platform {
            match ks.key.as_str() {
                "d" if m.control && !m.alt && !m.shift => {
                    self.download_selected(cx);
                    cx.stop_propagation();
                    return;
                }
                "u" if m.control && !m.alt && !m.shift => {
                    self.upload_files_picker(cx);
                    cx.stop_propagation();
                    return;
                }
                k if preview::space_toggles_preview(
                    k,
                    self.find.is_active(Instant::now()),
                    m.control,
                    m.alt,
                    m.platform,
                    m.shift,
                ) =>
                {
                    self.toggle_preview(cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        // Ctrl+Shift+F opens recursive Pure-SFTP Remote Search.
        if (m.control || m.platform)
            && m.shift
            && !m.alt
            && ev.keystroke.key.eq_ignore_ascii_case("f")
        {
            self.open_search_dialog(cx);
            cx.stop_propagation();
            return;
        }
        let len = self.listing.len();
        let cur = self.sel.cursor_row(&self.listing);
        match rows::classify_list_key(ev, cur, len, 10) {
            rows::ListKeyAction::Move { to, extend } => {
                self.find.reset();
                self.move_cursor(to, extend, cx);
            }
            rows::ListKeyAction::Consume => {}
            rows::ListKeyAction::Open => {
                if let Some(c) = self.sel.target_row(&self.listing, None) {
                    self.open_row(c, cx);
                }
            }
            rows::ListKeyAction::GoUp => self.go_up(cx),
            rows::ListKeyAction::Refresh => self.refresh(cx),
            rows::ListKeyAction::Rename => self.rename_prompt(cx),
            rows::ListKeyAction::NewFolder => self.new_folder_prompt(cx),
            rows::ListKeyAction::Delete => self.delete_prompt(cx),
            rows::ListKeyAction::SelectAll => {
                self.sel.select_all(&self.listing);
                cx.notify();
            }
            rows::ListKeyAction::FocusFilter => self.bar(BarAction::Filter, window, cx),
            rows::ListKeyAction::EditPath => self.bar(BarAction::EditPath, window, cx),
            rows::ListKeyAction::Escape => {
                match preview::resolve_escape_action(
                    self.listing.state == LoadState::Loading,
                    self.delete.is_some(),
                    self.preview.is_open(),
                    self.sel.visible_count(&self.listing) > 0
                        || self.find.is_active(Instant::now()),
                ) {
                    preview::EscapeAction::StopListing => self.stop_listing(cx),
                    preview::EscapeAction::CancelDelete => self.cancel_delete(cx),
                    preview::EscapeAction::ClosePreview => self.close_preview(cx),
                    preview::EscapeAction::ClearSelectionOrFind => {
                        self.sel.clear();
                        self.find.reset();
                        cx.notify();
                    }
                    preview::EscapeAction::Leave => cx.emit(FilesEvent::Leave),
                }
            }
            rows::ListKeyAction::TypeFind(c) => {
                self.find.push(c, Instant::now());
                let l = &self.listing;
                if let Some(r) = self.find.find(cur, len, |r| l.at(r).map(FileEntry::fold)) {
                    self.move_cursor(r, false, cx);
                }
            }
            rows::ListKeyAction::Unhandled => return,
        }
        cx.stop_propagation();
    }

    // ------------------------------------------------------------ operations

    fn toast(&mut self, level: ToastLevel, text: String, cx: &mut Context<Self>) {
        cx.emit(FilesEvent::App(AppRequest::Toast(level, text)));
    }

    fn prompt(&mut self, spec: PromptSpec, cx: &mut Context<Self>) {
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Prompt(spec))));
    }

    fn new_folder_prompt(&mut self, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        let this = cx.weak_entity();
        let folder = self.here();
        self.prompt(
            PromptSpec {
                title: "New folder".into(),
                label: "Name of the new folder:".into(),
                initial: String::new(),
                allow_empty: false,
                shown: None,
                confirm_label: "Create".into(),
                then: Rc::new(move |name, _w, cx| {
                    let folder = folder.clone();
                    let _ = this.update(cx, |v, cx| v.make_folder(folder, name, cx));
                }),
            },
            cx,
        );
    }

    /// `folder` is where the question was asked: the answer may come after the user went somewhere
    /// else, and must not act on a same-named item there.
    fn make_folder(&mut self, folder: OpFolder, name: String, cx: &mut Context<Self>) {
        let name = name.trim().to_string();
        if let Err(why) = check_new_name(&name) {
            self.toast(ToastLevel::Warning, why.into(), cx);
            return;
        }
        let path = folder.dir.join(name.as_bytes());
        self.run_op(
            folder,
            "Create folder",
            Some(name.into_bytes()),
            None,
            cx,
            move |c| async move { c.mkdir(path, None).await },
        );
    }

    fn rename_prompt(&mut self, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        let entries = self.sel.entries_in_order(&self.listing);
        let [e] = entries.as_slice() else {
            self.toast(ToastLevel::Info, "Select one item to rename.".into(), cx);
            return;
        };
        // A name that is not drawn as it is cannot be edited as text without changing it.
        let (initial, label) = if e.altered {
            (
                String::new(),
                format!(
                    "\"{}\" has unusual characters, so it cannot be edited. New name:",
                    e.shown()
                ),
            )
        } else {
            (e.shown().to_string(), "New name:".to_string())
        };
        let this = cx.weak_entity();
        let from = e.raw.to_vec();
        let folder = self.here();
        self.prompt(
            PromptSpec {
                title: "Rename".into(),
                label,
                initial,
                allow_empty: false,
                shown: None,
                confirm_label: "Rename".into(),
                then: Rc::new(move |name, _w, cx| {
                    let (from, folder) = (from.clone(), folder.clone());
                    let _ = this.update(cx, |v, cx| v.rename_to(folder, from, name, cx));
                }),
            },
            cx,
        );
    }

    fn rename_to(&mut self, folder: OpFolder, from: Vec<u8>, to: String, cx: &mut Context<Self>) {
        let to = to.trim().to_string();
        if let Err(why) = check_new_name(&to) {
            self.toast(ToastLevel::Warning, why.into(), cx);
            return;
        }
        // The item may have vanished since the dialog opened: the server says so.
        let (a, b) = (folder.dir.join(&from), folder.dir.join(to.as_bytes()));
        let old_path = a.clone();
        let mut record = FileRecord::new(FileOp::Rename, safe_text(a.as_bytes()));
        record.target = Some(safe_text(b.as_bytes()));
        record.owner = self.flight_owner;
        let item = Arc::new(std::sync::OnceLock::new());
        record.undo = self.flight_identity().map(|stamp| UndoRecord {
            stamp,
            hook: UndoHook::Rename {
                from: a.clone(),
                to: b.clone(),
                item: item.clone(),
            },
        });
        self.run_op_recorded(
            folder,
            "Rename",
            Some(to.into_bytes()),
            Some(old_path),
            Some(Box::new(record)),
            cx,
            move |c| flight_undo::rename_and_stamp(c, a, b, item),
        );
    }

    fn run_op<Fut>(
        &mut self,
        folder: OpFolder,
        what: &'static str,
        select: Option<Vec<u8>>,
        affected_path: Option<RemotePath>,
        cx: &mut Context<Self>,
        f: impl FnOnce(SftpClient) -> Fut + Send + 'static,
    ) where
        Fut: std::future::Future<Output = Result<(), SftpError>> + Send + 'static,
    {
        self.run_op_recorded(folder, what, select, affected_path, None, cx, f)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_op_recorded<Fut>(
        &mut self,
        folder: OpFolder,
        what: &'static str,
        select: Option<Vec<u8>>,
        affected_path: Option<RemotePath>,
        record: Option<Box<FileRecord>>,
        cx: &mut Context<Self>,
        f: impl FnOnce(SftpClient) -> Fut + Send + 'static,
    ) where
        Fut: std::future::Future<Output = Result<(), SftpError>> + Send + 'static,
    {
        let Some(c) = self.slot.get() else {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        };
        let tx = self.tx.clone();
        let _ = runtime::spawn(async move {
            let result = f(c).await;
            let _ = tx.unbounded_send(Msg::OpDone {
                folder,
                what,
                result,
                select,
                affected_path,
                record,
            });
        });
    }

    /// Update SFTP Prod-Lock state (synced by `Root::sync_files_prod_locks`).
    pub fn set_prod_lock(&mut self, lock: Option<ProdLockInfo>, cx: &mut Context<Self>) {
        if self.prod_lock != lock {
            let was = self.prod_lock.is_some();
            self.prod_lock = lock;
            let locked = self.prod_lock.is_some();
            if locked && !was {
                self.abort_flight_undos();
                if let Some(connection) = self.origin_connection.as_deref() {
                    flight_undo::RunningUndos::stop_connection(connection, cx);
                }
            }
            for (d, _) in self.edit_conflict_dialogs.values() {
                d.update(cx, |d, cx| d.set_prod_lock(locked, cx));
            }
            if let Some((d, _)) = &self.symlink_dialog {
                d.update(cx, |d, cx| d.set_prod_lock(locked, cx));
            }
            if let Some((d, _)) = &self.inline_edit_dialog {
                d.update(cx, |d, cx| d.set_prod_lock(locked, cx));
            }
            if locked && let Some(tok) = self.archive_cancel.take() {
                tok.cancel();
            }
            if !locked {
                // An answer to a question of this period cannot confirm a later one.
                self.prod_period = self.prod_period.wrapping_add(1);
                self.edits.release_prod_holds();
            }
            cx.notify();
        }
    }

    fn delete_prompt(&mut self, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        // What the user is shown is what is deleted: the names with the kind they have now.
        let items: Vec<(Vec<u8>, FileType)> = self
            .sel
            .entries_in_order(&self.listing)
            .into_iter()
            .map(|e| (e.raw.to_vec(), e.kind))
            .collect();
        if items.is_empty() {
            self.toast(ToastLevel::Info, "Select what to delete first.".into(), cx);
            return;
        }
        if self.delete.is_some() {
            self.toast(ToastLevel::Info, "A delete is already running.".into(), cx);
            return;
        }
        let n = items.len();
        let mut details: Vec<crate::binding_trust::DetailLine> = items
            .iter()
            .take(8)
            .map(|(raw, kind)| crate::binding_trust::DetailLine {
                label: kind_label(*kind).into(),
                text: safe_text(raw),
                danger: *kind == FileType::Dir,
            })
            .collect();
        if n > 8 {
            details.push(crate::binding_trust::DetailLine {
                label: String::new(),
                text: format!("and {} more", n - 8),
                danger: false,
            });
        }
        let this = cx.weak_entity();
        let folder = self.here();
        let prod_locked = self.prod_lock.is_some();
        let title = if prod_locked {
            format!("PROD LOCK: Delete {n} item{}?", plural(n as u64))
        } else {
            format!("Delete {n} item{}?", plural(n as u64))
        };
        let host = crate::ui::display::display_text(&self.host, 80);
        let message = if prod_locked {
            format!(
                "Production host — delete {n} item{} from {} on {host}? This cannot be undone. Folders are deleted with everything inside them.",
                plural(n as u64),
                path_text(folder.dir.as_bytes()),
            )
        } else {
            format!(
                "Delete {n} item{} from {} on {host}? This cannot be undone. Folders are deleted with everything inside them.",
                plural(n as u64),
                path_text(folder.dir.as_bytes()),
            )
        };
        let spec = dialogs::delete_confirm_spec(
            title,
            message,
            n,
            prod_locked,
            details,
            Rc::new(move |_w, cx| {
                let (items, folder) = (items.clone(), folder.clone());
                let _ = this.update(cx, |v, cx| v.start_delete(folder, items, prod_locked, cx));
            }),
        );
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))));
    }

    /// Delete what was confirmed: each item is removed only if it still is the kind that was shown.
    fn start_delete(
        &mut self,
        folder: OpFolder,
        items: Vec<(Vec<u8>, FileType)>,
        confirmed_for_prod: bool,
        cx: &mut Context<Self>,
    ) {
        if dialogs::prod_lock_mid_dialog_aborted(confirmed_for_prod, self.prod_lock.is_some()) {
            self.toast(
                ToastLevel::Warning,
                "Production lock became active; retry the action.".into(),
                cx,
            );
            return;
        }
        let Some(client) = self.slot.get() else {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        };
        self.delete_seq += 1;
        let id = self.delete_seq;
        let counts = Arc::new(ops::DeleteCounts::default());
        let n = items.len();
        let paths: Vec<(RemotePath, FileType)> = items
            .iter()
            .map(|(name, kind)| (folder.dir.join(name), *kind))
            .collect();
        let run_paths: Vec<RemotePath> = paths.iter().map(|(p, _)| p.clone()).collect();
        let (c2, tx) = (counts.clone(), self.tx.clone());
        let task = runtime::spawn(async move {
            let mut result = Ok(());
            for (p, kind) in paths {
                // A failure of one item is counted and the next goes on; only a lost connection or
                // a bound ends the run.
                if let Err(e) = ops::delete_tree(&client, p, kind, c2.clone()).await {
                    result = Err(e);
                    break;
                }
            }
            let _ = tx.unbounded_send(Msg::DeleteDone { id, result });
        });
        match task {
            Ok(h) => {
                self.delete = Some(DeleteRun {
                    id,
                    owner: self.flight_owner,
                    folder,
                    paths: run_paths,
                    counts,
                    label: format!("{n} item{}", plural(n as u64)),
                    _task: AbortOnDrop(h),
                });
                self.tick_while_deleting(cx);
            }
            Err(_) => self.toast(ToastLevel::Error, "Could not start the delete.".into(), cx),
        }
        cx.notify();
    }

    /// While a delete runs the count on screen is read from its counters a few times a second.
    fn tick_while_deleting(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let alive = this.update(cx, |v, cx| {
                    cx.notify();
                    v.delete.is_some()
                });
                if !alive.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    fn cancel_delete(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = self.delete.take() {
            let (removed, failed) = (run.counts.removed(), run.counts.failed());
            self.say(
                format!(
                    "Delete cancelled after {} were removed{}.",
                    ops::entries(removed),
                    if failed > 0 {
                        format!(" ({failed} could not be)")
                    } else {
                        String::new()
                    }
                ),
                false,
            );
            // Dropping the run aborts its task: no further request is sent.
            let here = run.folder.is_shown(&self.cwd, self.nav_epoch);
            drop(run);
            if here {
                self.sel.clear();
                let p = self.cwd.clone();
                self.start_list(p, true, cx);
            }
        }
    }

    fn copy_path(&mut self, cx: &mut Context<Self>) {
        let entries = self.sel.entries_in_order(&self.listing);
        let text: Vec<(String, bool)> = if entries.is_empty() {
            vec![copyable_path(self.cwd.as_bytes())]
        } else {
            entries
                .into_iter()
                .map(|e| copyable_path(self.cwd.join(&e.raw).as_bytes()))
                .collect()
        };
        let exact = text.iter().all(|(_, e)| *e);
        let joined = text
            .into_iter()
            .map(|(t, _)| t)
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(joined));
        self.toast(
            if exact { ToastLevel::Info } else { ToastLevel::Warning },
            if exact {
                "Path copied.".into()
            } else {
                "Copied, but a name has unusual characters: they are copied as visible marks, not as the real bytes.".into()
            },
            cx,
        );
    }

    // ------------------------------------------------------------ row menu

    /// A right click on the entry named `name`: a row outside the selection becomes the
    /// selection, then the window opens the menu.
    fn row_menu(&mut self, name: &[u8], at: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        let Some(row) = self.listing.row_of(name) else {
            return;
        };
        if !self.sel.is_selected(name) {
            self.sel.click(row, Mods::None, &self.listing);
        } else {
            self.sel.set_cursor(name);
        }
        let target = name.to_vec();
        let kind = self.listing.at(row).map_or(FileType::Unknown, |e| e.kind);
        let picked = self.sel.visible_count(&self.listing);
        let items =
            menu::remote_items_for_name(kind, name, picked, self.link == Link::Up, !self.private);
        let me = cx.weak_entity();
        cx.emit(FilesEvent::Menu(menu::MenuRequest {
            items,
            at,
            choose: Rc::new(move |id, cx| {
                let id = id.to_string();
                let target = target.clone();
                let _ = me.update(cx, |v, cx| v.menu_chosen(&id, Some(target), cx));
            }),
        }));
        cx.notify();
    }

    fn menu_chosen(&mut self, id: &str, target: Option<Vec<u8>>, cx: &mut Context<Self>) {
        use menu::Choice;
        match Choice::parse(id) {
            Some(Choice::Open) => {
                if let Some(row) = self.sel.target_row(&self.listing, target.as_deref()) {
                    self.open_row(row, cx);
                }
            }
            Some(Choice::Preview) => self.start_preview_target(target.as_deref(), cx),
            Some(Choice::QuickEdit) => self.start_inline_edit_target(target.as_deref(), cx),
            Some(Choice::Edit) => self.start_edit_target(target.as_deref(), cx),
            Some(Choice::Download) => self.download_selected(cx),
            Some(Choice::CopyToServer) => self.request_copy_to_server(None, cx),
            Some(Choice::CompressTarGz) => self.compress_selected_prompt(cx),
            Some(Choice::ExtractArchive) => self.extract_archive_prompt(target.as_deref(), cx),
            Some(Choice::Permissions) => self.show_chmod_target(target.as_deref(), cx),
            Some(Choice::CreateSymlink) => self.show_symlink_for_target(target.as_deref(), cx),
            Some(Choice::Rename) => self.rename_prompt(cx),
            Some(Choice::Delete) => self.delete_prompt(cx),
            Some(Choice::CopyPath) => self.copy_path(cx),
            Some(Choice::Properties) => self.show_properties_target(target.as_deref(), cx),
            None => {}
        }
        // Back to the list: the keyboard goes on from there.
        self.focus_list_soon(cx);
    }

    /// Unique runtime identity of this `FilesView` (used to distinguish source vs destination
    /// during remote-to-remote copies and drags).
    pub fn owner_id(&self) -> u64 {
        self.view_owner_id
    }

    /// Whether SFTP Prod-Lock is currently active on this file browser.
    pub fn is_prod_locked(&self) -> bool {
        self.prod_lock.is_some()
    }

    /// Current live SFTP client if connected and open.
    pub fn current_client(&self) -> Option<SftpClient> {
        if self.link != Link::Up {
            return None;
        }
        self.slot.get()
    }

    /// Build a [`server_copy::RemoteCopyTarget`] descriptor for this view when connected.
    pub fn copy_target_info(
        &self,
        weak: gpui::WeakEntity<Self>,
    ) -> Option<server_copy::RemoteCopyTarget> {
        let client = self.current_client()?;
        let label = self
            .origin_bookmark
            .clone()
            .or_else(|| self.origin_connection.clone())
            .unwrap_or_else(|| self.host.clone());
        Some(server_copy::RemoteCopyTarget {
            owner_id: self.view_owner_id,
            label,
            cwd: self.cwd.clone(),
            client,
            prod_lock: self.prod_lock.is_some(),
            view: weak,
        })
    }

    /// Request copying selected remote entries directly to another connected server.
    fn request_copy_to_server(
        &mut self,
        preferred_target: Option<(u64, RemotePath)>,
        cx: &mut Context<Self>,
    ) {
        let Some(src_client) = self.current_client() else {
            self.toast(
                ToastLevel::Warning,
                "Not connected to the remote server.".into(),
                cx,
            );
            return;
        };
        let items: Vec<(Vec<u8>, FileType)> = self
            .sel
            .entries_in_order(&self.listing)
            .into_iter()
            .map(|e| (e.raw.to_vec(), e.kind))
            .collect();
        if items.is_empty() {
            self.toast(ToastLevel::Info, "Select items to copy first.".into(), cx);
            return;
        }
        let src_label = self
            .origin_bookmark
            .clone()
            .or_else(|| self.origin_connection.clone())
            .unwrap_or_else(|| self.host.clone());
        cx.emit(FilesEvent::CopyToServer(CopyToServerRequest {
            items,
            from_dir: self.cwd.clone(),
            src_client,
            src_label,
            src_owner: self.view_owner_id,
            preferred_target,
        }));
    }

    /// Open the Pure-SFTP Remote Search modal rooted at the current remote folder.
    pub fn open_search_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.current_client() else {
            self.toast(
                ToastLevel::Warning,
                "Connect to the server before searching.".into(),
                cx,
            );
            return;
        };
        if self.cwd.is_empty() {
            return;
        }
        self.close_search_dialog(cx);
        let root = self.cwd.clone();
        let dialog = cx.new(|cx| search::RemoteSearchDialog::new(root, client, cx));
        let sub = cx.subscribe(&dialog, |this, d, ev: &search::RemoteSearchEvent, cx| {
            let eid = d.entity_id();
            this.search_dialog = None;
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(eid)));
            if let search::RemoteSearchEvent::Select { parent, name } = ev {
                this.want_select = Some(name.clone());
                if this.cwd == *parent {
                    if let Some(row) = this.listing.row_of(name) {
                        this.sel.click(row, Mods::None, &this.listing);
                        scroll_to(&this.scroll, row);
                    }
                    cx.notify();
                } else {
                    this.go(parent.clone(), cx);
                }
            }
            this.focus_list_soon(cx);
        });
        let focus = dialog.read(cx).focus_handle(cx);
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Custom {
            view: dialog.clone().into(),
            focus,
        })));
        self.search_dialog = Some((dialog, sub));
    }

    fn close_search_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some((d, _)) = self.search_dialog.take() {
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(d.entity_id())));
        }
    }

    fn close_inline_edit_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some((d, _)) = self.inline_edit_dialog.take() {
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(d.entity_id())));
        }
    }

    /// Open a regular remote file (`<= 512 KiB`, valid UTF-8, no NUL bytes) in NekoTerm's
    /// built-in in-memory editor. Works in Private tabs and registers a `SharedRegistry` claim.
    fn start_inline_edit_target(&mut self, target: Option<&[u8]>, cx: &mut Context<Self>) {
        let Some(row) = self.sel.target_row(&self.listing, target) else {
            return;
        };
        let Some(entry) = self.listing.at(row).cloned() else {
            return;
        };
        if entry.kind != FileType::File {
            self.toast(
                ToastLevel::Info,
                "Only regular files can be edited in NekoTerm.".into(),
                cx,
            );
            return;
        }
        let path = self.cwd.join(&entry.raw);
        self.open_inline_edit_path(path, entry.size, cx);
    }

    fn start_inline_edit_previewed(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.preview.active() else {
            return;
        };
        if active.entry_kind != FileType::File {
            return;
        }
        let path = active.path.clone();
        self.open_inline_edit_path(path, None, cx);
    }

    fn open_inline_edit_path(
        &mut self,
        path: RemotePath,
        known_size: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.current_client() else {
            self.toast(
                ToastLevel::Warning,
                "Connect to the server before editing.".into(),
                cx,
            );
            return;
        };
        if let Some(sz) = known_size
            && sz > inline_edit::MAX_INLINE_EDIT_BYTES
        {
            self.toast(
                ToastLevel::Warning,
                format!(
                    "File is larger than {} (built-in editor limit). Use Edit in local editor instead.",
                    format_size(inline_edit::MAX_INLINE_EDIT_BYTES)
                ),
                cx,
            );
            return;
        }
        let reg = cx
            .try_global::<registry::SharedRegistry>()
            .cloned()
            .unwrap_or_default();
        let owner = registry::next_owner();
        let server =
            registry::server_key(self.origin_connection.as_deref().unwrap_or(""), &self.host);
        let holder = self
            .origin_bookmark
            .clone()
            .unwrap_or_else(|| self.host.clone());
        let file_label = safe_text(path.as_bytes());
        if let Err(existing_holder) = reg.with(|r| r.claim(owner, &server, &path, &holder)) {
            self.toast(
                ToastLevel::Warning,
                registry::already_editing_text(&file_label, &existing_holder),
                cx,
            );
            return;
        }

        // RAII guard: releases the `SharedRegistry` claim automatically on any early return,
        // error, or `FilesView` drop while the remote file is loading, and is disarmed only when
        // ownership transfers into `InlineEditDialog`.
        struct ClaimGuard {
            reg: registry::SharedRegistry,
            owner: registry::OwnerId,
            path: RemotePath,
            armed: bool,
        }
        impl Drop for ClaimGuard {
            fn drop(&mut self) {
                if self.armed {
                    self.reg.with(|r| r.release(self.owner, &self.path));
                }
            }
        }
        let mut guard = ClaimGuard {
            reg: reg.clone(),
            owner,
            path: path.clone(),
            armed: true,
        };

        let mono_family = cx
            .try_global::<crate::app::SettingsGlobal>()
            .map(|s| s.0.font_family.clone())
            .unwrap_or_default();
        let prod_lock = self.prod_lock.is_some();
        let attach_epoch = self.attach_epoch;
        // The connection the editor reads and writes: an undo of its save goes only there.
        let stamp = self.flight_identity();
        let owner_pane = self.flight_owner;
        let path_bg = path.clone();
        let client_bg = client.clone();

        let Ok(job) = runtime::spawn(async move {
            let attrs = client_bg
                .lstat(path_bg.clone())
                .await
                .map_err(|e| format!("Could not stat file: {e}"))?;
            if attrs.file_type() != FileType::File {
                return Err("Only regular files can be edited in NekoTerm.".to_string());
            }
            if let Some(sz) = attrs.size
                && sz > inline_edit::MAX_INLINE_EDIT_BYTES
            {
                return Err(format!(
                    "File is larger than {} (built-in editor limit).",
                    format_size(inline_edit::MAX_INLINE_EDIT_BYTES)
                ));
            }
            let bytes = inline_edit::read_remote_inline_file(&client_bg, &path_bg)
                .await
                .map_err(|e| format!("Could not read remote file: {e}"))?;
            let text = inline_edit::validate_inline_bytes(&bytes)?;
            let baseline = inline_edit::InlineBaseline {
                size: bytes.len() as u64,
                mtime: attrs.mtime.map(u64::from),
                sha256: inline_edit::sha256_bytes(&bytes),
            };
            Ok::<(String, inline_edit::InlineBaseline), String>((text, baseline))
        }) else {
            drop(guard);
            self.toast(
                ToastLevel::Error,
                "Background SSH runtime is unavailable.".into(),
                cx,
            );
            return;
        };

        cx.spawn(async move |this, cx| {
            let res = cx.background_spawn(job).await;
            let _ = this.update(cx, |v, cx| {
                if v.attach_epoch != attach_epoch {
                    return;
                }
                match res {
                    Ok(Ok((text, baseline))) => {
                        v.close_inline_edit_dialog(cx);
                        // Transfer claim ownership to `InlineEditDialog` (which releases on Drop).
                        guard.armed = false;
                        let dialog = cx.new(|cx| {
                            inline_edit::InlineEditDialog::new(
                                path.clone(),
                                text,
                                baseline,
                                client,
                                reg.clone(),
                                owner,
                                prod_lock || v.prod_lock.is_some(),
                                mono_family,
                                cx,
                            )
                        });
                        let sub = cx.subscribe(
                            &dialog,
                            move |this, d, ev: &inline_edit::InlineEditEvent, cx| match ev {
                                inline_edit::InlineEditEvent::Saved { path, bytes, prior } => {
                                    let mut r = FileRecord::new(
                                        FileOp::InlineEdit,
                                        safe_text(path.as_bytes()),
                                    );
                                    r.bytes = Some(*bytes);
                                    r.owner = owner_pane;
                                    r.undo = stamp.clone().zip(prior.clone()).map(|(stamp, p)| {
                                        UndoRecord {
                                            stamp,
                                            hook: UndoHook::Edit {
                                                path: path.clone(),
                                                prior: p.prior,
                                                post_sha256: p.post_sha256,
                                                post_size: p.post_size,
                                            },
                                        }
                                    });
                                    cx.emit(FilesEvent::Flight(Box::new(r)));
                                    this.refresh(cx);
                                }
                                inline_edit::InlineEditEvent::Closed => {
                                    let eid = d.entity_id();
                                    this.inline_edit_dialog = None;
                                    cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(eid)));
                                    this.focus_list_soon(cx);
                                }
                            },
                        );
                        let focus = dialog.read(cx).focus_handle(cx);
                        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Custom {
                            view: dialog.clone().into(),
                            focus,
                        })));
                        v.inline_edit_dialog = Some((dialog, sub));
                    }
                    Ok(Err(msg)) => {
                        v.toast(ToastLevel::Warning, msg, cx);
                    }
                    Err(_) => {
                        v.toast(ToastLevel::Error, "Could not load remote file.".into(), cx);
                    }
                }
            });
            drop(guard);
        })
        .detach();
    }

    /// Prompt for a `.tar.gz` filename and compress the selected entries on the remote server
    /// (gated by Prod-Lock confirmation when `self.prod_lock.is_some()`).
    fn compress_selected_prompt(&mut self, cx: &mut Context<Self>) {
        if self.current_client().is_none() {
            return;
        }
        let names: Vec<Vec<u8>> = self
            .sel
            .entries_in_order(&self.listing)
            .into_iter()
            .map(|e| e.raw.to_vec())
            .collect();
        if names.is_empty() {
            self.toast(
                ToastLevel::Info,
                "Select files or folders to compress.".into(),
                cx,
            );
            return;
        }
        let default_name = if names.len() == 1 {
            format!("{}.tar.gz", safe_text(&names[0]))
        } else {
            "archive.tar.gz".to_string()
        };
        let folder = self.cwd.clone();
        let prod_locked = self.prod_lock.is_some();
        let me = cx.weak_entity();
        self.prompt(
            PromptSpec {
                title: if prod_locked {
                    "PROD LOCK: Compress to .tar.gz".into()
                } else {
                    "Compress to .tar.gz".into()
                },
                label: if prod_locked {
                    "Archive filename (creates a new file on Production):".into()
                } else {
                    "Archive filename:".into()
                },
                initial: default_name,
                allow_empty: false,
                shown: None,
                confirm_label: "Compress".into(),
                then: Rc::new(move |val, _w, cx| {
                    let archive_name = val.trim().to_string();
                    let folder = folder.clone();
                    let names = names.clone();
                    let _ = me.update(cx, |v, cx| {
                        let now_prod = prod_locked || v.prod_lock.is_some();
                        if now_prod {
                            v.confirm_compress_prod(folder, names, archive_name, cx);
                        } else {
                            v.run_compress_tar_gz(folder, names, archive_name, false, cx);
                        }
                    });
                }),
            },
            cx,
        );
    }

    /// Explicit Production confirmation (`danger: true`, `quiet_period: true`, default Cancel)
    /// before writing a `.tar.gz` archive on a Production host.
    fn confirm_compress_prod(
        &mut self,
        folder: RemotePath,
        names: Vec<Vec<u8>>,
        archive_name: String,
        cx: &mut Context<Self>,
    ) {
        if let Err(why) = check_new_name(&archive_name) {
            self.toast(ToastLevel::Warning, why.into(), cx);
            return;
        }
        let lower = archive_name.to_ascii_lowercase();
        if !(lower.ends_with(".tar.gz") || lower.ends_with(".tgz")) {
            self.toast(
                ToastLevel::Warning,
                "Archive name must end with .tar.gz or .tgz.".into(),
                cx,
            );
            return;
        }
        let me = cx.weak_entity();
        let spec = ConfirmSpec {
            title: "PROD LOCK: Create archive on Production?".into(),
            message: format!(
                "Create \"{}\" in {} on a Production host?",
                safe_text(archive_name.as_bytes()),
                safe_text(folder.as_bytes())
            ),
            confirm_label: "Compress".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: true,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let folder = folder.clone();
                let names = names.clone();
                let archive_name = archive_name.clone();
                let _ = me.update(cx, |v, cx| {
                    v.run_compress_tar_gz(folder, names, archive_name, true, cx)
                });
            }),
        };
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))));
    }

    fn run_compress_tar_gz(
        &mut self,
        folder: RemotePath,
        names: Vec<Vec<u8>>,
        archive_name: String,
        confirmed_for_prod: bool,
        cx: &mut Context<Self>,
    ) {
        if dialogs::prod_lock_mid_dialog_aborted(confirmed_for_prod, self.prod_lock.is_some()) {
            self.toast(
                ToastLevel::Warning,
                "Production lock turned on before compression started; try again to confirm."
                    .into(),
                cx,
            );
            return;
        }
        if let Err(why) = check_new_name(&archive_name) {
            self.toast(ToastLevel::Warning, why.into(), cx);
            return;
        }
        let lower = archive_name.to_ascii_lowercase();
        if !(lower.ends_with(".tar.gz") || lower.ends_with(".tgz")) {
            self.toast(
                ToastLevel::Warning,
                "Archive name must end with .tar.gz or .tgz.".into(),
                cx,
            );
            return;
        }
        let Some(client) = self.current_client() else {
            return;
        };
        if let Some(prev) = self.archive_cancel.take() {
            prev.cancel();
        }
        self.archive_gen = self.archive_gen.wrapping_add(1);
        let run_gen = self.archive_gen;
        let tok = nekoterm_core::ssh::sftp::CancellationToken::new();
        self.archive_cancel = Some(tok.clone());
        let dest = folder.join(archive_name.as_bytes());
        self.toast(
            ToastLevel::Info,
            format!("Creating {archive_name} over SFTP..."),
            cx,
        );

        let dest_bg = dest.clone();
        let Ok(job) = runtime::spawn(async move {
            nekoterm_core::ssh::sftp::create_remote_tar_gz(&client, &folder, &names, dest_bg, tok)
                .await
        }) else {
            if self.archive_gen == run_gen {
                self.archive_cancel = None;
            }
            self.toast(
                ToastLevel::Error,
                "Background SSH runtime is unavailable.".into(),
                cx,
            );
            return;
        };
        cx.spawn(async move |this, cx| {
            let res = cx.background_spawn(job).await;
            let _ = this.update(cx, |v, cx| {
                if v.archive_gen == run_gen {
                    v.archive_cancel = None;
                }
                match res {
                    Ok(Ok(rep)) => {
                        v.want_select = Some(archive_name.as_bytes().to_vec());
                        v.refresh(cx);
                        let mut msg = format!(
                            "Created {archive_name} ({} file{}, {} folder{}).",
                            rep.files,
                            plural(rep.files as u64),
                            rep.dirs,
                            plural(rep.dirs as u64),
                        );
                        if rep.skipped_symlinks > 0 {
                            msg.push_str(&format!(
                                " Skipped {} symlink{}.",
                                rep.skipped_symlinks,
                                plural(rep.skipped_symlinks as u64)
                            ));
                        }
                        v.toast(ToastLevel::Success, msg, cx);
                    }
                    Ok(Err(e)) => {
                        v.toast(
                            ToastLevel::Error,
                            format!("Could not create archive: {e}"),
                            cx,
                        );
                    }
                    Err(_) => {}
                }
            });
        })
        .detach();
    }

    /// Confirm and extract a remote `.tar.gz`/`.tgz`/`.tar` archive into the current folder
    /// (gated by Prod-Lock confirmation when `self.prod_lock.is_some()`).
    fn extract_archive_prompt(&mut self, target: Option<&[u8]>, cx: &mut Context<Self>) {
        let Some(row) = self.sel.target_row(&self.listing, target) else {
            return;
        };
        let Some(entry) = self.listing.at(row).cloned() else {
            return;
        };
        if entry.kind != FileType::File || !nekoterm_core::ssh::sftp::is_archive_name(&entry.raw) {
            return;
        }
        let archive_path = self.cwd.join(&entry.raw);
        let dest_dir = self.cwd.clone();
        let shown = safe_text(&entry.raw);
        let prod_locked = self.prod_lock.is_some();
        let me = cx.weak_entity();
        let spec = ConfirmSpec {
            title: if prod_locked {
                "PROD LOCK: Extract archive on Production?".into()
            } else {
                "Extract archive here?".into()
            },
            message: if prod_locked {
                format!(
                    "Extract \"{shown}\" into {} on a Production host? Existing files with matching paths will be replaced. Symlinks and path traversal entries are rejected.",
                    safe_text(dest_dir.as_bytes())
                )
            } else {
                format!(
                    "Extract \"{shown}\" into {}? Existing files with matching paths will be replaced. Symlinks and path traversal entries are rejected.",
                    safe_text(dest_dir.as_bytes())
                )
            },
            confirm_label: "Extract".into(),
            cancel_label: None,
            danger: prod_locked,
            starts_on_confirm: !prod_locked,
            unattended: false,
            quiet_period: prod_locked,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let archive_path = archive_path.clone();
                let dest_dir = dest_dir.clone();
                let shown = shown.clone();
                let _ = me.update(cx, |v, cx| {
                    v.run_extract_archive(archive_path, dest_dir, shown, prod_locked, cx)
                });
            }),
        };
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))));
    }

    fn run_extract_archive(
        &mut self,
        archive_path: RemotePath,
        dest_dir: RemotePath,
        shown: String,
        confirmed_for_prod: bool,
        cx: &mut Context<Self>,
    ) {
        if dialogs::prod_lock_mid_dialog_aborted(confirmed_for_prod, self.prod_lock.is_some()) {
            self.toast(
                ToastLevel::Warning,
                "Production lock turned on before extraction started; try again to confirm.".into(),
                cx,
            );
            return;
        }
        let Some(client) = self.current_client() else {
            return;
        };
        if let Some(prev) = self.archive_cancel.take() {
            prev.cancel();
        }
        self.archive_gen = self.archive_gen.wrapping_add(1);
        let run_gen = self.archive_gen;
        let tok = nekoterm_core::ssh::sftp::CancellationToken::new();
        self.archive_cancel = Some(tok.clone());
        self.toast(
            ToastLevel::Info,
            format!("Extracting {shown} over SFTP..."),
            cx,
        );

        let Ok(job) = runtime::spawn(async move {
            nekoterm_core::ssh::sftp::extract_remote_archive(&client, &archive_path, &dest_dir, tok)
                .await
        }) else {
            if self.archive_gen == run_gen {
                self.archive_cancel = None;
            }
            self.toast(
                ToastLevel::Error,
                "Background SSH runtime is unavailable.".into(),
                cx,
            );
            return;
        };
        cx.spawn(async move |this, cx| {
            let res = cx.background_spawn(job).await;
            let _ = this.update(cx, |v, cx| {
                if v.archive_gen == run_gen {
                    v.archive_cancel = None;
                }
                match res {
                    Ok(Ok(rep)) => {
                        v.refresh(cx);
                        v.toast(
                            ToastLevel::Success,
                            format!(
                                "Extracted {shown} ({} file{}, {} folder{}).",
                                rep.files,
                                plural(rep.files as u64),
                                rep.dirs,
                                plural(rep.dirs as u64),
                            ),
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        v.toast(
                            ToastLevel::Error,
                            format!("Archive extraction refused or failed: {e}"),
                            cx,
                        );
                    }
                    Err(_) => {}
                }
            });
        })
        .detach();
    }

    /// Download selected entries to a picked local folder and reveal that folder in the OS file
    /// manager upon completion.
    fn export_and_reveal_selected(&mut self, cx: &mut Context<Self>) {
        let items: Vec<(Vec<u8>, FileType)> = self
            .sel
            .entries_in_order(&self.listing)
            .into_iter()
            .map(|e| (e.raw.to_vec(), e.kind))
            .collect();
        if items.is_empty() {
            self.toast(ToastLevel::Info, "Select what to export first.".into(), cx);
            return;
        }
        let from = self.cwd.clone();
        let route = self.list_route;
        self.pick_folder(
            "Export & reveal here",
            "Folder on this computer to export into (will open when done):",
            Box::new(move |v, mut dirs, cx| {
                if let Some(dir) = dirs.pop() {
                    v.download_to_inner(from, items, dir, route, true, cx);
                }
            }),
            cx,
        );
    }

    // ------------------------------------------------------------ quick preview

    /// Single selected file or symlink eligible for Quick-Preview.
    fn previewable_target(&self, target: Option<&[u8]>) -> Option<FileEntry> {
        if self.sel.visible_count(&self.listing) != 1 && target.is_none() {
            return None;
        }
        let row = self.sel.target_row(&self.listing, target)?;
        let entry = self.listing.at(row)?;
        matches!(entry.kind, FileType::File | FileType::Symlink).then(|| entry.clone())
    }

    /// True when Quick-Preview is open and clicking TogglePreview will close it (rather than
    /// switching to a newly selected file).
    fn preview_button_closes(&self) -> bool {
        let Some(active) = self.preview.active() else {
            return false;
        };
        if self.link == Link::Up
            && let Some(entry) = self.previewable_target(None)
            && self.cwd.join(&entry.raw) != active.path
        {
            return false;
        }
        true
    }

    /// Toggle Quick-Preview for the currently selected file or symlink.
    ///
    /// If Quick-Preview is already open on a different file and a new previewable file is
    /// selected, switches the preview to the new file; otherwise closes Quick-Preview.
    fn toggle_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = self.preview.active() {
            if self.link == Link::Up
                && let Some(entry) = self.previewable_target(None)
                && self.cwd.join(&entry.raw) != active.path
            {
                self.start_preview_entry(entry, cx);
                return;
            }
            self.close_preview(cx);
            return;
        }
        if self.link != Link::Up {
            return;
        }
        if let Some(entry) = self.previewable_target(None) {
            self.start_preview_entry(entry, cx);
        }
    }

    fn start_preview_target(&mut self, target: Option<&[u8]>, cx: &mut Context<Self>) {
        if self.link != Link::Up {
            return;
        }
        if let Some(entry) = self.previewable_target(target) {
            self.start_preview_entry(entry, cx);
        }
    }

    fn start_preview_entry(&mut self, entry: FileEntry, cx: &mut Context<Self>) {
        let Some(client) = self.slot.get() else {
            return;
        };
        let dir = self.cwd.clone();
        let path = dir.join(&entry.raw);
        let display_name = entry.shown().to_string();
        let attach_epoch = self.attach_epoch;
        let nav_epoch = self.nav_epoch;
        let seq = self.preview.begin_load(
            dir,
            path.clone(),
            entry.raw.to_vec(),
            entry.kind,
            display_name.clone(),
            attach_epoch,
            nav_epoch,
        );
        let tx = self.tx.clone();
        match runtime::spawn(async move {
            let (content, stamp) = preview::fetch_and_prepare(client, path, display_name).await;
            let _ = tx.unbounded_send(Msg::PreviewLoaded {
                seq,
                attach_epoch,
                nav_epoch,
                content,
                stamp,
            });
        }) {
            Ok(handle) => self.preview.set_task(handle),
            Err(_) => {
                self.preview.accept_result(
                    seq,
                    attach_epoch,
                    nav_epoch,
                    self.attach_epoch,
                    self.nav_epoch,
                    preview::PreviewContent::Error("Could not start the preview task.".to_string()),
                );
            }
        }
        cx.notify();
    }

    /// Fetch the previewed file again (the "Changed since opened" Reload action).
    fn reload_preview(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.preview.active() else {
            return;
        };
        if active.dir != self.cwd {
            return;
        }
        let raw = active.raw_name.clone();
        match self.listing.entry_by_raw(&raw).cloned() {
            Some(entry) => self.start_preview_entry(entry, cx),
            None => self.toast(
                ToastLevel::Warning,
                "The file is not in the listing any more, so it cannot be reloaded.".into(),
                cx,
            ),
        }
    }

    fn close_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview.close() {
            cx.notify();
        }
    }

    fn copy_preview_text(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.preview.active().and_then(|a| a.copy_text()) else {
            return;
        };
        let stale = self.preview.is_stale();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let msg = if stale {
            "Preview copied as shown; the file has changed since."
        } else {
            "Preview copied."
        };
        self.toast(ToastLevel::Info, msg.into(), cx);
    }

    fn download_previewed(&mut self, cx: &mut Context<Self>) {
        if self.link != Link::Up {
            return;
        }
        let Some(active) = self.preview.active() else {
            return;
        };
        // The download always fetches the file as it is now, not the older text on screen.
        let stale = active.is_stale();
        let from = active.dir.clone();
        let items = vec![(active.raw_name.clone(), active.entry_kind)];
        if stale {
            self.toast(
                ToastLevel::Info,
                "The file changed since the preview opened; the download is the current version."
                    .into(),
                cx,
            );
        }
        let route = self.list_route;
        self.pick_folder(
            "Download here",
            "Folder on this computer to save into:",
            Box::new(move |v, mut dirs, cx| {
                if let Some(dir) = dirs.pop() {
                    v.download_to(from, items, dir, route, cx)
                }
            }),
            cx,
        );
    }

    fn render_preview_text_rows(
        &self,
        range: std::ops::Range<usize>,
        p: &Palette,
    ) -> Vec<AnyElement> {
        let Some(doc) = self.preview.active().and_then(|a| a.active_text_doc()) else {
            return Vec::new();
        };
        preview::render_text_line_rows(&doc.lines, range, p)
    }

    fn render_preview_hex_rows(
        &self,
        range: std::ops::Range<usize>,
        p: &Palette,
    ) -> Vec<AnyElement> {
        let Some(active) = self.preview.active() else {
            return Vec::new();
        };
        let hex_lines = match &active.content {
            preview::PreviewContent::Text(tp) => &tp.hex_lines,
            preview::PreviewContent::Binary(bp) => &bp.hex_lines,
            _ => return Vec::new(),
        };
        preview::render_hex_line_rows(hex_lines, range, p)
    }

    #[cfg(all(test, not(windows)))]
    fn show_properties(&mut self, cx: &mut Context<Self>) {
        self.show_properties_target(None, cx);
    }

    fn show_properties_target(&mut self, target: Option<&[u8]>, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        let seq = self.properties_seq;
        let Some(e) = self
            .sel
            .target_row(&self.listing, target)
            .and_then(|r| self.listing.at(r))
            .cloned()
        else {
            return;
        };
        let remote_path = self.cwd.join(&e.raw);
        let (path_str, _) = copyable_path(remote_path.as_bytes());
        if e.kind == FileType::Symlink {
            if let Some(client) = self.slot.get() {
                let folder = self.here();
                let tx = self.tx.clone();
                let _ = runtime::spawn(async move {
                    let target = client
                        .readlink(&remote_path)
                        .await
                        .map(|rp| rp.as_bytes().to_vec())
                        .map_err(|_| ());
                    let _ = tx.unbounded_send(Msg::PropertiesLinkTarget {
                        seq,
                        folder,
                        entry: e,
                        path_text: path_str,
                        target,
                    });
                });
            } else {
                let details = menu::properties_with_target(&e, &path_str, Some(Err(())));
                self.open_properties_dialog(details, cx);
            }
            return;
        }
        let details = menu::properties(&e, &path_str);
        self.open_properties_dialog(details, cx);
    }

    fn open_properties_dialog(&mut self, details: Vec<(String, String)>, cx: &mut Context<Self>) {
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Confirm(
            ConfirmSpec {
                title: "Properties".into(),
                message: String::new(),
                confirm_label: "OK".into(),
                cancel_label: None,
                danger: false,
                starts_on_confirm: false,
                unattended: false,
                quiet_period: false,
                alt: None,
                details: menu::detail_lines(details),
                require_phrase: None,
                then: Rc::new(|_w, _cx| {}),
            },
        ))));
    }

    #[cfg(all(test, not(windows)))]
    fn show_chmod(&mut self, cx: &mut Context<Self>) {
        self.show_chmod_target(None, cx);
    }

    fn show_chmod_target(&mut self, target: Option<&[u8]>, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        if self.link != Link::Up {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        }
        let Some(e) = self
            .sel
            .target_row(&self.listing, target)
            .and_then(|r| self.listing.at(r))
            .cloned()
        else {
            return;
        };
        if !matches!(e.kind, FileType::File | FileType::Dir) {
            self.toast(
                ToastLevel::Warning,
                "Permissions can only be changed on files and folders.".into(),
                cx,
            );
            return;
        }
        self.close_chmod_dialog(cx);
        let folder = self.here();
        let raw = e.raw.clone();
        let (path_display, _) = copyable_path(folder.dir.join(&raw).as_bytes());
        let dialog = cx.new(|cx| chmod::ChmodDialog::new(path_display, e.kind, e.mode, cx));
        let sub = cx.subscribe(&dialog, move |this, d, ev: &chmod::ChmodEvent, cx| {
            let eid = d.entity_id();
            this.chmod_dialog = None;
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(eid)));
            if let chmod::ChmodEvent::Apply(mode) = ev {
                this.apply_chmod(folder.clone(), raw.to_vec(), *mode, cx);
            }
            this.focus_list_soon(cx);
        });
        let focus = dialog.read(cx).focus_handle(cx);
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Custom {
            view: dialog.clone().into(),
            focus,
        })));
        self.chmod_dialog = Some((dialog, sub));
    }

    fn close_chmod_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some((d, _)) = self.chmod_dialog.take() {
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(d.entity_id())));
        }
    }

    fn show_symlink_for_target(&mut self, target: Option<&[u8]>, cx: &mut Context<Self>) {
        let initial_target = self
            .sel
            .target_row(&self.listing, target)
            .and_then(|r| self.listing.at(r))
            .filter(|e| !e.altered)
            .map(|e| e.shown().to_string());
        self.show_symlink_dialog(initial_target, cx);
    }

    fn show_symlink_dialog(&mut self, initial_target: Option<String>, cx: &mut Context<Self>) {
        self.properties_seq = self.properties_seq.wrapping_add(1);
        if self.link != Link::Up {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        }
        self.close_symlink_dialog(cx);
        let folder = self.here();
        let prod_lock = self.prod_lock.is_some();
        let dialog = cx.new(|cx| {
            symlink::SymlinkDialog::new(
                folder.dir.clone(),
                initial_target.unwrap_or_default(),
                prod_lock,
                cx,
            )
        });
        let sub = cx.subscribe(&dialog, move |this, d, ev: &symlink::SymlinkEvent, cx| {
            let eid = d.entity_id();
            this.symlink_dialog = None;
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(eid)));
            if let symlink::SymlinkEvent::Create {
                link_name,
                target,
                confirmed_for_prod,
            } = ev
            {
                this.apply_symlink(
                    folder.clone(),
                    link_name.clone(),
                    target.clone(),
                    *confirmed_for_prod,
                    cx,
                );
            }
            this.focus_list_soon(cx);
        });
        let focus = dialog.read(cx).focus_handle(cx);
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Custom {
            view: dialog.clone().into(),
            focus,
        })));
        self.symlink_dialog = Some((dialog, sub));
    }

    fn close_symlink_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some((d, _)) = self.symlink_dialog.take() {
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(d.entity_id())));
        }
    }

    fn apply_symlink(
        &mut self,
        folder: OpFolder,
        link_name: String,
        target: String,
        confirmed_for_prod: bool,
        cx: &mut Context<Self>,
    ) {
        if dialogs::prod_lock_mid_dialog_aborted(confirmed_for_prod, self.prod_lock.is_some()) {
            self.toast(
                ToastLevel::Warning,
                "Production lock became active while the symlink dialog was open; nothing was created."
                    .into(),
                cx,
            );
            return;
        }
        let link_name = link_name.trim().to_string();
        let target = target.trim().to_string();
        if let Err(why) = check_new_name(&link_name) {
            self.toast(ToastLevel::Warning, why.into(), cx);
            return;
        }
        if let Err(why) = model::check_symlink_target(&target) {
            self.toast(ToastLevel::Warning, why.into(), cx);
            return;
        }
        let link_path = folder.dir.join(link_name.as_bytes());
        let target_path = RemotePath::from(target.into_bytes());
        self.run_op(
            folder,
            "Create symlink",
            Some(link_name.into_bytes()),
            None,
            cx,
            // OpenSSH SFTP symlink order: target FIRST, link path SECOND.
            move |c| async move { c.symlink(target_path, link_path).await },
        );
    }

    /// Ask for a local folder and launch the Compare & Sync dialog against the remote folder shown
    /// when the button was clicked (captured before opening the picker).
    pub fn open_compare_picker(&mut self, cx: &mut Context<Self>) {
        if !self.can_compare() {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        }
        let remote_root = self.cwd.clone();
        self.pick_folder(
            "Compare with local folder",
            "Folder on this computer to compare with:",
            Box::new(move |v, mut dirs, cx| {
                if let Some(dir) = dirs.pop() {
                    v.open_compare_pair(dir, remote_root, cx);
                }
            }),
            cx,
        );
    }

    /// Launch the Compare & Sync dialog pairing `local_root` with the current remote folder.
    pub fn open_compare_with(&mut self, local_root: PathBuf, cx: &mut Context<Self>) {
        let remote_root = self.cwd.clone();
        self.open_compare_pair(local_root, remote_root, cx);
    }

    fn open_compare_pair(
        &mut self,
        local_root: PathBuf,
        remote_root: RemotePath,
        cx: &mut Context<Self>,
    ) {
        if self.link != Link::Up || remote_root.is_empty() {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        }
        let Some(client) = self.slot.get() else {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        };
        if !local_root.is_dir() {
            self.toast(
                ToastLevel::Warning,
                format!(
                    "\"{}\" is not a folder.",
                    safe_text(local_root.to_string_lossy().as_bytes())
                ),
                cx,
            );
            return;
        }
        self.last_dir = Some(local_root.clone());
        self.close_compare_dialog(cx);
        let prod_lock = self.prod_lock.is_some();
        let dialog = cx
            .new(|cx| compare::CompareDialog::new(local_root, remote_root, client, prod_lock, cx));
        let sub = cx.subscribe(&dialog, move |this, d, ev: &compare::CompareEvent, cx| {
            let eid = d.entity_id();
            this.compare_dialog = None;
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(eid)));
            if let compare::CompareEvent::Apply {
                local_root,
                remote_root,
                actions,
                remote_overwrites,
                scanned_at,
            } = ev
            {
                this.apply_compare_sync(
                    local_root.clone(),
                    remote_root.clone(),
                    actions.clone(),
                    *remote_overwrites,
                    *scanned_at,
                    cx,
                );
            }
            this.focus_list_soon(cx);
        });
        let focus = dialog.read(cx).focus_handle(cx);
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Custom {
            view: dialog.clone().into(),
            focus,
        })));
        self.compare_dialog = Some((dialog, sub));
    }

    fn close_compare_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some((d, _)) = self.compare_dialog.take() {
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(d.entity_id())));
        }
    }

    fn enqueue_compare_specs(
        &mut self,
        local_root: &std::path::Path,
        specs: Vec<TransferSpec>,
        cx: &mut Context<Self>,
    ) {
        if specs.is_empty() {
            return;
        }
        let batch = self.new_batch(self.list_route);
        for spec in specs {
            let (direction, label, dest) = match (&spec.source, &spec.destination) {
                (Location::Local(src), Location::Remote(_, dst)) => {
                    let lbl = src
                        .strip_prefix(local_root)
                        .ok()
                        .map(|p| safe_text(p.to_string_lossy().as_bytes()))
                        .unwrap_or_else(|| safe_text(dst.as_bytes()));
                    (
                        Direction::Upload,
                        lbl,
                        ops::DestInfo {
                            at: ops::Where::Remote(dst.clone()),
                            is_dir: false,
                        },
                    )
                }
                (Location::Remote(_, src), Location::Local(dst)) => {
                    let lbl = dst
                        .strip_prefix(local_root)
                        .ok()
                        .map(|p| safe_text(p.to_string_lossy().as_bytes()))
                        .unwrap_or_else(|| safe_text(src.as_bytes()));
                    (
                        Direction::Download,
                        lbl,
                        ops::DestInfo {
                            at: ops::Where::Local(dst.clone()),
                            is_dir: false,
                        },
                    )
                }
                _ => continue,
            };
            self.enqueue_spec(batch, direction, label, spec, dest, cx);
        }
        // Only a batch that got a row is tracked (the events of its rows come later, on this thread);
        // one where every enqueue failed would never end.
        if self.board.rows.iter().any(|r| r.batch == batch) {
            self.compare_batches.insert(batch, 0);
        }
        self.open_panel_by_itself();
    }

    fn apply_compare_sync(
        &mut self,
        local_root: PathBuf,
        remote_root: RemotePath,
        actions: Vec<PlannedAction>,
        remote_overwrites: usize,
        scanned_at: compare::ScanClock,
        cx: &mut Context<Self>,
    ) {
        if actions.is_empty() {
            return;
        }
        if self.link != Link::Up {
            self.toast(
                ToastLevel::Warning,
                "The connection is down, so sync was not started.".into(),
                cx,
            );
            return;
        }
        if self.sync_ops.is_some() {
            self.toast(
                ToastLevel::Warning,
                "A directory sync is already finishing its folder or delete operations. Wait for it to finish before starting another.".into(),
                cx,
            );
            return;
        }
        let remote_uploads = actions.iter().filter(|a| a.op == SyncOp::Upload).count();
        let remote_deletes = actions
            .iter()
            .filter(|a| a.op == SyncOp::DeleteRemote)
            .count();
        if self.prod_lock.is_some() && (remote_uploads > 0 || remote_deletes > 0) {
            let mut summary_parts = Vec::new();
            if remote_uploads > 0 {
                summary_parts.push(format!(
                    "{remote_uploads} upload{}",
                    plural(remote_uploads as u64)
                ));
            }
            if remote_overwrites > 0 {
                summary_parts.push(format!(
                    "{remote_overwrites} overwrite{}",
                    plural(remote_overwrites as u64)
                ));
            }
            if remote_deletes > 0 {
                summary_parts.push(format!(
                    "{remote_deletes} remote delete{}",
                    plural(remote_deletes as u64)
                ));
            }
            let mut details: Vec<crate::binding_trust::DetailLine> = actions
                .iter()
                .filter(|a| matches!(a.op, SyncOp::Upload | SyncOp::DeleteRemote))
                .take(8)
                .map(|a| crate::binding_trust::DetailLine {
                    label: match a.op {
                        SyncOp::DeleteRemote => "Delete remote".into(),
                        SyncOp::Upload => "Upload".into(),
                        _ => String::new(),
                    },
                    text: safe_text(a.rel_path.as_bytes()),
                    danger: a.op == SyncOp::DeleteRemote,
                })
                .collect();
            let total_remote = remote_uploads + remote_deletes;
            if total_remote > 8 {
                details.push(crate::binding_trust::DetailLine {
                    label: String::new(),
                    text: format!("and {} more remote item(s)", total_remote - 8),
                    danger: false,
                });
            }
            let require_phrase = (remote_deletes > 0).then(|| crate::app::ConfirmPhrase {
                prompt: "Type DELETE to confirm deleting from Production:".into(),
                expected: "DELETE".into(),
            });
            let host = crate::ui::display::display_text(&self.host, 80);
            let this = cx.weak_entity();
            let spec = ConfirmSpec {
                title: "PROD LOCK: Apply remote sync changes?".into(),
                message: format!(
                    "Production host {host} — this sync will apply {} under {}.",
                    summary_parts.join(", "),
                    path_text(remote_root.as_bytes()),
                ),
                confirm_label: "Apply sync".into(),
                cancel_label: None,
                danger: true,
                starts_on_confirm: false,
                unattended: false,
                quiet_period: false,
                alt: None,
                details,
                require_phrase,
                then: Rc::new(move |_w, cx| {
                    let (lr, rr, acts) = (local_root.clone(), remote_root.clone(), actions.clone());
                    let _ = this.update(cx, |v, cx| {
                        // The question may have stayed open for long: what it was about is the scan.
                        if scanned_at.too_old_at(compare::ScanClock::now()) {
                            v.toast(
                                ToastLevel::Warning,
                                format!(
                                    "The comparison is more than {} minutes old, so sync was not started. Compare again.",
                                    compare::scan_max_age_minutes()
                                ),
                                cx,
                            );
                            return;
                        }
                        v.execute_compare_sync(lr, rr, acts, cx)
                    });
                }),
            };
            cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))));
            return;
        }
        self.execute_compare_sync(local_root, remote_root, actions, cx);
    }

    fn execute_compare_sync(
        &mut self,
        local_root: PathBuf,
        remote_root: RemotePath,
        actions: Vec<PlannedAction>,
        cx: &mut Context<Self>,
    ) {
        if actions.is_empty() {
            return;
        }
        if self.link != Link::Up {
            self.toast(
                ToastLevel::Warning,
                "The connection is down, so sync was not started.".into(),
                cx,
            );
            return;
        }
        if self.sync_ops.is_some() {
            self.toast(
                ToastLevel::Warning,
                "A directory sync is already finishing its folder or delete operations. Wait for it to finish before starting another.".into(),
                cx,
            );
            return;
        }
        let base_opts = self.options();
        let (specs, remote_deletes, _local_delete_paths) =
            build_transfer_specs(&actions, &local_root, &remote_root, self.ep, &base_opts);
        let (remote_mkdirs, _local_mkdir_paths) =
            build_mkdir_targets(&actions, &local_root, &remote_root);

        // Collect validated relative paths for `localfs::Dir`-rooted local mkdirs (shallowest-first)
        // and local deletes (deepest-first) so symlinks/junctions below `local_root` are never followed.
        let mut local_mkdir_rels: Vec<(usize, String)> = actions
            .iter()
            .filter(|a| a.is_dir && a.op == SyncOp::Download)
            .map(|a| (a.rel_path.matches('/').count(), a.rel_path.clone()))
            .collect();
        local_mkdir_rels.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let local_mkdir_rels: Vec<String> = local_mkdir_rels.into_iter().map(|(_, p)| p).collect();

        let mut local_delete_rels: Vec<(usize, bool, String, Option<EntryMeta>)> = actions
            .iter()
            .filter(|a| a.op == SyncOp::DeleteLocal)
            .map(|a| {
                (
                    a.rel_path.matches('/').count(),
                    a.is_dir,
                    a.rel_path.clone(),
                    a.scanned,
                )
            })
            .collect();
        local_delete_rels.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let local_delete_rels: Vec<(String, Option<EntryMeta>)> = local_delete_rels
            .into_iter()
            .map(|(_, _, p, s)| (p, s))
            .collect();
        let remote_delete_scans = remote_delete_scans(&actions, &remote_root);

        let has_side_ops = !remote_mkdirs.is_empty()
            || !local_mkdir_rels.is_empty()
            || !remote_deletes.is_empty()
            || !local_delete_rels.is_empty();

        if !has_side_ops {
            self.enqueue_compare_specs(&local_root, specs, cx);
            cx.notify();
            return;
        }

        let Some(client) = self.slot.get() else {
            self.toast(
                ToastLevel::Warning,
                "Not connected: sync was not started.".into(),
                cx,
            );
            return;
        };

        // Run folder creation and deletes BEFORE enqueuing file transfers so mkdirs/deletes never
        // race with transfers, and track the task so disconnect/close/shutdown cancel it cleanly.
        self.sync_ops_seq = self.sync_ops_seq.wrapping_add(1);
        let id = self.sync_ops_seq;
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let tx = self.tx.clone();
        let rr = remote_root.clone();
        let lr = local_root.clone();

        let spawned = runtime::spawn(async move {
            let mut removed = 0usize;
            let mut mkdirs = 0usize;
            let mut failed = 0usize;
            let mut skipped_changed = 0usize;
            let mut first_error: Option<String> = None;
            let mut touched_local = false;
            let mut record_err = |who: String, msg: String| {
                failed += 1;
                if first_error.is_none() {
                    first_error = Some(format!("{who}: {msg}"));
                }
            };

            // 1. Create checked local folders via `localfs::Dir` (shallowest-first).
            if !local_mkdir_rels.is_empty() && !cancel_task.is_cancelled() {
                let root = lr.clone();
                let cancel_blocking = cancel_task.clone();
                let res = tokio::task::spawn_blocking(move || {
                    let mut made = 0usize;
                    let mut errs: Vec<(String, String)> = Vec::new();
                    for rel in local_mkdir_rels {
                        if cancel_blocking.is_cancelled() {
                            break;
                        }
                        match local_mkdir_rel(&root, &rel) {
                            Ok(()) => made += 1,
                            Err(e) => errs.push((
                                safe_text(rel.as_bytes()),
                                local::plain_io_op(&e, "create the folder"),
                            )),
                        }
                    }
                    (made, errs)
                })
                .await;
                match res {
                    Ok((m, errs)) => {
                        mkdirs += m;
                        if m > 0 {
                            touched_local = true;
                        }
                        for (w, e) in errs {
                            record_err(w, e);
                        }
                    }
                    Err(e) => record_err("local folders".into(), e.to_string()),
                }
            }

            // 2. Create checked remote folders (shallowest-first).
            for rp in remote_mkdirs {
                if cancel_task.is_cancelled() {
                    break;
                }
                match tokio::select! {
                    biased;
                    () = cancel_task.cancelled() => break,
                    r = client.mkdir_all(&rp, None) => r,
                } {
                    Ok(()) => mkdirs += 1,
                    Err(e) => record_err(safe_text(rp.as_bytes()), plain_error(&e)),
                }
            }

            // 3. Delete checked remote items (deepest-first, never following symlinks,
            //    non-recursive rmdir so unchecked children are never wiped).
            let mut kept = KeptTracker::default();
            for rp in remote_deletes {
                if cancel_task.is_cancelled() {
                    break;
                }
                let stat = tokio::select! {
                    biased;
                    () = cancel_task.cancelled() => break,
                    r = client.lstat(&rp) => r,
                };
                match stat {
                    Ok(a)
                        if remote_delete_scans.get(&rp).is_some_and(|s| {
                            changed_since_scan(
                                s,
                                remote_now_kind(&a),
                                a.size,
                                a.mtime.map(i64::from),
                            )
                        }) =>
                    {
                        skipped_changed += 1;
                        kept.note_kept(rp.as_bytes());
                    }
                    // A child was left alone, so this folder is not empty: leave it too, quietly.
                    Ok(_) if kept.blocks_dir(rp.as_bytes()) => {
                        kept.note_kept(rp.as_bytes());
                    }
                    Ok(a) if a.is_symlink() => {
                        record_err(
                            safe_text(rp.as_bytes()),
                            "refused to delete symbolic link".into(),
                        );
                    }
                    Ok(a) if a.is_dir() => match tokio::select! {
                        biased;
                        () = cancel_task.cancelled() => break,
                        r = client.remove_dir(&rp) => r,
                    } {
                        Ok(()) => removed += 1,
                        Err(SftpError::Status {
                            code: StatusCode::NO_SUCH_FILE,
                            ..
                        }) => {}
                        Err(e) => record_err(safe_text(rp.as_bytes()), plain_error(&e)),
                    },
                    Ok(_) => match tokio::select! {
                        biased;
                        () = cancel_task.cancelled() => break,
                        r = client.remove_file(&rp) => r,
                    } {
                        Ok(()) => removed += 1,
                        Err(SftpError::Status {
                            code: StatusCode::NO_SUCH_FILE,
                            ..
                        }) => {}
                        Err(e) => record_err(safe_text(rp.as_bytes()), plain_error(&e)),
                    },
                    Err(SftpError::Status {
                        code: StatusCode::NO_SUCH_FILE,
                        ..
                    }) => {}
                    Err(e) => record_err(safe_text(rp.as_bytes()), plain_error(&e)),
                }
            }

            // 4. Delete checked local items via `localfs::Dir` (deepest-first, refusing symlinks
            //    and Windows junctions, non-recursive remove_dir).
            if !local_delete_rels.is_empty() && !cancel_task.is_cancelled() {
                let root = lr.clone();
                let cancel_blocking = cancel_task.clone();
                let res = tokio::task::spawn_blocking(move || {
                    let batch = local_remove_batch(&root, local_delete_rels, || {
                        cancel_blocking.is_cancelled()
                    });
                    let errs: Vec<(String, String)> = batch
                        .errors
                        .iter()
                        .map(|(rel, e)| {
                            (safe_text(rel.as_bytes()), local::plain_io_op(e, "remove"))
                        })
                        .collect();
                    (batch.removed, batch.skipped_changed, errs)
                })
                .await;
                match res {
                    Ok((d, sk, errs)) => {
                        removed += d;
                        skipped_changed += sk;
                        if d > 0 {
                            touched_local = true;
                        }
                        for (w, e) in errs {
                            record_err(w, e);
                        }
                    }
                    Err(e) => record_err("local deletes".into(), e.to_string()),
                }
            }

            let cancelled = cancel_task.is_cancelled();
            let _ = tx.unbounded_send(Msg::SyncOpsDone {
                id,
                local_root: lr,
                remote_root: rr,
                pending_specs: if cancelled { Vec::new() } else { specs },
                removed,
                mkdirs,
                failed,
                skipped_changed,
                first_error,
                cancelled,
                touched_local,
            });
        });

        match spawned {
            Ok(handle) => {
                self.sync_ops = Some(SyncOpsRun {
                    owner: self.flight_owner,
                    id,
                    cancel,
                    handle: Some(handle),
                });
            }
            Err(_) => {
                self.toast(
                    ToastLevel::Error,
                    "Could not start directory sync operations.".into(),
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn apply_chmod(&mut self, folder: OpFolder, raw: Vec<u8>, mode: u32, cx: &mut Context<Self>) {
        let path = folder.dir.join(&raw);
        self.run_op(
            folder,
            "Permissions",
            Some(raw),
            None,
            cx,
            move |c| async move { c.set_permissions(path, mode).await },
        );
    }

    // ------------------------------------------------------------ local editor

    #[cfg(all(test, not(windows)))]
    fn start_edit_selected(&mut self, cx: &mut Context<Self>) {
        self.start_edit_target(None, cx);
    }

    fn start_edit_target(&mut self, target: Option<&[u8]>, cx: &mut Context<Self>) {
        if self.private {
            self.toast(
                ToastLevel::Warning,
                "Editing writes a temporary copy to disk and is disabled in Private tabs.".into(),
                cx,
            );
            return;
        }
        if self.link != Link::Up {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        }
        if self.slot.get().is_none() {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        }
        let Some(e) = self
            .sel
            .target_row(&self.listing, target)
            .and_then(|r| self.listing.at(r))
            .cloned()
        else {
            return;
        };
        if let Err(why) = edit::check_edit_candidate(&e.raw, e.kind, e.size) {
            self.toast(ToastLevel::Warning, why.into(), cx);
            return;
        }
        let remote_path = self.cwd.join(&e.raw);
        let display_name = safe_text(&e.raw);
        if let Some(existing) = self.edits.find_by_path(&remote_path) {
            let local_path = existing.local_path.clone();
            cx.spawn(async move |this, cx| {
                let err = cx
                    .background_executor()
                    .spawn(async move {
                        nekoterm_core::platform::open_in_editor(&local_path)
                            .err()
                            .map(|e| e.to_string())
                    })
                    .await;
                let _ = this.update(cx, |v, cx| match err {
                    None => v.toast(
                        ToastLevel::Info,
                        format!("Already editing {display_name} locally."),
                        cx,
                    ),
                    Some(msg) => v.toast(
                        ToastLevel::Warning,
                        format!("Could not reopen {display_name}: {msg}"),
                        cx,
                    ),
                });
            })
            .detach();
            return;
        }
        if self.edits.is_pending(&remote_path) {
            self.toast(
                ToastLevel::Info,
                format!("Already opening {display_name} for editing."),
                cx,
            );
            return;
        }
        if self.prod_lock.is_some() {
            let this = cx.weak_entity();
            let raw = e.raw.to_vec();
            let host = crate::ui::display::display_text(&self.host, 80);
            // The lock-on period the question is asked in: the answer belongs to it.
            let asked_period = self.prod_period;
            let spec = ConfirmSpec {
                title: "PROD LOCK: Edit remote Production file?".into(),
                message: format!(
                    "Saving changes to \"{display_name}\" in your local editor will overwrite the remote file on Production host {host}."
                ),
                confirm_label: "Edit on Production".into(),
                cancel_label: None,
                danger: true,
                starts_on_confirm: false,
                unattended: false,
                quiet_period: false,
                alt: None,
                details: vec![crate::binding_trust::DetailLine {
                    label: "Remote file".into(),
                    text: path_text(remote_path.as_bytes()),
                    danger: true,
                }],
                require_phrase: None,
                then: Rc::new(move |_w, cx| {
                    let (rp, raw, dn) = (remote_path.clone(), raw.clone(), display_name.clone());
                    let _ = this.update(cx, |v, cx| {
                        v.begin_edit_download(rp, raw, dn, Some(asked_period), cx)
                    });
                }),
            };
            cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))));
            return;
        }
        let raw = e.raw.to_vec();
        self.begin_edit_download(remote_path, raw, display_name, None, cx);
    }

    /// `confirmed_in`: the lock-on period the Production question was asked and answered in, or
    /// None when no question was asked (the lock was off).
    fn begin_edit_download(
        &mut self,
        remote_path: RemotePath,
        raw: Vec<u8>,
        display_name: String,
        confirmed_in: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let confirmed_for_prod = confirmed_in.is_some();
        if dialogs::prod_lock_mid_dialog_aborted(confirmed_for_prod, self.prod_lock.is_some()) {
            self.toast(
                ToastLevel::Warning,
                "Production lock became active; retry the action.".into(),
                cx,
            );
            return;
        }
        // An answer given for an earlier lock-on period (the lock went off and on since) is not
        // an answer to this one.
        if let Some(asked) = confirmed_in
            && !dialogs::edit_start_confirmation_holds(
                true,
                self.prod_lock.is_some(),
                asked,
                self.prod_period,
            )
        {
            self.toast(
                ToastLevel::Warning,
                "Production lock changed; retry the action.".into(),
                cx,
            );
            return;
        }
        if self.private {
            self.toast(
                ToastLevel::Warning,
                "Editing writes a temporary copy to disk and is disabled in Private tabs.".into(),
                cx,
            );
            return;
        }
        if self.link != Link::Up {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        }
        let Some(client) = self.slot.get() else {
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        };
        if self.edits.is_pending(&remote_path) || self.edits.find_by_path(&remote_path).is_some() {
            return;
        }
        let (id, epoch, local_path, cancel) = match self.edits.begin_download(&remote_path, &raw) {
            Ok(v) => v,
            Err(why) => {
                self.toast(ToastLevel::Warning, why, cx);
                return;
            }
        };
        let edits = &self.edits;
        self.flight_edit_owners.retain(|id, _| edits.has_id(*id));
        self.flight_edit_owners.insert(id, self.flight_owner);
        let root = self.edits.edit_tmp_root().to_path_buf();
        let sdir = self.edits.session_dir().to_path_buf();
        let tx = self.tx.clone();
        let rp_key = remote_path.clone();
        // The period the question was answered in: a lock off and on during the download ends it.
        let prod_period = confirmed_in.unwrap_or(self.prod_period);
        match runtime::spawn(async move {
            let result =
                edit::download_for_edit(&client, &remote_path, &local_path, &root, &sdir, cancel)
                    .await;
            let _ = tx.unbounded_send(Msg::EditStarted {
                id,
                epoch,
                remote_path,
                display_name,
                local_path,
                prod_confirmed: confirmed_for_prod,
                prod_period,
                result,
            });
        }) {
            Ok(h) => {
                self.edits.set_pending_abort(&rp_key, id, h.abort_handle());
            }
            Err(_) => {
                self.edits.cancel_pending(&rp_key, id);
                self.toast(
                    ToastLevel::Error,
                    "Could not start background download for editing.".into(),
                    cx,
                );
            }
        }
    }

    fn start_edit_watch(&mut self, cx: &mut Context<Self>) {
        if self.edits.is_empty() || self.edit_watch.is_some() {
            return;
        }
        self.edit_watch = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(edit::EDIT_POLL_INTERVAL)
                    .await;
                let keep_going = this.update(cx, |v, cx| v.poll_edits(cx));
                if !keep_going.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    fn poll_edits(&mut self, cx: &mut Context<Self>) -> bool {
        if self.edits.is_empty() {
            self.edit_watch = None;
            return false;
        }
        self.edits.heartbeat();
        if self.edit_poll_busy {
            return true;
        }
        let to_check: Vec<(u64, u64, PathBuf)> = self
            .edits
            .sessions()
            .iter()
            .filter(|s| {
                !s.in_flight
                    && s.conflict.is_none()
                    && !self.edit_conflict_dialogs.contains_key(&s.id)
            })
            .map(|s| (s.id, s.epoch, s.local_path.clone()))
            .collect();
        if to_check.is_empty() {
            return true;
        }
        self.edit_poll_busy = true;
        let poll_epoch = self.edit_poll_epoch;
        cx.spawn(async move |this, cx| {
            let stamps = cx
                .background_executor()
                .spawn(async move {
                    to_check
                        .into_iter()
                        .map(|(id, epoch, p)| (id, epoch, edit::stamp_of(&p)))
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |v, cx| v.on_edit_polled(poll_epoch, stamps, cx));
        })
        .detach();
        true
    }

    fn on_edit_polled(
        &mut self,
        poll_epoch: u64,
        stamps: Vec<(u64, u64, Option<edit::LocalStamp>)>,
        cx: &mut Context<Self>,
    ) {
        if poll_epoch != self.edit_poll_epoch {
            return;
        }
        self.edit_poll_busy = false;
        let mut reads = Vec::new();
        for (id, epoch, now) in stamps {
            let dialog_open = self.edit_conflict_dialogs.contains_key(&id);
            let Some(s) = self.edits.find_by_id_mut(id) else {
                continue;
            };
            if s.epoch == epoch && s.local_now != now {
                s.local_now = now;
                cx.notify();
            }
            if s.epoch != epoch || s.in_flight || s.conflict.is_some() || dialog_open {
                continue;
            }
            s.forget_stale_reason(now);
            // Nothing is read or hashed while there is no connection to upload on.
            if self.link != Link::Up {
                continue;
            }
            let (step, seen) = edit::poll_step(s.local_handled, s.local_seen, now);
            s.local_seen = seen;
            let (edit::PollStep::Read, Some(stamp)) = (step, now) else {
                continue;
            };
            s.in_flight = true;
            cx.notify();
            reads.push((id, epoch, stamp, s.local_path.clone()));
        }
        for (id, epoch, stamp, path) in reads {
            let snap_path = self.edits.next_snapshot_path(id);
            let snap_ret = snap_path.clone();
            cx.spawn(async move |this, cx| {
                let res = cx
                    .background_executor()
                    .spawn(async move { edit::read_edit_snapshot(&path, stamp, &snap_path) })
                    .await;
                let _ = this.update(cx, |v, cx| {
                    v.on_edit_read(id, epoch, stamp, snap_ret, res, cx)
                });
            })
            .detach();
        }
    }

    fn on_edit_read(
        &mut self,
        id: u64,
        epoch: u64,
        stamp: edit::LocalStamp,
        snapshot_path: PathBuf,
        read: Result<[u8; 32], edit::EditReadError>,
        cx: &mut Context<Self>,
    ) {
        // Looked up before the decisions below and needed only to start the upload, so a save
        // is held for the Production lock whether or not a connection is at hand.
        let client = self.slot.get();
        let dialog_open = self.edit_conflict_dialogs.contains_key(&id);
        let (remote_path, baseline, hash, display_name) = {
            let Some(s) = self.edits.find_by_id_mut(id) else {
                let _ = std::fs::remove_file(&snapshot_path);
                return;
            };
            if s.epoch != epoch {
                let _ = std::fs::remove_file(&snapshot_path);
                return;
            }
            if s.conflict.is_some() || dialog_open {
                let _ = std::fs::remove_file(&snapshot_path);
                s.in_flight = false;
                cx.notify();
                return;
            }
            let hash = match read {
                Ok(h) => h,
                Err(edit::EditReadError::TooLarge) => {
                    let _ = std::fs::remove_file(&snapshot_path);
                    s.in_flight = false;
                    s.local_seen = None;
                    s.local_handled = Some(stamp);
                    s.local_now = Some(stamp);
                    s.unsent_reason = Some(edit::UnsentReason::TooLarge);
                    let name = s.display_name.clone();
                    self.toast(
                        ToastLevel::Warning,
                        format!("{name}: The edited file exceeds the 10 MB edit limit."),
                        cx,
                    );
                    cx.notify();
                    return;
                }
                Err(edit::EditReadError::ChangedDuringRead) => {
                    let _ = std::fs::remove_file(&snapshot_path);
                    s.in_flight = false;
                    s.local_seen = None;
                    cx.notify();
                    return;
                }
                Err(e @ (edit::EditReadError::Io(_) | edit::EditReadError::Snapshot(_))) => {
                    // Read again quietly on the next polls; when it keeps failing it is not read
                    // until the next save and the bar says why. The error text may carry a path,
                    // so the toast does not.
                    let _ = std::fs::remove_file(&snapshot_path);
                    let reason = edit::read_error_reason(&e);
                    if s.read_error(stamp, reason) {
                        let name = s.display_name.clone();
                        self.toast(
                            ToastLevel::Warning,
                            format!("{name}: {} Save it again to retry.", reason.toast_text()),
                            cx,
                        );
                    }
                    cx.notify();
                    return;
                }
            };
            s.read_succeeded();
            if hash == s.local_hash {
                let _ = std::fs::remove_file(&snapshot_path);
                s.in_flight = false;
                s.local_handled = Some(stamp);
                s.local_seen = None;
                // Same bytes as the server has (a touch, or an edit undone): nothing is unsent.
                self.edits.mark_uploaded(id, stamp);
                cx.notify();
                return;
            }
            let same_conflict = s
                .conflict
                .as_ref()
                .is_some_and(|c| c.local_stamp == stamp && c.local_hash == hash);
            if same_conflict {
                let _ = std::fs::remove_file(&snapshot_path);
                s.in_flight = false;
                s.local_handled = Some(stamp);
                s.local_seen = None;
                cx.notify();
                return;
            }
            if edit::prod_hold_needed(self.prod_lock.is_some(), s.prod_confirmed) {
                // The lock turned on after this edit started: the save is held, not uploaded.
                let _ = std::fs::remove_file(&snapshot_path);
                let ask = s.hold_for_prod(stamp);
                let name = s.display_name.clone();
                if ask {
                    self.ask_prod_for_held_edit(id, epoch, name, true, cx);
                }
                cx.notify();
                return;
            }
            (
                s.remote_path.clone(),
                s.remote_baseline,
                hash,
                s.display_name.clone(),
            )
        };
        let Some(client) = client else {
            let _ = std::fs::remove_file(&snapshot_path);
            if let Some(s) = self.edits.find_by_id_mut(id)
                && s.epoch == epoch
            {
                s.in_flight = false;
                cx.notify();
            }
            return;
        };
        let tx = self.tx.clone();
        let resume_key = self.resume_key.clone();
        let ctl = nekoterm_core::ssh::sftp::ControlToken::new();
        let ctl_task = ctl.clone();
        let snap_task = snapshot_path.clone();
        match runtime::spawn(async move {
            let result = edit::upload_from_edit(
                &client,
                &remote_path,
                &snap_task,
                hash,
                baseline,
                None,
                resume_key,
                ctl_task,
            )
            .await;
            let _ = tx.unbounded_send(Msg::EditUploaded {
                id,
                epoch,
                stamp,
                hash,
                snapshot_path: snap_task,
                result,
            });
        }) {
            Ok(handle) => self.edits.register_upload(id, epoch, stamp, ctl, handle),
            Err(_) => {
                let _ = std::fs::remove_file(&snapshot_path);
                if let Some(s) = self.edits.find_by_id_mut(id)
                    && s.epoch == epoch
                {
                    s.in_flight = false;
                    self.toast(
                        ToastLevel::Error,
                        format!("Could not start upload for {display_name}."),
                        cx,
                    );
                    cx.notify();
                }
            }
        }
    }

    /// The Production lock is on and the edit of display_name was not confirmed for it: ask
    /// once with the question used at the start of an edit. Yes: confirmed, the held save is
    /// uploaded. No: it stays held (the edits bar says why).
    fn ask_prod_for_held_edit(
        &mut self,
        id: u64,
        epoch: u64,
        display_name: String,
        unattended: bool,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let host = crate::ui::display::display_text(&self.host, 80);
        let remote = self
            .edits
            .find_by_id_mut(id)
            .map(|s| {
                s.prod_asked = true;
                path_text(s.remote_path.as_bytes())
            })
            .unwrap_or_default();
        let period = self.prod_period;
        let spec = ConfirmSpec {
            title: "PROD LOCK: Keep uploading edits to Production?".into(),
            message: format!(
                "The Production lock turned on while you edit \"{display_name}\" locally. Uploading your edits to this file will overwrite the remote file on Production host {host}."
            ),
            confirm_label: "Upload to Production".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: false,
            unattended,
            quiet_period: false,
            alt: None,
            details: vec![crate::binding_trust::DetailLine {
                label: "Remote file".into(),
                text: remote,
                danger: true,
            }],
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let _ = this.update(cx, |v, cx| {
                    v.confirm_held_edit_for_prod(id, epoch, period, cx)
                });
            }),
        };
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))));
    }

    fn confirm_held_edit_for_prod(
        &mut self,
        id: u64,
        epoch: u64,
        period: u64,
        cx: &mut Context<Self>,
    ) {
        // Only for a lock that is still on, in the period the question was asked in.
        let lock_on = self.prod_lock.is_some() && self.prod_period == period;
        if lock_on
            && let Some(s) = self.edits.find_by_id_mut(id)
            && s.epoch == epoch
            && s.confirm_prod()
        {
            cx.notify();
        }
    }

    /// The edits bar's "Upload to Production...": ask about the first held file (again, whatever
    /// was asked before: a dismissed question cannot be seen).
    fn ask_first_held_edit(&mut self, cx: &mut Context<Self>) {
        let held = self
            .edits
            .sessions()
            .iter()
            .find(|s| s.state() == edit::EditState::NotUploaded(edit::UnsentReason::ProdLocked))
            .map(|s| (s.id, s.epoch, s.display_name.clone()));
        if let Some((id, epoch, name)) = held {
            self.ask_prod_for_held_edit(id, epoch, name, false, cx);
        }
    }

    fn bump_edit_conflict_seq(&mut self, id: u64) -> u64 {
        let next = self
            .edit_conflict_seq
            .get(&id)
            .copied()
            .unwrap_or(0)
            .wrapping_add(1);
        self.edit_conflict_seq.insert(id, next);
        next
    }

    #[allow(clippy::too_many_arguments)]
    fn open_edit_conflict_dialog(
        &mut self,
        id: u64,
        epoch: u64,
        remote_path: RemotePath,
        local_path: PathBuf,
        snapshot_path: PathBuf,
        baseline: edit::RemoteBaseline,
        expected_remote_snapshot: Option<(Option<u64>, Option<u32>)>,
        stamp: edit::LocalStamp,
        hash: [u8; 32],
        message: String,
        cx: &mut Context<Self>,
    ) {
        self.close_edit_conflict_dialog(id, cx);
        let seq = self.bump_edit_conflict_seq(id);
        let prod_lock = self.prod_lock.is_some();
        let dialog = cx.new(|cx| edit::EditConflictDialog::new(message, prod_lock, cx));
        let sub = cx.subscribe(
            &dialog,
            move |this, d, choice: &edit::EditConflictChoice, cx| {
                let eid = d.entity_id();
                this.edit_conflict_dialogs.remove(&id);
                cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(eid)));
                if this.edit_conflict_seq.get(&id).copied() != Some(seq) {
                    this.focus_list_soon(cx);
                    return;
                }
                if *choice == edit::EditConflictChoice::Overwrite {
                    this.force_upload_edit(
                        id,
                        epoch,
                        seq,
                        remote_path.clone(),
                        local_path.clone(),
                        snapshot_path.clone(),
                        baseline,
                        expected_remote_snapshot,
                        stamp,
                        hash,
                        cx,
                    );
                } else {
                    this.bump_edit_conflict_seq(id);
                    if let Some(s) = this.edits.find_by_id_mut(id)
                        && s.epoch == epoch
                        && let Some(old_c) = s.conflict.take()
                    {
                        let _ = std::fs::remove_file(&old_c.snapshot_path);
                        s.unsent_reason = Some(edit::UnsentReason::Declined);
                    }
                    cx.notify();
                }
                this.focus_list_soon(cx);
            },
        );
        let focus = dialog.read(cx).focus_handle(cx);
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Custom {
            view: dialog.clone().into(),
            focus,
        })));
        self.edit_conflict_dialogs.insert(id, (dialog, sub));
    }

    fn close_edit_conflict_dialog(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some((d, _)) = self.edit_conflict_dialogs.remove(&id) {
            self.bump_edit_conflict_seq(id);
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(d.entity_id())));
        }
    }

    fn close_all_edit_conflict_dialogs(&mut self, cx: &mut Context<Self>) {
        let dialogs: Vec<_> = self.edit_conflict_dialogs.drain().collect();
        for (id, (d, _)) in dialogs {
            self.bump_edit_conflict_seq(id);
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(d.entity_id())));
        }
    }

    /// The link left Up: the open conflict questions close, and so does every conflict nobody can
    /// answer now. The files are uploaded again when the connection is back (`rearm_unsent`);
    /// the upload checks the server and asks again if it still differs. A conflict whose
    /// "Overwrite" upload is running stays: that upload ends it.
    fn close_edit_conflict_dialogs_for_link_change(&mut self, cx: &mut Context<Self>) {
        self.close_all_edit_conflict_dialogs(cx);
        let ids: Vec<u64> = self
            .edits
            .sessions()
            .iter()
            .filter(|s| s.conflict.is_some())
            .map(|s| s.id)
            .collect();
        for id in ids {
            if let Some(s) = self.edits.find_by_id_mut(id) {
                s.drop_conflict_to_reask();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn force_upload_edit(
        &mut self,
        id: u64,
        epoch: u64,
        seq: u64,
        remote_path: RemotePath,
        local_path: PathBuf,
        snapshot_path: PathBuf,
        baseline: edit::RemoteBaseline,
        expected_remote_snapshot: Option<(Option<u64>, Option<u32>)>,
        stamp: edit::LocalStamp,
        hash: [u8; 32],
        cx: &mut Context<Self>,
    ) {
        if self.edit_conflict_seq.get(&id).copied() != Some(seq) {
            return;
        }
        // The answer is used once: a repeat click of the same dialog is stale from here on.
        self.bump_edit_conflict_seq(id);
        let Some(client) = self.slot.get() else {
            if let Some(s) = self.edits.find_by_id_mut(id)
                && s.epoch == epoch
                && let Some(old_c) = s.conflict.take()
            {
                let _ = std::fs::remove_file(&old_c.snapshot_path);
            }
            let _ = std::fs::remove_file(&snapshot_path);
            self.toast(ToastLevel::Warning, "Not connected.".into(), cx);
            return;
        };
        let Some(s) = self.edits.find_by_id_mut(id) else {
            return;
        };
        if s.epoch != epoch {
            return;
        }
        if s.in_flight {
            // An upload is running; its result settles the session.
            return;
        }
        s.in_flight = true;
        let resnap_path = self.edits.next_snapshot_path(id);
        let tx = self.tx.clone();
        let resume_key = self.resume_key.clone();
        let ctl = nekoterm_core::ssh::sftp::ControlToken::new();
        let ctl_task = ctl.clone();
        let snap_task = snapshot_path.clone();
        match runtime::spawn(async move {
            let (upload_path, use_stamp, use_hash) = if snap_task.exists() {
                (snap_task, stamp, hash)
            } else {
                let lp = local_path.clone();
                let sp = resnap_path.clone();
                let snap_res = tokio::task::spawn_blocking(move || {
                    let st = edit::stamp_of(&lp).ok_or_else(|| {
                        edit::EditReadError::Io("local edit file is no longer present".into())
                    })?;
                    let h = edit::read_edit_snapshot(&lp, st, &sp)?;
                    Ok::<_, edit::EditReadError>((sp, st, h))
                })
                .await;
                match snap_res {
                    Ok(Ok((sp, st, h))) => (sp, st, h),
                    _ => {
                        let _ = std::fs::remove_file(&resnap_path);
                        let _ = tx.unbounded_send(Msg::EditUploaded {
                            id,
                            epoch,
                            stamp,
                            hash,
                            snapshot_path: resnap_path,
                            result: Err(SftpError::Protocol(
                                "The edit snapshot is no longer available; please save the file again."
                                    .into(),
                            )),
                        });
                        return;
                    }
                }
            };
            let result = edit::upload_from_edit(
                &client,
                &remote_path,
                &upload_path,
                use_hash,
                baseline,
                Some(expected_remote_snapshot),
                resume_key,
                ctl_task,
            )
            .await;
            let _ = tx.unbounded_send(Msg::EditUploaded {
                id,
                epoch,
                stamp: use_stamp,
                hash: use_hash,
                snapshot_path: upload_path,
                result,
            });
        }) {
            Ok(handle) => self.edits.register_upload(id, epoch, stamp, ctl, handle),
            Err(_) => {
                let _ = std::fs::remove_file(&snapshot_path);
                if let Some(s) = self.edits.find_by_id_mut(id)
                    && s.epoch == epoch
                {
                    s.in_flight = false;
                    if let Some(old_c) = s.conflict.take() {
                        let _ = std::fs::remove_file(&old_c.snapshot_path);
                    }
                    let name = s.display_name.clone();
                    self.toast(
                        ToastLevel::Error,
                        format!("Could not start upload for {name}."),
                        cx,
                    );
                }
            }
        }
    }

    fn stop_all_edits(&mut self, cx: &mut Context<Self>) {
        self.halt_edit_watch(cx);
        let stop = self.edits.stop_all();
        self.clean_stopped_edits(stop, cx);
    }

    fn halt_edit_watch(&mut self, cx: &mut Context<Self>) {
        self.edit_watch = None;
        self.edit_poll_busy = false;
        self.edit_poll_epoch = self.edit_poll_epoch.wrapping_add(1);
        self.close_all_edit_conflict_dialogs(cx);
    }

    /// Stop every edit; a file the server does not have goes to the kept folder, and the toast
    /// says which files and where.
    fn stop_edits_keeping_unsent(&mut self, lead: &str, cx: &mut Context<Self>) {
        let had_active = !self.edits.is_empty();
        self.halt_edit_watch(cx);
        let (stop, report) = self.edits.stop_all_keeping(std::time::SystemTime::now());
        self.clean_stopped_edits(stop, cx);
        if !had_active {
            return;
        }
        let text = edit::stopped_text(lead, &report);
        match report.dir {
            Some(dir) => {
                edit::mark_announced(&dir);
                cx.emit(FilesEvent::App(AppRequest::ToastOpenFolder(
                    ToastLevel::Warning,
                    text,
                    dir,
                )))
            }
            None => {
                let level = if report.failed.is_empty() {
                    ToastLevel::Info
                } else {
                    ToastLevel::Warning
                };
                self.toast(level, text, cx);
            }
        }
    }

    /// "Stop editing": asks first when a file has changes the server does not have.
    fn stop_editing_clicked(&mut self, cx: &mut Context<Self>) {
        let unsent = self.edits.unsent_files();
        if edit::stop_plan(unsent.len()) == edit::StopPlan::JustStop {
            self.stop_all_edits(cx);
            self.toast(
                ToastLevel::Info,
                "Stopped local editing. Removed temporary files.".into(),
                cx,
            );
            return;
        }
        let names: Vec<String> = unsent.iter().map(|(n, _)| n.clone()).collect();
        let this_keep = cx.weak_entity();
        let this_drop = cx.weak_entity();
        let discard_names = names.join(", ");
        let asked_names = names.clone();
        let spec = ConfirmSpec {
            title: "Stop editing with changes not uploaded?".into(),
            message: format!(
                "The server does not have your latest changes to {}: {}. Keep a copy in the kept folder, or discard them?",
                if names.len() == 1 {
                    "this file"
                } else {
                    "these files"
                },
                names.join(", ")
            ),
            confirm_label: "Keep copy and stop".into(),
            cancel_label: None,
            danger: false,
            starts_on_confirm: true,
            unattended: false,
            quiet_period: false,
            alt: Some(crate::app::ConfirmAlt {
                label: "Discard changes".into(),
                then: Rc::new(move |_w, cx| {
                    let names = discard_names.clone();
                    let asked: Vec<String> = asked_names.clone();
                    let _ = this_drop.update(cx, |v, cx| {
                        // More was saved since the question: ask again about what is there now.
                        let now: Vec<String> =
                            v.edits.unsent_files().into_iter().map(|(n, _)| n).collect();
                        if now != asked {
                            v.stop_editing_clicked(cx);
                            return;
                        }
                        v.stop_all_edits(cx);
                        v.toast(
                            ToastLevel::Warning,
                            format!(
                                "Stopped local editing. Discarded changes not uploaded: {names}."
                            ),
                            cx,
                        );
                    });
                }),
            }),
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let _ = this_keep.update(cx, |v, cx| {
                    v.stop_edits_keeping_unsent("Stopped local editing.", cx)
                });
            }),
        };
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))));
    }

    fn clean_stopped_edits(&mut self, stop: edit::StopOutcome, cx: &mut Context<Self>) {
        if stop.old_session_dir.is_some() || !stop.upload_handles.is_empty() {
            let old_dir = stop.old_session_dir.clone();
            let root = stop.edit_tmp_root.clone();
            let handles = stop.upload_handles;
            if runtime::spawn(async move {
                if !handles.is_empty() {
                    let _ =
                        tokio::time::timeout(SHUTDOWN_BOUND, futures::future::join_all(handles))
                            .await;
                }
                if let Some(dir) = old_dir {
                    let _ = tokio::task::spawn_blocking(move || {
                        edit::cleanup_session_dir(&dir, &root);
                    })
                    .await;
                }
            })
            .is_err()
                && let Some(dir) = stop.old_session_dir
            {
                let root = stop.edit_tmp_root;
                cx.background_executor()
                    .spawn(async move { edit::cleanup_session_dir(&dir, &root) })
                    .detach();
            }
        }
        cx.notify();
    }

    fn active_edits_bar(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sessions = self.edits.sessions();
        if sessions.is_empty() {
            return None;
        }
        let any_unsent = sessions.iter().any(|s| {
            matches!(
                s.state(),
                edit::EditState::NotUploaded(_) | edit::EditState::Conflict
            )
        });
        // Files that need attention come first; the tooltip lists every file.
        let entries = edit::bar_order(
            sessions
                .iter()
                .map(|s| (s.display_name.clone(), s.state()))
                .collect(),
        );
        let tip = edit::bar_tooltip(&entries);
        let label = if sessions.len() == 1 {
            format!(
                "Editing locally: {} ({})",
                entries[0].0,
                entries[0].1.label()
            )
        } else {
            let names: Vec<String> = entries
                .iter()
                .take(3)
                .map(|(n, s)| format!("{n} ({})", s.label()))
                .collect();
            let suffix = if sessions.len() > 3 { ", ..." } else { "" };
            format!(
                "Editing {} files locally: {}{}",
                sessions.len(),
                names.join(", "),
                suffix
            )
        };
        Some(
            div()
                .id("files-active-edits")
                .hbox_center()
                .gap(px(8.0))
                .px(px(8.0))
                .h(px(24.0))
                .flex_none()
                .bg(hsla(p.panel))
                .border_t_1()
                .border_color(hsla(p.border))
                .text_size(px(T_CAPTION))
                .text_color(hsla(if any_unsent { p.warn } else { p.text_dim }))
                .child(
                    div()
                        .id("files-active-edits-list")
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .child(label)
                        .tooltip(crate::ui::tooltip::tooltip(tip, *p)),
                )
                .children(
                    sessions
                        .iter()
                        .any(|s| {
                            s.state()
                                == edit::EditState::NotUploaded(edit::UnsentReason::ProdLocked)
                        })
                        .then(|| {
                            small_btn(
                                "files-upload-prod",
                                "Upload to Production...",
                                SmallBtnStyle::Toolbar(true),
                                p,
                                cx.listener(|this, _e: &ClickEvent, _w, cx| {
                                    this.ask_first_held_edit(cx);
                                }),
                            )
                        }),
                )
                .child(small_btn(
                    "files-stop-editing",
                    "Stop editing",
                    SmallBtnStyle::Toolbar(true),
                    p,
                    cx.listener(|this, _e: &ClickEvent, _w, cx| {
                        this.stop_editing_clicked(cx);
                    }),
                ))
                .into_any_element(),
        )
    }

    // ------------------------------------------------------------ transfers

    /// Open the transfer list because something started or failed. A docked browser leaves it as
    /// the user set it: its transfers are in the strip under the list they go to (the list's
    /// header line, with Cancel all and Clear, stays).
    fn open_panel_by_itself(&mut self) {
        if self.docked.is_none() {
            self.panel_open = true;
        }
    }

    /// Record a finished transfer's report on the board and count Compare & Sync skips without
    /// finalizing the batch yet (used by `resync_from_queue` so every transfer in a lagged batch
    /// is counted before its summary toast fires).
    fn record_transfer_report(&mut self, id: TransferId, result: Option<&TransferResult>) {
        if let Some(r) = result {
            if matches!(
                r,
                TransferResult::File(FileOutcome::Skipped(SkipReason::ChangedSinceScan))
            ) && let Some(n) = self
                .batch_of
                .get(&id)
                .and_then(|b| self.compare_batches.get_mut(b))
            {
                *n += 1;
            }
            self.board.add_report(id, r);
        }
    }

    /// A transfer reached an end state and its result (if the queue still has it) is known: the board
    /// takes the report first, then a Compare & Sync batch it was the last of is looked at (so the
    /// transfer that ends the batch is counted too).
    fn finished_transfer(
        &mut self,
        id: TransferId,
        result: Option<&TransferResult>,
        cx: &mut Context<Self>,
    ) {
        self.record_transfer_report(id, result);
        if let Some(b) = self.batch_of.get(&id).copied() {
            self.note_compare_batch_end(b, cx);
        }
    }

    /// A Compare & Sync batch whose last transfer ended: one toast for the copies left alone because their
    /// destination changed after the scan (deletes have their own).
    fn note_compare_batch_end(&mut self, batch: u64, cx: &mut Context<Self>) {
        if self.board.batch_live(batch) {
            return;
        }
        if let Some(n) = self.compare_batches.remove(&batch)
            && n > 0
        {
            self.toast(ToastLevel::Warning, compare::changed_since_scan_text(n), cx);
        }
    }
    /// A new batch (one user action) whose transfers show under `route`.
    fn new_batch(&mut self, route: StripRoute) -> u64 {
        self.prune_batch_routes();
        self.batch_seq += 1;
        self.batch_routes.insert(self.batch_seq, route);
        self.flight_batch_started(self.batch_seq);
        self.batch_seq
    }

    /// Forget the routes of batches with no row left (the newest is kept: a question about it
    /// may still be open; an older one asked about carries its route along, `download_merge`).
    fn prune_batch_routes(&mut self) {
        let newest = self.batch_seq;
        let rows = &self.board.rows;
        self.batch_routes
            .retain(|b, _| *b == newest || rows.iter().any(|r| r.batch == *b));
    }

    /// The list a transfer of `batch` shows under (this browser's own list for a batch it does
    /// not know, which does not happen: every batch is made by `new_batch`).
    fn route_of_batch(&self, batch: u64) -> StripRoute {
        self.batch_routes
            .get(&batch)
            .copied()
            .unwrap_or(self.list_route)
    }

    fn options(&self) -> TransferOptions {
        TransferOptions {
            // Safe by default: an existing file is asked about, never replaced unasked.
            conflict: ConflictPolicy::Ask,
            resume_key: self.resume_key.clone(),
            // For the end-to-end scripts: a transfer slow enough to be paused and cancelled.
            rate_limit: crate::update::hooks::files_rate_limit(),
            ..TransferOptions::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue(
        &mut self,
        batch: u64,
        direction: Direction,
        label: String,
        source: Location,
        destination: Location,
        dest: ops::DestInfo,
        cx: &mut Context<Self>,
    ) {
        if let Err(msg) = self.enqueue_with_ledger(
            batch,
            direction,
            label.clone(),
            source,
            destination,
            dest,
            None,
            None,
            cx,
        ) {
            self.toast(
                ToastLevel::Warning,
                format!("\"{label}\" was not queued: {msg}"),
                cx,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_with_ledger(
        &mut self,
        batch: u64,
        direction: Direction,
        label: String,
        source: Location,
        destination: Location,
        dest: ops::DestInfo,
        existing_ledger: Option<(String, i64, u64)>,
        checkpoint: Option<ResumeCheckpoint>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let mut options = self.options();
        options.resume_checkpoint = checkpoint;
        let spec = TransferSpec {
            source,
            destination,
            options,
            priority: 0,
        };
        self.enqueue_spec_with_ledger(batch, direction, label, spec, dest, existing_ledger, cx)
    }

    fn enqueue_spec(
        &mut self,
        batch: u64,
        direction: Direction,
        label: String,
        spec: TransferSpec,
        dest: ops::DestInfo,
        cx: &mut Context<Self>,
    ) {
        if let Err(msg) =
            self.enqueue_spec_with_ledger(batch, direction, label.clone(), spec, dest, None, cx)
        {
            self.toast(
                ToastLevel::Warning,
                format!("\"{label}\" was not queued: {msg}"),
                cx,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_spec_with_ledger(
        &mut self,
        batch: u64,
        direction: Direction,
        label: String,
        spec: TransferSpec,
        dest: ops::DestInfo,
        existing_ledger: Option<(String, i64, u64)>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let is_dir = dest.is_dir;
        let (local_path, remote_path) = match (&spec.source, &spec.destination) {
            (Location::Remote(_, r), Location::Local(l)) => (
                l.display().to_string(),
                String::from_utf8_lossy(r.as_bytes()).into_owned(),
            ),
            (Location::Local(l), Location::Remote(_, r)) => (
                l.display().to_string(),
                String::from_utf8_lossy(r.as_bytes()).into_owned(),
            ),
            _ => (String::new(), String::new()),
        };
        match self.queue.enqueue(spec) {
            Ok(id) => {
                let route = self.route_of_batch(batch);
                self.board.add(
                    Row::new(id, batch, label, direction)
                        .with_dest(dest.folder_text(), dest.name())
                        .with_route(route),
                );
                self.batch_of.insert(id, batch);
                self.dests.insert(id, dest);
                self.flight_batch_started(batch);
                if !self.private && !crate::app::is_temporary(cx) {
                    if self.ledger_store.is_none() {
                        self.ledger_store = crate::app::services(cx).map(|s| s.store().clone());
                    }
                    let (ledger_id, created_at, write_seq) = existing_ledger.unwrap_or_else(|| {
                        (
                            format!("sftp:{}", nekoterm_store::util::new_id()),
                            nekoterm_store::util::now_ms(),
                            0,
                        )
                    });
                    self.ledger_meta.insert(
                        id,
                        SftpLedgerMeta {
                            ledger_id,
                            local_path,
                            remote_path,
                            is_dir,
                            write_seq,
                            created_at,
                            last_saved: None,
                        },
                    );
                    self.persist_ledger_row(id, true, cx);
                }
                self.open_panel_by_itself();
                self.sync_transfers_event(cx);
                Ok(())
            }
            Err(e) => Err(plain_error(&e)),
        }
    }

    fn persist_ledger_row(&mut self, id: TransferId, force: bool, cx: &mut Context<Self>) {
        if self.private || crate::app::is_temporary(cx) {
            return;
        }
        let Some(row) = self.board.row(id) else {
            return;
        };
        let Some(meta) = self.ledger_meta.get_mut(&id) else {
            return;
        };
        if !force
            && meta
                .last_saved
                .is_some_and(|t| t.elapsed() < LEDGER_PROGRESS_INTERVAL)
        {
            return;
        }
        meta.last_saved = Some(Instant::now());
        meta.write_seq = meta.write_seq.saturating_add(1);
        let status = match row.state {
            RowState::Queued | RowState::Running | RowState::Retrying => {
                nekoterm_store::TransferStatus::Active
            }
            RowState::Paused | RowState::WaitingForAnswer => nekoterm_store::TransferStatus::Paused,
            RowState::Completed if row.skipped.is_some() => nekoterm_store::TransferStatus::Skipped,
            RowState::Completed => nekoterm_store::TransferStatus::Completed,
            RowState::Failed => nekoterm_store::TransferStatus::Failed,
            RowState::Cancelled => nekoterm_store::TransferStatus::Cancelled,
        };
        let cp = if meta.is_dir
            || matches!(
                status,
                nekoterm_store::TransferStatus::Completed
                    | nekoterm_store::TransferStatus::Skipped
                    | nekoterm_store::TransferStatus::Cancelled
            ) {
            None
        } else {
            self.queue.checkpoint(id)
        };
        let (done_bytes, partial_name, checkpoint_acked, local_dev, local_ino) =
            checkpoint_fields_for_ledger(meta.is_dir, row.bytes_done, cp.as_ref());
        let entry = nekoterm_store::TransferLedgerEntry {
            id: meta.ledger_id.clone(),
            protocol: nekoterm_store::TransferProtocol::Sftp,
            direction: match row.direction {
                Direction::Download => nekoterm_store::TransferDirection::Download,
                Direction::Upload => nekoterm_store::TransferDirection::Upload,
            },
            host_key: self.pin_state.host_key().unwrap_or("").to_string(),
            host_label: self.host.clone(),
            name: row.name.clone(),
            local_path: meta.local_path.clone(),
            remote_path: meta.remote_path.clone(),
            total_bytes: row.bytes_total,
            done_bytes,
            checkpoint_acked,
            is_dir: meta.is_dir,
            status,
            error_text: match (&row.error, row.skipped) {
                (Some(e), _) => e.clone(),
                (None, Some(kind)) => crate::transfers_view::skip_error_text(kind)
                    .unwrap_or_default()
                    .to_string(),
                _ => String::new(),
            },
            partial_name,
            local_dev,
            local_ino,
            write_seq: meta.write_seq,
            created_at: meta.created_at,
            updated_at: nekoterm_store::util::now_ms(),
        };
        let id = entry.id.clone();
        crate::app::with_store(
            cx,
            move |svc| crate::lasting_status::ledger_write(svc.store().upsert_transfer(&entry)),
            move |_, ok, cx| {
                if let Some(ok) = ok {
                    crate::lasting_status::ledger_outcome(cx, &id, ok);
                }
            },
        );
    }

    fn download_selected(&mut self, cx: &mut Context<Self>) {
        let items: Vec<(Vec<u8>, FileType)> = self
            .sel
            .entries_in_order(&self.listing)
            .into_iter()
            .map(|e| (e.raw.to_vec(), e.kind))
            .collect();
        if items.is_empty() {
            self.toast(
                ToastLevel::Info,
                "Select what to download first.".into(),
                cx,
            );
            return;
        }
        let from = self.cwd.clone();
        // The list the button was pressed in, as it was then.
        let route = self.list_route;
        self.pick_folder(
            "Download here",
            "Folder on this computer to save into:",
            Box::new(move |v, mut dirs, cx| {
                if let Some(dir) = dirs.pop() {
                    v.download_to(from, items, dir, route, cx)
                }
            }),
            cx,
        );
    }

    /// Queue the downloads of one action. What is at each local name is looked at first off the UI
    /// thread (the link itself, never where it points): a link is refused, a folder that would be
    /// merged into is asked about once, anything else goes on to the engine (which asks about an
    /// existing file).
    pub(super) fn download_to(
        &mut self,
        from: RemotePath,
        items: Vec<(Vec<u8>, FileType)>,
        dir: PathBuf,
        route: StripRoute,
        cx: &mut Context<Self>,
    ) {
        self.download_to_inner(from, items, dir, route, false, cx);
    }

    fn download_to_inner(
        &mut self,
        from: RemotePath,
        items: Vec<(Vec<u8>, FileType)>,
        dir: PathBuf,
        route: StripRoute,
        reveal_after: bool,
        cx: &mut Context<Self>,
    ) {
        let plan_gen = self.download_plan_gen;
        let attach_epoch = self.attach_epoch;
        let dir_bg = dir.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    if !dir_bg.is_dir() {
                        return None;
                    }
                    let mut warnings: Vec<String> = Vec::new();
                    let mut proceed: Vec<(Vec<u8>, FileType, PathBuf, String)> = Vec::new();
                    let mut merge: Vec<(Vec<u8>, FileType, PathBuf)> = Vec::new();
                    for (raw, kind) in items {
                        let label = safe_text(&raw);
                        let local = match sanitize_component(&raw, LocalNameRules::native()) {
                            Ok(n) => dir_bg.join(n.name),
                            Err(_) => {
                                warnings.push(format!(
                                    "\"{label}\" has a name that cannot be used on this computer, so it was not downloaded."
                                ));
                                continue;
                            }
                        };
                        match dest::plan_download(kind, &dest::inspect(&local), &label) {
                            dest::Plan::Proceed => proceed.push((raw, kind, local, label)),
                            dest::Plan::AskMerge => merge.push((raw, kind, local)),
                            dest::Plan::Refuse(why) => warnings.push(why),
                        }
                    }
                    Some((warnings, proceed, merge))
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                if v.shutting_down
                    || v.download_plan_gen != plan_gen
                    || v.attach_epoch != attach_epoch
                {
                    return;
                }
                let Some((warnings, proceed, merge)) = outcome else {
                    v.toast(
                        ToastLevel::Warning,
                        format!("\"{}\" is not a folder.", dir.display()),
                        cx,
                    );
                    return;
                };
                v.last_dir = Some(dir.clone());
                let batch = v.new_batch(route);
                if reveal_after && (!proceed.is_empty() || !merge.is_empty()) {
                    v.reveal_on_download_batch = Some((batch, dir));
                }
                for why in warnings {
                    v.toast(ToastLevel::Warning, why, cx);
                }
                for (raw, kind, local, label) in proceed {
                    v.enqueue_download(batch, &from, raw, kind, local, label, cx);
                }
                if !merge.is_empty() {
                    let names: Vec<String> = merge.iter().map(|(r, _, _)| safe_text(r)).collect();
                    let (title, message) = dest::merge_question(&names);
                    let this = cx.weak_entity();
                    let spec = dialogs::merge_confirm_spec(
                        title,
                        message,
                        Rc::new(move |_w, cx| {
                            let (from, merge) = (from.clone(), merge.clone());
                            let _ = this.update(cx, |v, cx| {
                                v.download_merge(batch, route, from, merge, cx)
                            });
                        }),
                    );
                    cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The answer to the merge question was yes. The names are looked at again off the UI thread:
    /// a link may have replaced the folder while the question was open.
    fn download_merge(
        &mut self,
        batch: u64,
        route: StripRoute,
        from: RemotePath,
        items: Vec<(Vec<u8>, FileType, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        let plan_gen = self.download_plan_gen;
        let attach_epoch = self.attach_epoch;
        cx.spawn(async move |this, cx| {
            let (warnings, proceed) = cx
                .background_executor()
                .spawn(async move {
                    let mut warnings: Vec<String> = Vec::new();
                    let mut proceed: Vec<(Vec<u8>, FileType, PathBuf, String)> = Vec::new();
                    for (raw, kind, local) in items {
                        let label = safe_text(&raw);
                        match dest::plan_download(kind, &dest::inspect(&local), &label) {
                            dest::Plan::Proceed | dest::Plan::AskMerge => {
                                proceed.push((raw, kind, local, label))
                            }
                            dest::Plan::Refuse(why) => warnings.push(why),
                        }
                    }
                    (warnings, proceed)
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                if v.shutting_down
                    || v.download_plan_gen != plan_gen
                    || v.attach_epoch != attach_epoch
                {
                    return;
                }
                // Its route may have been forgotten while the question was open.
                v.batch_routes.entry(batch).or_insert(route);
                for why in warnings {
                    v.toast(ToastLevel::Warning, why, cx);
                }
                for (raw, kind, local, label) in proceed {
                    v.enqueue_download(batch, &from, raw, kind, local, label, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_download(
        &mut self,
        batch: u64,
        from: &RemotePath,
        raw: Vec<u8>,
        kind: FileType,
        local: PathBuf,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let info = ops::DestInfo {
            at: ops::Where::Local(local.clone()),
            is_dir: kind == FileType::Dir,
        };
        let spec = TransferSpec {
            source: Location::Remote(self.ep, from.join(&raw)),
            destination: Location::Local(local),
            options: self.options(),
            priority: 0,
        };
        self.enqueue_spec(batch, Direction::Download, label, spec, info, cx);
    }

    fn upload_paths(
        &mut self,
        into: RemotePath,
        paths: Vec<PathBuf>,
        route: StripRoute,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        // Dropped on a pane that is offline, or has not listed a folder yet: say why nothing happened.
        if self.link != Link::Up {
            self.toast(
                ToastLevel::Warning,
                "The connection is down, so nothing was uploaded.".into(),
                cx,
            );
            return;
        }
        if into.is_empty() {
            self.toast(
                ToastLevel::Warning,
                "No folder is shown yet, so nothing was uploaded. Wait for the listing.".into(),
                cx,
            );
            return;
        }
        let batch = self.new_batch(route);
        for p in paths {
            let Some(name) = p.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                self.toast(
                    ToastLevel::Warning,
                    format!("\"{}\" has no name, so it was not uploaded.", p.display()),
                    cx,
                );
                continue;
            };
            if check_new_name(&name).is_err() {
                self.toast(
                    ToastLevel::Warning,
                    format!(
                        "\"{}\" has a name the server cannot take.",
                        safe_text(name.as_bytes())
                    ),
                    cx,
                );
                continue;
            }
            let remote = into.join(name.as_bytes());
            let info = ops::DestInfo {
                at: ops::Where::Remote(remote.clone()),
                is_dir: p.is_dir(),
            };
            self.enqueue(
                batch,
                Direction::Upload,
                safe_text(name.as_bytes()),
                Location::Local(p),
                Location::Remote(self.ep, remote),
                info,
                cx,
            );
        }
        cx.notify();
    }

    /// The platform's picker; where there is none (no portal, a headless session) a typed path.
    fn pick_folder(
        &mut self,
        prompt: &'static str,
        label: &'static str,
        then: FolderCb,
        cx: &mut Context<Self>,
    ) {
        self.pick(true, false, prompt, label, then, cx);
    }

    fn pick(
        &mut self,
        directories: bool,
        multiple: bool,
        prompt: &'static str,
        label: &'static str,
        then: FolderCb,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple,
            prompt: Some(prompt.into()),
        });
        cx.spawn(async move |this, cx| {
            let answer = rx.await;
            let _ = this.update(cx, |v, cx| match answer {
                Ok(Ok(Some(paths))) if !paths.is_empty() => then(v, paths, cx),
                // Cancelled in the picker: nothing to do.
                Ok(Ok(_)) => {}
                // No picker here: ask for the path in the app's own dialog.
                _ => v.typed_path(label, then, cx),
            });
        })
        .detach();
    }

    fn typed_path(&mut self, label: &'static str, then: FolderCb, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let cell: Rc<RefCell<Option<FolderCb>>> = Rc::new(RefCell::new(Some(then)));
        let initial = self
            .last_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .or_else(|| nekoterm_core::platform::home_dir().map(|h| h.display().to_string()))
            .unwrap_or_default();
        self.prompt(
            PromptSpec {
                title: "Choose a path".into(),
                label: label.into(),
                initial,
                allow_empty: false,
                shown: None,
                confirm_label: "OK".into(),
                then: Rc::new(move |text, _w, cx| {
                    let path = expand_home(text.trim());
                    let cb = cell.borrow_mut().take();
                    if let Some(cb) = cb {
                        let _ = this.update(cx, |v, cx| cb(v, vec![path], cx));
                    }
                }),
            },
            cx,
        );
    }

    fn upload_files_picker(&mut self, cx: &mut Context<Self>) {
        let into = self.cwd.clone();
        let route = self.list_route;
        self.pick(
            false,
            true,
            "Upload",
            "Path of a file on this computer to upload:",
            Box::new(move |v, ps, cx| v.upload_checked(into, ps, route, cx)),
            cx,
        );
    }

    fn upload_folder_picker(&mut self, cx: &mut Context<Self>) {
        let into = self.cwd.clone();
        let route = self.list_route;
        self.pick(
            true,
            false,
            "Upload",
            "Path of a folder on this computer to upload:",
            Box::new(move |v, ps, cx| v.upload_checked(into, ps, route, cx)),
            cx,
        );
    }

    fn upload_checked(
        &mut self,
        into: RemotePath,
        paths: Vec<PathBuf>,
        route: StripRoute,
        cx: &mut Context<Self>,
    ) {
        let mut ok = Vec::new();
        for p in paths {
            if p.exists() {
                ok.push(p);
            } else {
                self.toast(
                    ToastLevel::Warning,
                    format!("\"{}\" does not exist.", p.display()),
                    cx,
                );
            }
        }
        if let Some(d) = ok.first().and_then(|p| p.parent()) {
            self.last_dir = Some(d.to_path_buf());
        }
        self.upload_paths(into, ok, route, cx);
    }

    /// What the user did to a transfer ends the attempt a "do the same for this batch" answer was
    /// given in: the next question is asked again.
    fn forget_answers_of(&mut self, id: TransferId) {
        if let Some(b) = self.batch_of.get(&id).copied() {
            self.answers.end_batch(b);
        }
    }

    fn pause(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.forget_answers_of(id);
        self.queue.pause(id);
        cx.notify();
    }

    fn resume(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.forget_answers_of(id);
        self.queue.resume(id);
        cx.notify();
    }

    fn cancel(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.forget_answers_of(id);
        self.queue.cancel(id);
        cx.notify();
    }

    fn cancel_all(&mut self, cx: &mut Context<Self>) {
        self.answers = BatchAnswers::default();
        self.queue.cancel_all();
        cx.notify();
    }

    fn retry(&mut self, id: TransferId, cx: &mut Context<Self>) {
        let Some(old) = self.board.row(id).cloned() else {
            return;
        };
        // The one door for a retry (the Files pane's button and the Transfers view): a row whose
        // partial files are being removed is not requeued over them.
        if !old.can_retry() {
            return;
        }
        match self.queue.requeue(id) {
            Ok(new) => {
                // A retry is a new run with its own questions: its own batch, so an answer given
                // for the first run does not decide for it.
                self.answers.end_batch(old.batch);
                // The retry still belongs to the terminal the first run was started from.
                // None too: a first run with no terminal does not gain one by being retried.
                let first = self.flight_batches.get(&old.batch).map(|b| b.owner);
                let batch = self.new_batch(old.route);
                if let (Some(owner), Some(b)) = (first, self.flight_batches.get_mut(&batch)) {
                    b.owner = owner;
                }
                let row = old.retried(new, batch);
                self.board.replace(id, row);
                self.batch_of.remove(&id);
                self.batch_of.insert(new, batch);
                if let Some(d) = self.dests.remove(&id) {
                    self.dests.insert(new, d);
                }
                if let Some(mut m) = self.ledger_meta.remove(&id) {
                    m.last_saved = None;
                    self.ledger_meta.insert(new, m);
                    self.persist_ledger_row(new, true, cx);
                }
                self.queue.forget(id);
                self.sync_transfers_event(cx);
            }
            Err(e) => self.toast(
                ToastLevel::Warning,
                format!("\"{}\" could not be retried: {}", old.name, plain_error(&e)),
                cx,
            ),
        }
        cx.notify();
    }

    /// Clear one finished row. A failed transfer keeps its partial files for a retry, so they are
    /// removed first (bounded; the row says so, and says what is left if it cannot).
    fn dismiss(&mut self, id: TransferId, cx: &mut Context<Self>) {
        let Some(r) = self.board.row(id) else { return };
        if !r.state.is_finished() || r.cleaning() {
            return;
        }
        if r.has_partial_files() {
            self.start_sweep(id, cx);
        } else {
            self.board.rows.retain(|r| r.id != id);
            self.queue.forget(id);
            self.batch_of.remove(&id);
            self.dests.remove(&id);
            self.ledger_meta.remove(&id);
            crate::stats::trace(&format!("files-row-cleared id={}", id.0));
        }
        self.sync_transfers_event(cx);
        cx.notify();
    }

    fn clear_finished(&mut self, cx: &mut Context<Self>) {
        let to_sweep = self.board.to_sweep();
        self.start_sweeps(to_sweep, cx);
        for id in self.board.clear_finished() {
            self.queue.forget(id);
            self.batch_of.remove(&id);
            self.dests.remove(&id);
            self.ledger_meta.remove(&id);
            crate::stats::trace(&format!("files-row-cleared id={}", id.0));
        }
        self.sync_transfers_event(cx);
        cx.notify();
    }

    /// Remove the partial files of a failed transfer directly from its ledger without requeuing
    /// or re-running the transfer, then inspect the destination for anything left over.
    fn start_sweep(&mut self, id: TransferId, cx: &mut Context<Self>) {
        self.start_sweeps(vec![id], cx);
    }

    /// Serialize `clean_failed` + `wait_cleaned` across `ids` in one task so overlapping failed
    /// transfers do not conflict with each other on `other.cleaning` (while still refusing with
    /// `Conflict` against genuinely active transfers), then inspect destinations for leftovers.
    fn start_sweeps(&mut self, ids: Vec<TransferId>, cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        let mut items = Vec::with_capacity(ids.len());
        for &id in &ids {
            self.board.sweeping(id);
            items.push((id, self.dests.get(&id).cloned()));
        }
        let (q, tx) = (self.queue.clone(), self.tx.clone());
        let client = self.slot.get();
        let spawned = runtime::spawn(async move {
            for (id, _) in &items {
                if q.clean_failed(*id).is_ok() {
                    let _ = tokio::time::timeout(SWEEP_BOUND, q.wait_cleaned(*id)).await;
                }
            }
            for (id, info) in items {
                let result = match &info {
                    Some(i) => {
                        ops::leftovers_within(SWEEP_BOUND, ops::find_leftovers(i, client.clone()))
                            .await
                    }
                    None => Ok(Vec::new()),
                };
                let _ = tx.unbounded_send(Msg::Swept { id, result });
            }
        });
        if spawned.is_err() {
            for id in ids {
                self.board.swept(
                    id,
                    Some(
                        "Partly copied files may still be left (the clean-up could not start)."
                            .into(),
                    ),
                );
            }
        }
        cx.notify();
    }

    /// Ask the queue whether the clean-up of a cancelled transfer is running: it answers at once
    /// when none was started (the run had already removed its own partial file).
    fn ask_cleaned(&self, id: TransferId) {
        let (q, tx) = (self.queue.clone(), self.tx.clone());
        let _ = runtime::spawn(async move {
            q.wait_cleaned(id).await;
            let _ = tx.unbounded_send(Msg::Cleaned(id));
        });
    }

    fn prune_finished_history(&mut self) {
        for id in self.board.trim_finished() {
            self.queue.forget(id);
            self.batch_of.remove(&id);
            self.dests.remove(&id);
            self.ledger_meta.remove(&id);
        }
    }

    // ------------------------------------------------------------ queue events

    fn on_queue_event(&mut self, ev: QueueEvent, cx: &mut Context<Self>) {
        match &ev {
            QueueEvent::Conflict {
                id,
                attempt,
                request,
            } => {
                // After `QueueEvent::Lagged`, a buffered Conflict event may drain after the user
                // already answered or the engine already withdrew it during `resync_from_queue`.
                if !request.is_open() || !self.queue.is_conflict_open(request.request_id) {
                    return;
                }
                let batch = self.batch_of.get(id).copied();
                let is_upload = self
                    .board
                    .row(*id)
                    .is_some_and(|r| r.direction == Direction::Upload);
                let cached = batch
                    .and_then(|b| self.answers.get(b, *attempt))
                    .filter(|d| {
                        !(self.prod_lock.is_some()
                            && is_upload
                            && d.action == nekoterm_core::ssh::sftp::ConflictAction::Overwrite)
                    });
                if let Some(d) = cached {
                    request.answer(d);
                } else {
                    self.conflicts.push(Pending {
                        transfer: *id,
                        attempt: *attempt,
                        request_id: request.request_id,
                        request: request.clone(),
                    });
                    self.show_next_conflict(cx);
                }
                return;
            }
            QueueEvent::ConflictClosed { request_id, .. } => {
                if self.conflicts.closed(*request_id) {
                    self.close_conflict_dialog(cx);
                }
                self.show_next_conflict(cx);
                return;
            }
            QueueEvent::Lagged { .. } => {
                self.resync_from_queue(cx);
                return;
            }
            _ => {}
        }
        let applied = self.board.apply(&ev);
        // Interrupted attempts (waiting for answer, paused, cancelled, failed, retrying) drop the
        // attempt's batch answer; completed transfers keep it alive for sibling files until the
        // whole batch ends.
        match &ev {
            QueueEvent::State {
                id,
                state:
                    TransferState::WaitingForAnswer { .. }
                    | TransferState::Paused
                    | TransferState::Cancelled
                    | TransferState::Failed { .. },
                attempt,
            }
            | QueueEvent::Retrying { id, attempt, .. } => {
                if let Some(b) = self.batch_of.get(id).copied() {
                    self.answers.end_attempt(b, *attempt);
                    if !self.board.batch_live(b) {
                        self.answers.end_batch(b);
                    }
                }
            }
            QueueEvent::State {
                id,
                state: TransferState::Completed,
                ..
            } => {
                if let Some(b) = self.batch_of.get(id).copied()
                    && !self.board.batch_live(b)
                {
                    self.answers.end_batch(b);
                }
            }
            _ => {}
        }
        if applied.changed {
            if let QueueEvent::State {
                id,
                state: TransferState::Cancelled,
                ..
            } = &ev
            {
                self.ask_cleaned(*id);
            }
            // The queue's `CleanedUp` event and the answer to `ask_cleaned` race: the board takes the
            // first and the other finds nothing to do. The row leaves the clean-up state either way, so
            // the trace line comes from both places (the end-to-end script waits on it).
            if let QueueEvent::CleanedUp { id } = &ev {
                crate::stats::trace(&format!("files-row-cleaned id={}", id.0));
            }
            // A finished transfer's report (failed files, links skipped, names changed).
            if let QueueEvent::State { id, state, .. } = &ev
                && state.is_terminal()
            {
                let r = self.queue.result(*id);
                self.record_transfer_flight(*id, r.as_ref(), cx);
                self.finished_transfer(*id, r.as_ref(), cx);
            }
            if let QueueEvent::State {
                id,
                state: TransferState::Completed,
                ..
            } = &ev
                && self
                    .board
                    .row(*id)
                    .is_some_and(|r| r.direction == Direction::Upload)
                && self.listing.state != LoadState::Loading
            {
                self.refresh(cx);
            }
            if let QueueEvent::State {
                id,
                state: TransferState::Completed,
                ..
            } = &ev
                && self
                    .board
                    .row(*id)
                    .is_some_and(|r| r.direction == Direction::Download)
                && let Some(ops::DestInfo {
                    at: ops::Where::Local(p),
                    ..
                }) = self.dests.get(id)
            {
                let dir = p.parent().unwrap_or(p).to_path_buf();
                cx.emit(FilesEvent::LocalChanged(dir));
            }
            if let QueueEvent::State { id, state, .. } = &ev
                && let Some((reveal_batch, _)) = &self.reveal_on_download_batch
                && self.batch_of.get(id) == Some(reveal_batch)
            {
                match state {
                    TransferState::Failed { .. } | TransferState::Cancelled => {
                        self.reveal_on_download_batch = None;
                    }
                    TransferState::Completed => {
                        let batch_id = *reveal_batch;
                        let all_done = self
                            .board
                            .rows
                            .iter()
                            .filter(|r| r.batch == batch_id)
                            .all(|r| matches!(r.state, RowState::Completed));
                        if all_done
                            && let Some((_, reveal_dir)) = self.reveal_on_download_batch.take()
                        {
                            cx.background_spawn(async move {
                                let _ = nekoterm_core::platform::open_in_file_manager(&reveal_dir);
                            })
                            .detach();
                        }
                    }
                    _ => {}
                }
            }
            if let QueueEvent::State {
                id,
                state: TransferState::Completed,
                ..
            } = &ev
                && let Some(r) = self.board.row(*id)
            {
                crate::stats::trace(&format!(
                    "files-transfer-done bytes={} elapsed_ms={}",
                    r.bytes_done,
                    r.elapsed.as_millis()
                ));
            }
        }
        if applied.failed_now {
            if let QueueEvent::State { id, .. } = &ev {
                crate::stats::trace(&format!("files-transfer-failed id={}", id.0));
            }
            self.attention = true;
            self.open_panel_by_itself();
            cx.emit(FilesEvent::Attention);
        }
        let may_finish_history = matches!(
            &ev,
            QueueEvent::State { state, .. } if state.is_terminal()
        ) || matches!(&ev, QueueEvent::CleanedUp { .. });
        if applied.changed {
            match &ev {
                QueueEvent::State { id, .. } | QueueEvent::Retrying { id, .. } => {
                    self.persist_ledger_row(*id, true, cx);
                }
                QueueEvent::Progress { id, .. } => {
                    self.persist_ledger_row(*id, false, cx);
                }
                _ => {}
            }
            if may_finish_history {
                self.prune_finished_history();
            }
            self.sync_transfers_event(cx);
            self.schedule_repaint(cx);
        } else {
            self.sync_transfers_event(cx);
        }
    }

    /// Reconcile ended attempts and newly terminal transfers from a lagged resync: every report is
    /// recorded before any Compare & Sync batch is finalized so no skipped copy in the batch is
    /// missed by its summary toast.
    fn reconcile_resync_terminal(
        &mut self,
        ended_attempts: &[(TransferId, u32)],
        newly_terminal: &[(TransferId, Option<TransferResult>)],
        cx: &mut Context<Self>,
    ) -> Vec<PathBuf> {
        let mut finished_batches: Vec<u64> = Vec::new();
        for &(id, attempt) in ended_attempts {
            if let Some(b) = self.batch_of.get(&id).copied() {
                self.answers.end_attempt(b, attempt);
                if !self.board.batch_live(b) {
                    self.answers.end_batch(b);
                    if !finished_batches.contains(&b) {
                        finished_batches.push(b);
                    }
                }
            }
        }
        let mut local_changed_dirs: Vec<PathBuf> = Vec::new();
        for (id, result) in newly_terminal {
            let id = *id;
            if let Some(b) = self.batch_of.get(&id).copied()
                && !self.board.batch_live(b)
            {
                self.answers.end_batch(b);
                if !finished_batches.contains(&b) {
                    finished_batches.push(b);
                }
            }
            self.record_transfer_report(id, result.as_ref());
            self.record_transfer_flight(id, result.as_ref(), cx);
            self.persist_ledger_row(id, true, cx);
            if self.board.row(id).is_some_and(|r| {
                r.direction == Direction::Download && r.state == RowState::Completed
            }) && let Some(ops::DestInfo {
                at: ops::Where::Local(p),
                ..
            }) = self.dests.get(&id)
            {
                let dir = p.parent().unwrap_or(p).to_path_buf();
                if !local_changed_dirs.contains(&dir) {
                    local_changed_dirs.push(dir);
                }
            }
        }
        for b in finished_batches {
            self.note_compare_batch_end(b, cx);
        }
        local_changed_dirs
    }

    /// Reconcile the transfer board and conflict queue against authoritative `TransferQueue` state
    /// after broadcast events were dropped (`QueueEvent::Lagged`).
    fn resync_from_queue(&mut self, cx: &mut Context<Self>) {
        let infos = self.queue.transfers();
        let outcome = self.board.resync(&infos, |id| self.queue.is_cleaning(id));
        for id in outcome.still_cleaning {
            self.ask_cleaned(id);
        }
        let newly_terminal: Vec<(TransferId, Option<TransferResult>)> = outcome
            .newly_terminal
            .into_iter()
            .map(|id| (id, self.queue.result(id)))
            .collect();
        let local_changed_dirs =
            self.reconcile_resync_terminal(&outcome.ended_attempts, &newly_terminal, cx);
        for dir in local_changed_dirs {
            cx.emit(FilesEvent::LocalChanged(dir));
        }
        if outcome.completed_uploads && self.listing.state != LoadState::Loading {
            self.refresh(cx);
        }
        if outcome.failed_now {
            self.attention = true;
            self.open_panel_by_itself();
            cx.emit(FilesEvent::Attention);
        }
        let mut live = Vec::new();
        for (id, attempt, request) in self.queue.pending_conflicts() {
            let batch = self.batch_of.get(&id).copied();
            let is_upload = self
                .board
                .row(id)
                .is_some_and(|r| r.direction == Direction::Upload);
            let cached = batch
                .and_then(|b| self.answers.get(b, attempt))
                .filter(|d| {
                    !(self.prod_lock.is_some()
                        && is_upload
                        && d.action == nekoterm_core::ssh::sftp::ConflictAction::Overwrite)
                });
            if let Some(d) = cached {
                request.answer(d);
            } else {
                live.push(Pending {
                    transfer: id,
                    attempt,
                    request_id: request.request_id,
                    request,
                });
            }
        }
        if self.conflicts.resync(live) {
            self.close_conflict_dialog(cx);
        }
        self.show_next_conflict(cx);
        self.sync_transfers_event(cx);
        if outcome.changed {
            self.schedule_repaint(cx);
        }
        cx.notify();
    }

    /// Progress arrives as often as the engine sends it; the screen is redrawn at most ten times
    /// a second for it. Other changes (a state, a failure) are drawn within the same window.
    fn schedule_repaint(&mut self, cx: &mut Context<Self>) {
        if self.repaint_pending {
            return;
        }
        self.repaint_pending = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REPAINT_EVERY).await;
            let _ = this.update(cx, |v, cx| {
                v.repaint_pending = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// The window that now hosts this view (a tab adopted by a window, or moved to another).
    pub fn set_host_window(&mut self, id: gpui::WindowId) {
        if self.host_window != Some(id) {
            self._path_blur = None;
        }
        self.host_window = Some(id);
    }

    fn show_next_conflict(&mut self, cx: &mut Context<Self>) {
        if self.conflict_dialog.is_some() {
            return;
        }
        // One dialog at a time over the whole window: an unlock or confirmation that is open
        // goes first; the question waits (the engine holds the transfer, and gives up on the
        // question only after minutes).
        if must_wait_for_modals(self.host_window, cx) {
            self.retry_conflict_later(cx);
            return;
        }
        let Some(p) = self.conflicts.next_to_show() else {
            return;
        };
        let more = self.conflicts.len().saturating_sub(1);
        let conflict = p.request.conflict.clone();
        let of = self
            .board
            .row(p.transfer)
            .map(|r| format!("{} {}", r.direction.arrow(), r.name))
            .unwrap_or_default();
        let is_upload = self
            .board
            .row(p.transfer)
            .is_some_and(|r| r.direction == Direction::Upload);
        let prod_lock = self.prod_lock.is_some() && is_upload;
        let dialog = cx.new(|cx| ConflictDialog::new(conflict, of, more, prod_lock, cx));
        let sub = cx.subscribe(&dialog, |this, _d, choice: &ConflictChoice, cx| {
            this.conflict_chosen(*choice, cx)
        });
        let focus = dialog.read(cx).focus_handle(cx);
        cx.emit(FilesEvent::App(AppRequest::Open(DialogKind::Custom {
            view: dialog.clone().into(),
            focus,
        })));
        self.conflict_dialog = Some((dialog, sub));
    }

    fn retry_conflict_later(&mut self, cx: &mut Context<Self>) {
        if self.conflict_retry {
            return;
        }
        self.conflict_retry = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let _ = this.update(cx, |v, cx| {
                v.conflict_retry = false;
                v.show_next_conflict(cx);
            });
        })
        .detach();
    }

    fn close_conflict_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some((d, _)) = self.conflict_dialog.take() {
            cx.emit(FilesEvent::App(AppRequest::CloseDialogOf(d.entity_id())));
        }
    }

    fn conflict_chosen(&mut self, choice: ConflictChoice, cx: &mut Context<Self>) {
        let Some(request_id) = self.conflicts.shown() else {
            return;
        };
        let dialog_prod_locked = self
            .conflict_dialog
            .as_ref()
            .is_some_and(|(d, _)| d.read(cx).is_prod_locked());
        if let Some(p) = self
            .conflicts
            .clone_shown()
            .filter(|p| p.request_id == request_id)
        {
            let is_upload = self
                .board
                .row(p.transfer)
                .is_some_and(|r| r.direction == Direction::Upload);
            if is_upload
                && choice.action == nekoterm_core::ssh::sftp::ConflictAction::Overwrite
                && dialogs::prod_lock_mid_dialog_aborted(
                    dialog_prod_locked,
                    self.prod_lock.is_some(),
                )
            {
                p.request.answer(ConflictDecision {
                    action: nekoterm_core::ssh::sftp::ConflictAction::Skip,
                    apply_to_all: false,
                });
                self.toast(
                    ToastLevel::Warning,
                    "Production lock became active; retry the action.".into(),
                    cx,
                );
                self.conflicts.closed(request_id);
                self.close_conflict_dialog(cx);
                self.show_next_conflict(cx);
                return;
            }
            let decision = ConflictDecision {
                action: choice.action,
                apply_to_all: choice.for_batch,
            };
            p.request.answer(decision);
            let allow_batch_remember = choice.for_batch
                && choice.action != nekoterm_core::ssh::sftp::ConflictAction::Cancel
                && !(self.prod_lock.is_some()
                    && is_upload
                    && choice.action == nekoterm_core::ssh::sftp::ConflictAction::Overwrite);
            if allow_batch_remember && let Some(b) = self.batch_of.get(&p.transfer).copied() {
                // Kept for this attempt only: see `BatchAnswers`.
                let attempt = p.attempt;
                self.answers.remember(b, attempt, decision);
                // Questions of the same batch and attempt already waiting get the same answer.
                let batch_of = &self.batch_of;
                let same = self.conflicts.take_matching(|q| {
                    q.attempt == attempt && batch_of.get(&q.transfer).copied() == Some(b)
                });
                for q in same {
                    q.request.answer(decision);
                }
            }
        }
        self.conflicts.closed(request_id);
        self.close_conflict_dialog(cx);
        self.show_next_conflict(cx);
    }

    // ------------------------------------------------------------ drawing

    pub(super) fn resolve_drag(
        &self,
        anchor_raw: &[u8],
        anchor_kind: FileType,
        me: gpui::WeakEntity<Self>,
        epoch: u64,
    ) -> rows::ResolvedDrag {
        if epoch != self.nav_epoch || self.listing.row_of(anchor_raw).is_none() {
            return rows::ResolvedDrag {
                from: drag::Place::Remote(self.cwd.clone()),
                label: String::new(),
                items: Vec::new(),
                origin: Some(me),
            };
        }
        let items = drag::items_for_drag(&self.sel, &self.listing, anchor_raw, anchor_kind);
        let first = items
            .first()
            .map_or_else(String::new, |i| safe_text(&i.raw));
        rows::ResolvedDrag {
            from: drag::Place::Remote(self.cwd.clone()),
            label: drag::label(&first, items.len()),
            items,
            origin: Some(me),
        }
    }

    fn row_elements(
        &self,
        range: std::ops::Range<usize>,
        me: &Entity<FilesView>,
        focused: bool,
        layout: Layout,
        p: Palette,
    ) -> Vec<AnyElement> {
        let (m1, m3) = (me.clone(), me.clone());
        let weak = me.downgrade();
        let hooks = rows::Hooks {
            key: "frow",
            menu: Some(Rc::new({
                let m = me.clone();
                move |name, at, _w, cx| {
                    let name = name.to_vec();
                    m.update(cx, |v, cx| v.row_menu(&name, at, cx));
                }
            })),
            focus: self.focus.clone(),
            click: Rc::new(move |name, mods, count, _w, cx| {
                let name = name.to_vec();
                m1.update(cx, |v, cx| v.row_clicked(&name, mods, count, cx));
            }),
            drag: Some(rows::DragSource::Remote {
                view: weak,
                epoch: self.nav_epoch,
            }),
            drop_on_folder: Some(Rc::new(move |raw, kind, d, _w, cx| {
                let resolved = d.resolve(cx).clone();
                let raw = raw.to_vec();
                m3.update(cx, |v, cx| {
                    let onto = drag::drop_folder(&drag::Place::Remote(v.cwd.clone()), &raw, kind);
                    v.dropped(&resolved, onto, cx);
                });
            })),
        };
        rows::render_rows(
            range,
            &self.listing,
            &self.sel,
            self.width.get(),
            layout,
            focused,
            p,
            &hooks,
        )
    }

    /// Something dragged out of the other browser was dropped on the folder `onto` of this one.
    /// The plan runs on this pane's transfer queue, so conflicts, merging into a folder and the
    /// names are asked about exactly as for the buttons.
    fn dropped(&mut self, d: &rows::ResolvedDrag, onto: drag::Place, cx: &mut Context<Self>) {
        if let (drag::Place::Remote(from_dir), drag::Place::Remote(onto_dir)) = (&d.from, &onto)
            && let Some(src_view) = d.origin.as_ref().and_then(|w| w.upgrade())
        {
            let src_owner = src_view.read(cx).owner_id();
            match drag::plan_remote_copy(
                src_owner,
                from_dir,
                &d.items,
                self.view_owner_id,
                onto_dir,
            ) {
                drag::Plan::RemoteCopy { from, items, into } => {
                    if self.current_client().is_none() {
                        self.toast(
                            ToastLevel::Warning,
                            "Destination server is not connected.".into(),
                            cx,
                        );
                        return;
                    }
                    let src_info = {
                        let sv = src_view.read(cx);
                        sv.current_client().map(|client| {
                            let label = sv
                                .origin_bookmark
                                .clone()
                                .or_else(|| sv.origin_connection.clone())
                                .unwrap_or_else(|| sv.host.clone());
                            (client, label)
                        })
                    };
                    if let Some((src_client, src_label)) = src_info {
                        cx.emit(FilesEvent::CopyToServer(CopyToServerRequest {
                            items,
                            from_dir: from,
                            src_client,
                            src_label,
                            src_owner,
                            preferred_target: Some((self.view_owner_id, into)),
                        }));
                    } else {
                        self.toast(
                            ToastLevel::Warning,
                            "Source server is not connected.".into(),
                            cx,
                        );
                    }
                    return;
                }
                drag::Plan::Nothing(t) if !t.is_empty() => {
                    self.toast(ToastLevel::Info, t.to_string(), cx);
                    return;
                }
                _ => return,
            }
        }
        match drag::plan(&d.from, &d.items, &onto) {
            drag::Plan::Upload { into, paths } => {
                let route = self.list_route;
                self.upload_checked(into, paths, route, cx)
            }
            drag::Plan::Nothing(t) if !t.is_empty() => {
                self.toast(ToastLevel::Info, t.to_string(), cx)
            }
            // A download dropped on a remote folder is a drag within the remote side.
            _ => {}
        }
    }

    fn header_cell(
        &self,
        id: &'static str,
        label: &str,
        key: SortKey,
        width: Option<f32>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        rows::header_cell(
            id,
            label,
            key,
            self.listing.sort(),
            width,
            p,
            cx.listener(move |this, _e: &ClickEvent, _w, cx| {
                let next = this.listing.sort().toggled(key);
                this.listing.set_sort(next);
                cx.notify();
            }),
        )
    }

    /// The docked view's one path line: the server's name in the remote colour, then the path
    /// (one clickable part per folder; the path field while it is edited, the filter box while
    /// there is a filter).
    fn docked_head(
        &mut self,
        me: &Entity<FilesView>,
        p: &Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let parts: Vec<rows::Crumb<Vec<u8>>> = if self.cwd.is_empty() {
            Vec::new()
        } else {
            breadcrumbs(self.cwd.as_bytes())
                .into_iter()
                .map(|(text, raw)| rows::Crumb { text, to: raw })
                .collect()
        };
        let (me_go, me_edit) = (me.clone(), me.clone());
        rows::docked_head(
            "files-path-line",
            self.docked.clone().unwrap_or_default(),
            p.side_remote,
            self.marked,
            self.editing_path,
            &self.path_field,
            &self.filter_field,
            parts,
            move |raw, _w, cx| me_go.update(cx, |v, cx| v.go(RemotePath::new(raw), cx)),
            move |w, cx| me_edit.update(cx, |v, cx| v.bar(BarAction::EditPath, w, cx)),
            self.dock_close.clone(),
            p,
            window,
            cx,
        )
    }

    fn status_line(&self, picked: usize, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut line = div()
            .hbox_center()
            .gap(px(8.0))
            .px(px(8.0))
            .h(px(if self.docked.is_some() {
                crate::left_panel::metrics::STATUS
            } else {
                22.0
            }))
            .overflow_hidden()
            .whitespace_nowrap()
            .flex_none()
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text_dim));
        let l = &self.listing;
        let base = match &l.state {
            LoadState::Loading => format!("Reading the folder... {} entries so far", l.received),
            _ => rows::format_listing_counts(l, picked),
        };
        line = line.child(base);
        if l.state == LoadState::Loading {
            line = line.child(small_btn(
                "files-stop-listing",
                "Cancel",
                SmallBtnStyle::Toolbar(true),
                p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.stop_listing(cx)),
            ));
        }
        if let Some(d) = &self.delete {
            let n = d.counts.removed();
            line = line
                .child(div().text_color(hsla(p.warn)).child(format!(
                    "Deleting {}: {} removed so far",
                    d.label,
                    ops::entries(n)
                )))
                .child(small_btn(
                    "files-stop-delete",
                    "Cancel delete",
                    SmallBtnStyle::Toolbar(true),
                    p,
                    cx.listener(|this, _e: &ClickEvent, _w, cx| this.cancel_delete(cx)),
                ));
        }
        if let Some((t, err)) = &self.status {
            line = line.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_color(hsla(if *err { p.danger } else { p.text_dim }))
                    .child(t.clone()),
            );
        }
        match &self.link {
            Link::Up => {}
            Link::Connecting => {
                line = line.child(div().text_color(hsla(p.warn)).child("Connecting..."))
            }
            Link::Down(why) => {
                line = line.child(div().text_color(hsla(p.danger)).child(format!(
                    "Offline: {}",
                    crate::ui::display::display_text(why, 80)
                )))
            }
            Link::WaitingReconnect(why) => {
                line = line.child(div().text_color(hsla(p.warn)).child(format!(
                    "Offline: {}. Reconnecting automatically; edits are kept.",
                    crate::ui::display::display_text(why, 80)
                )))
            }
        }
        line.into_any_element()
    }

    fn transfers_panel(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let rows = &self.board.rows;
        let running = rows.iter().filter(|r| r.state == RowState::Running).count();
        let waiting = rows
            .iter()
            .filter(|r| matches!(r.state, RowState::Queued | RowState::Retrying))
            .count();
        let failed = self.board.failed();
        let mut summary = format!("Transfers: {} total", rows.len());
        if running > 0 {
            summary.push_str(&format!(", {running} running"));
        }
        if waiting > 0 {
            summary.push_str(&format!(", {waiting} waiting"));
        }
        if failed > 0 {
            summary.push_str(&format!(", {failed} failed"));
        }
        let open = self.panel_open;
        let any_unfinished = self.board.unfinished() > 0;
        let any_finished = rows.iter().any(|r| r.state.is_finished());
        let header = div()
            .id("files-transfers-head")
            .hbox_center()
            .gap(px(8.0))
            .px(px(8.0))
            .h(px(26.0))
            .flex_none()
            .bg(hsla(p.panel))
            .border_t_1()
            .border_color(hsla(p.border))
            .text_size(px(T_SMALL))
            .text_color(hsla(if failed > 0 { p.danger } else { p.text }))
            .child(
                // The summary gives way to the buttons in a narrow panel: it ends in "…" there,
                // whole in its tooltip (rc.4 second on-screen check, item 7: "Clear finished"
                // was cut at the panel's edge at its default width).
                crate::ui::ellipsis::fitted(
                    "files-transfers-toggle",
                    format!("{} {summary}", if open { "\u{25BE}" } else { "\u{25B8}" }),
                    summary.clone(),
                    *p,
                )
                .cursor_pointer()
                .on_click(cx.listener(|this, _e: &ClickEvent, _w, cx| {
                    this.panel_open = !this.panel_open;
                    if this.panel_open {
                        this.attention = false;
                    }
                    cx.notify();
                })),
            )
            .child(small_btn(
                "files-cancel-all",
                "Cancel all",
                SmallBtnStyle::Toolbar(any_unfinished),
                p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.cancel_all(cx)),
            ))
            .child(
                small_btn(
                    "files-clear-finished",
                    // One name for the one job, docked or not (the summary gives way, not the button).
                    CLEAR_FINISHED_LABEL,
                    SmallBtnStyle::Toolbar(any_finished),
                    p,
                    cx.listener(|this, _e: &ClickEvent, _w, cx| this.clear_finished(cx)),
                )
                .tooltip(crate::ui::tooltip::tooltip(
                    "Clear finished transfers from the list",
                    *p,
                )),
            );
        let mut panel = div().vbox().flex_none().child(header);
        if let Some(line) = crate::lasting_status::ledger_line(cx) {
            panel = panel.child(ledger_error_banner("files-ledger-write-failed", line, p));
        }
        if !open || rows.is_empty() {
            if open && rows.is_empty() {
                panel = panel.child(
                    div()
                        .px(px(8.0))
                        .py(px(6.0))
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child("No transfers yet. Download or upload to start one, or drop files here."),
                );
            }
            return panel.into_any_element();
        }
        let mut list = scroll_container("files-transfers-list", &self.panel_scroll, p)
            .max_h(px(170.0))
            .vbox();
        for r in rows.iter().rev().take(200) {
            list = list.child(self.transfer_row(r, p, cx));
        }
        if rows.len() > 200 {
            list = list.child(
                div()
                    .px(px(8.0))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(format!(
                        "{} older transfers are not shown.",
                        rows.len() - 200
                    )),
            );
        }
        panel.child(list).into_any_element()
    }

    fn transfer_row(&self, r: &Row, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let id = r.id;
        let color = match r.state {
            RowState::Failed => p.danger,
            RowState::Completed => p.ok,
            RowState::Cancelled | RowState::Paused => p.text_dim,
            RowState::Retrying | RowState::WaitingForAnswer => p.warn,
            _ => p.text,
        };
        let mut buttons = div().hbox().gap(px(4.0)).flex_none();
        if r.state.can_pause() {
            buttons = buttons.child(small_btn(
                ("files-pause", id.0 as usize),
                "Pause",
                SmallBtnStyle::Toolbar(true),
                p,
                cx.listener(move |this, _e: &ClickEvent, _w, cx| this.pause(id, cx)),
            ));
        }
        if r.state.can_resume() {
            buttons = buttons.child(small_btn(
                ("files-resume", id.0 as usize),
                "Resume",
                SmallBtnStyle::Toolbar(true),
                p,
                cx.listener(move |this, _e: &ClickEvent, _w, cx| this.resume(id, cx)),
            ));
        }
        if r.state.can_cancel() {
            buttons = buttons.child(small_btn(
                ("files-cancel", id.0 as usize),
                "Cancel",
                SmallBtnStyle::Toolbar(true),
                p,
                cx.listener(move |this, _e: &ClickEvent, _w, cx| this.cancel(id, cx)),
            ));
        }
        if r.state.can_retry() {
            buttons = buttons.child(small_btn(
                ("files-retry", id.0 as usize),
                "Retry",
                SmallBtnStyle::Toolbar(r.can_retry()),
                p,
                cx.listener(move |this, _e: &ClickEvent, _w, cx| this.retry(id, cx)),
            ));
        }
        if r.state.is_finished() {
            buttons = buttons.child(small_btn(
                ("files-dismiss", id.0 as usize),
                r.remove_label(),
                SmallBtnStyle::Toolbar(!r.cleaning()),
                p,
                cx.listener(move |this, _e: &ClickEvent, _w, cx| this.dismiss(id, cx)),
            ));
        }
        let state = r.state_text(self.link == Link::Up);
        let top = div()
            .hbox_center()
            .gap(px(6.0))
            .child(div().flex_none().child(r.direction.arrow()))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .child(r.name.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(color))
                    .child(state),
            )
            .child(buttons);
        let mut col = div()
            .id(("files-trow", id.0 as usize))
            .vbox()
            .gap(px(2.0))
            .px(px(8.0))
            .py(px(3.0))
            .border_t_1()
            .border_color(hsla(p.border))
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text))
            .child(top);
        if !r.state.is_finished() || r.state == RowState::Completed || r.bytes_done > 0 {
            let frac = r.fraction().unwrap_or(0.0) as f32;
            let fill = if r.state == RowState::Failed {
                p.danger
            } else {
                p.accent
            };
            col = col.child(transfer_progress_bar(frac, fill, p));
            let mut detail = match r.bytes_total {
                Some(t) => format!("{} of {}", format_size(r.bytes_done), format_size(t)),
                None => format_size(r.bytes_done),
            };
            if r.state == RowState::Running {
                detail.push_str(&format!(
                    " \u{b7} {} \u{b7} {} left",
                    format_rate(r.rate),
                    format_eta(r.eta)
                ));
            }
            if let Some(t) = r.files_total.filter(|t| *t > 1) {
                detail.push_str(&format!(" \u{b7} {} of {t} files", r.files_done));
            }
            if let Some(c) = &r.current
                && r.state == RowState::Running
                && r.files_total.is_some_and(|t| t > 1)
            {
                detail.push_str(&format!(
                    " \u{b7} {}",
                    crate::ui::display::display_text(c, 60)
                ));
            }
            col = col.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .truncate()
                    .child(detail),
            );
        }
        if let Some(l) = &r.leftover {
            col = col.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.warn))
                    .child(l.clone()),
            );
        }
        if let Some(e) = &r.error {
            col = col.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(color))
                    .child(e.clone()),
            );
        }
        if let Some(t) = r.resume_text() {
            col = col.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(t),
            );
        }
        for n in r.notes.iter().take(3) {
            col = col.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .truncate()
                    .child(n.clone()),
            );
        }
        if r.notes.len() > 3 {
            col = col.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(format!("and {} more notes", r.notes.len() - 3)),
            );
        }
        col.into_any_element()
    }
}
/// What a server entry is now, for the re-check before a Compare & Sync delete.
fn remote_now_kind(a: &nekoterm_core::ssh::sftp::Attrs) -> NowKind {
    match a.file_type() {
        FileType::File => NowKind::File,
        FileType::Dir => NowKind::Dir,
        _ => NowKind::Other,
    }
}

fn plural(n: u64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn expand_home(t: &str) -> PathBuf {
    if (t == "~" || t.starts_with("~/"))
        && let Some(h) = nekoterm_core::platform::home_dir()
    {
        return h.join(t.trim_start_matches('~').trim_start_matches('/'));
    }
    PathBuf::from(t)
}

/// The listing task: resolve the path, read the folder in batches and send them on, a few times
/// a second at most, so a big folder does not make the UI thread build millions of rows.
async fn list_task(client: SftpClient, path: RemotePath, gn: u64, tx: mpsc::UnboundedSender<Msg>) {
    let send = |m: Msg| {
        let _ = tx.unbounded_send(m);
    };
    let real = match client.realpath(&path).await {
        Ok(r) => r,
        Err(e) => return send(Msg::ListFailed(gn, e)),
    };
    send(Msg::Resolved(gn, real.clone()));
    let mut rd = match client.read_dir(&real).await {
        Ok(r) => r,
        Err(e) => return send(Msg::ListFailed(gn, e)),
    };
    let mut buf: Vec<FileEntry> = Vec::new();
    let mut total = 0usize;
    let mut last = Instant::now();
    loop {
        match rd.next_batch().await {
            Ok(Some(batch)) => {
                total += batch.len();
                buf.extend(batch.iter().map(FileEntry::from_dir_entry));
                if total >= model::MAX_LISTED {
                    send(Msg::Batch(gn, std::mem::take(&mut buf)));
                    rd.close().await;
                    return send(Msg::Cut(gn));
                }
                if last.elapsed() >= Duration::from_millis(150) || buf.len() >= 5_000 {
                    send(Msg::Batch(gn, std::mem::take(&mut buf)));
                    last = Instant::now();
                }
            }
            Ok(None) => break,
            Err(e) => {
                if !buf.is_empty() {
                    send(Msg::Batch(gn, std::mem::take(&mut buf)));
                }
                return send(Msg::ListFailed(gn, e));
            }
        }
    }
    if !buf.is_empty() {
        send(Msg::Batch(gn, buf));
    }
    let rejected = rd.rejected().0;
    rd.close().await;
    send(Msg::Done(gn, rejected));
}

impl Render for FilesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.set_host_window(window.window_handle().window_id());
        self.preview.drain_retired_images(window);
        let p = palette::current(cx);
        let me = cx.entity();
        crate::stats::trace("files-render");
        // Typing in the path bar is over once Enter or Esc was pressed there.
        if self.refocus {
            self.refocus = false;
            window.focus(&self.focus);
        }
        // Whoever looks at the pane has seen what it wanted to say.
        if self.attention && self.focus.contains_focused(window, cx) {
            self.attention = false;
        }
        self.path_field.update(cx, |f, _| f.set_palette(p));
        self.filter_field.update(cx, |f, _| f.set_palette(p));
        let focused = self.focus.is_focused(window);
        let picked = self.sel.visible_count(&self.listing);
        let has_sel = picked > 0;
        let one_sel = picked == 1;
        let connected = self.link == Link::Up;
        let rows = self.listing.len();
        let compact = self.docked.is_some();
        let side_split =
            self.preview.is_open() && preview::use_side_split(compact, self.width.get());
        let layout = if compact {
            Layout::Compact
        } else if side_split {
            Layout::for_width(self.width.get() * 0.5)
        } else {
            Layout::for_width(self.width.get())
        };
        let head = if compact {
            Some(self.docked_head(&me, &p, window, cx))
        } else {
            None
        };

        let path_or_crumbs: AnyElement = if self.editing_path {
            self.path_field.clone().into_any_element()
        } else {
            let hover = p.hover;
            let mut bar = div()
                .id("files-path-bar")
                .min_h(px(26.0))
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.border))
                .bg(hsla(p.input_bg))
                .hbox()
                .flex_wrap()
                .items_center()
                .text_size(px(T_BODY))
                .cursor_text()
                .on_click(cx.listener(|this, _e: &ClickEvent, w, cx| {
                    this.bar(BarAction::EditPath, w, cx);
                }));
            if self.cwd.is_empty() {
                bar = bar.child(div().text_color(hsla(p.text_dim)).child("/"));
            } else {
                for (i, (text, raw)) in breadcrumbs(self.cwd.as_bytes()).into_iter().enumerate() {
                    let target = RemotePath::new(raw);
                    bar = bar.child(
                        div()
                            .id(("files-crumb", i))
                            .cursor_pointer()
                            .px(px(2.0))
                            .rounded(px(R_CONTROL))
                            .text_color(hsla(p.accent_fg))
                            .hover(move |s| s.bg(hsla(hover)))
                            .child(if i == 0 {
                                "/".to_string()
                            } else {
                                format!("{text}/")
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _e: &ClickEvent, _w, cx| {
                                cx.stop_propagation();
                                this.go(target.clone(), cx);
                            })),
                    );
                }
            }
            bar.into_any_element()
        };

        let mut nav = div()
            .flex()
            .flex_wrap()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .px(px(6.0))
            .py(px(4.0))
            .flex_none();
        if let Some(lock) = &self.prod_lock {
            nav = nav.child(
                div()
                    .id("files-prod-lock-badge")
                    .tooltip(crate::ui::tooltip::tooltip(
                        format!("Prod Shield SFTP lock: {}", lock.reason_text()),
                        p,
                    ))
                    .child(crate::ui::widgets::badge(
                        "PROD LOCK",
                        p.danger,
                        p.accent_text,
                    )),
            );
        }
        let nav = nav
            .child(small_btn(
                "files-up",
                "Up",
                SmallBtnStyle::Toolbar(self.cwd.parent().is_some()),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.go_up(cx)),
            ))
            .child(small_btn(
                "files-refresh",
                "Refresh",
                SmallBtnStyle::Toolbar(connected),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.refresh(cx)),
            ))
            .child(small_btn(
                "files-home",
                "Home",
                SmallBtnStyle::Toolbar(connected && self.home.is_some()),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.go_home(cx)),
            ))
            .child({
                let (can_pin, is_pinned, is_private) = pins::bar_pin_state(
                    self.private,
                    connected,
                    self.pin_state.host_key().is_some(),
                    self.cwd.as_bytes(),
                    self.pin_state.pins(),
                );
                let tip = pins::pin_button_tooltip(is_private, can_pin, is_pinned);
                let mut btn = div()
                    .id("files-pin-current")
                    .px(px(7.0))
                    .h(px(22.0))
                    .hbox_center()
                    .gap(px(4.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(if is_pinned { p.accent } else { p.border }))
                    .bg(hsla(if is_pinned { p.selected } else { p.raised }))
                    .text_size(px(12.0))
                    .text_color(hsla(if can_pin {
                        if is_pinned { p.selected_text } else { p.text }
                    } else {
                        p.text_dim
                    }))
                    .child(crate::ui::icons::icon_sized(
                        crate::ui::icons::PIN,
                        hsla(if can_pin {
                            if is_pinned { p.selected_text } else { p.text }
                        } else {
                            p.text_dim
                        }),
                        13.0,
                    ))
                    .child(if is_pinned { "Pinned" } else { "Pin" })
                    .tooltip(crate::ui::tooltip::tooltip(tip, p));
                if can_pin {
                    let hover = p.hover;
                    btn = btn
                        .cursor_pointer()
                        .hover(move |s| s.bg(hsla(hover)))
                        .on_click(cx.listener(|this, _e: &ClickEvent, _w, cx| {
                            this.toggle_pin_current(cx);
                        }));
                } else {
                    btn = btn.opacity(0.55);
                }
                btn
            })
            .child(div().flex_1().min_w(px(140.0)).child(path_or_crumbs));

        let preview_open = self.preview.is_open();
        let preview_will_close = self.preview_button_closes();
        let can_preview = preview_open || (connected && self.previewable_target(None).is_some());
        let actions = div()
            .hbox()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .px(px(6.0))
            .pb(px(4.0))
            .flex_none()
            .child(small_btn(
                "files-preview",
                if preview_will_close {
                    "Hide preview"
                } else {
                    "Preview"
                },
                SmallBtnStyle::Toolbar(can_preview),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.toggle_preview(cx)),
            ))
            .child(small_btn(
                "files-download",
                "Download",
                SmallBtnStyle::Toolbar(connected && has_sel),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.download_selected(cx)),
            ))
            .child(small_btn(
                "files-upload",
                "Upload files",
                SmallBtnStyle::Toolbar(connected),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.upload_files_picker(cx)),
            ))
            .child(small_btn(
                "files-upload-folder",
                "Upload folder",
                SmallBtnStyle::Toolbar(connected),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.upload_folder_picker(cx)),
            ))
            .child(small_btn(
                "files-mkdir",
                "New folder",
                SmallBtnStyle::Toolbar(connected),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.new_folder_prompt(cx)),
            ))
            .child(small_btn(
                "files-symlink",
                "New symlink",
                SmallBtnStyle::Toolbar(connected),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.show_symlink_dialog(None, cx)),
            ))
            .child(small_btn(
                "files-rename",
                "Rename",
                SmallBtnStyle::Toolbar(connected && one_sel),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.rename_prompt(cx)),
            ))
            .child(small_btn(
                "files-delete",
                "Delete",
                SmallBtnStyle::Toolbar(connected && has_sel),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.delete_prompt(cx)),
            ))
            .child(small_btn(
                "files-copy-path",
                "Copy path",
                SmallBtnStyle::Toolbar(true),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.copy_path(cx)),
            ))
            .child(small_btn(
                "files-compare",
                "Compare",
                SmallBtnStyle::Toolbar(self.can_compare()),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.open_compare_picker(cx)),
            ))
            .child(small_btn(
                "files-search",
                "Search...",
                SmallBtnStyle::Toolbar(self.can_compare()),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.open_search_dialog(cx)),
            ))
            .child(small_btn(
                "files-export-reveal",
                "Export & reveal...",
                SmallBtnStyle::Toolbar(connected && has_sel),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| this.export_and_reveal_selected(cx)),
            ))
            .child(rows::hidden_toggle(
                "files-hidden",
                self.listing.show_hidden(),
                &p,
                cx.listener(|this, _e: &ClickEvent, _w, cx| {
                    let s = !this.listing.show_hidden();
                    this.listing.set_show_hidden(s);
                    cx.notify();
                }),
            ));

        let mut header = div()
            .hbox_center()
            .gap(px(6.0))
            .px(px(6.0))
            .h(px(if compact {
                crate::left_panel::metrics::HEADER
            } else {
                20.0
            }))
            .flex_none()
            .border_b_1()
            .border_color(hsla(p.border))
            .child(div().w(px(12.0)).flex_none())
            .child(self.header_cell("files-h-name", "Name", SortKey::Name, None, &p, cx))
            .child(self.header_cell(
                "files-h-size",
                "Size",
                SortKey::Size,
                Some(layout.size_w()),
                &p,
                cx,
            ));
        if layout.has_details() {
            header = header
                .child(self.header_cell(
                    "files-h-time",
                    layout.time_header(),
                    SortKey::Time,
                    Some(layout.time_w()),
                    &p,
                    cx,
                ))
                .child(
                    div()
                        .w(px(layout.mode_w()))
                        .flex_none()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child("Mode"),
                );
        }

        let body: AnyElement = if rows == 0 {
            let msg = match &self.listing.state {
                LoadState::Loading => "Reading the folder...".to_string(),
                LoadState::Failed(why) => format!("The folder could not be read: {why}"),
                LoadState::Idle if self.link != Link::Up => "Waiting for the connection...".into(),
                _ => {
                    if self.listing.hidden_count() > 0 {
                        format!(
                            "Nothing to show: {} hidden item{} (\"Show hidden files\" shows them).",
                            self.listing.hidden_count(),
                            plural(self.listing.hidden_count() as u64)
                        )
                    } else {
                        "This folder is empty.".to_string()
                    }
                }
            };
            div()
                .flex_1()
                .min_h(px(0.0))
                .overflow_hidden()
                .px(px(if compact { 10.0 } else { 12.0 }))
                .py(px(if compact { 6.0 } else { 12.0 }))
                .text_size(px(if compact { 12.0 } else { 13.0 }))
                .text_color(hsla(p.text_dim))
                .child(msg)
                .into_any_element()
        } else {
            let me2 = me.clone();
            div()
                .flex_1()
                .min_h(px(if compact { 0.0 } else { 40.0 }))
                .child(virtual_list(
                    "files-list",
                    rows,
                    &self.scroll,
                    &p,
                    move |range, _w, cx| me2.read(cx).row_elements(range, &me2, focused, layout, p),
                ))
                .into_any_element()
        };

        // Docked: the list's own height, measured when painted; the panel takes what the view
        // draws besides it (a transfer strip) into its plan, so a change draws it again.
        let body: AnyElement = if compact {
            let cell = self.list_h.clone();
            let measure_list = gpui::canvas(
                move |b, window, cx| {
                    let h = f32::from(b.size.height);
                    if (cell.get() - h).abs() > 0.5 {
                        cell.set(h);
                        window.defer(cx, |w, _| w.refresh());
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full();
            div()
                .relative()
                .flex_1()
                .min_h(px(0.0))
                .vbox()
                .child(measure_list)
                .child(body)
                .into_any_element()
        } else {
            body
        };
        // The pane's own width, measured when painted; a change draws the rows again.
        let measure = rows::width_measure_canvas(self.width.clone(), me.downgrade());
        let drop_me = me.clone();
        let view = div()
            .id("files-view")
            .relative()
            .size_full()
            .vbox()
            .bg(hsla(if compact { p.remote_tint } else { p.bg }))
            .text_color(hsla(p.text))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            // A drag over the list shows where it lands (the whole browser is the target).
            .drag_over::<rows::DragData>(move |s, _, _, _| s.bg(hsla(p.hover)))
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.bg(hsla(p.hover)))
            .on_drop::<rows::DragData>(move |d: &rows::DragData, _w, cx| {
                let resolved = d.resolve(cx).clone();
                drop_me.update(cx, |this, cx| {
                    let onto = drag::Place::Remote(this.cwd.clone());
                    this.dropped(&resolved, onto, cx)
                })
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _w, cx| {
                let into = this.cwd.clone();
                let route = this.list_route;
                this.upload_paths(into, paths.paths().to_vec(), route, cx)
            }))
            .child(measure);
        let pin_strip = if !self.private && !self.pin_state.pins().is_empty() {
            let cwd_norm = pins::cwd_string(self.cwd.as_bytes());
            let me_jump = me.clone();
            let me_remove = me.clone();
            let me_rename = me.clone();
            Some(pins::render_pin_strip(
                self.pin_state.pins(),
                cwd_norm.as_deref(),
                connected,
                compact,
                &p,
                move |path, _w, cx| {
                    me_jump.update(cx, |v, cx| v.go(RemotePath::new(path.into_bytes()), cx));
                },
                move |id, _w, cx| {
                    me_remove.update(cx, |v, cx| v.remove_pin(id, cx));
                },
                move |pin, _w, cx| {
                    me_rename.update(cx, |v, cx| v.rename_pin_prompt(pin, cx));
                },
            ))
        } else {
            None
        };
        let view = match head {
            // Docked: one path line; the buttons are the panel's shared toolbar.
            Some(head) => {
                let mut v = view.overflow_hidden().child(head);
                if let Some(lock) = &self.prod_lock {
                    v = v.child(
                        div()
                            .id("files-dock-prod-lock")
                            .flex_none()
                            .hbox_center()
                            .gap(px(6.0))
                            .px(px(6.0))
                            .py(px(2.0))
                            .border_b_1()
                            .border_color(hsla(p.danger))
                            .bg(hsla(p.panel))
                            .child(crate::ui::widgets::badge(
                                "PROD LOCK",
                                p.danger,
                                p.accent_text,
                            ))
                            .child(
                                // Wraps in a narrow panel: the reason is never cut off.
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.danger))
                                    .child(lock.reason_text()),
                            ),
                    );
                }
                if let Some(strip) = pin_strip {
                    v = v.child(strip);
                }
                v
            }
            None => {
                let mut v = view.child(nav);
                if let Some(strip) = pin_strip {
                    v = v.child(strip);
                }
                v.child(actions).child(
                    div()
                        .px(px(6.0))
                        .pb(px(3.0))
                        .flex_none()
                        .child(self.filter_field.clone()),
                )
            }
        };
        let preview_pane = if self.preview.is_open() {
            let me_pretty = me.clone();
            let me_hex = me.clone();
            let me_copy = me.clone();
            let me_quick_edit = me.clone();
            let me_dl = me.clone();
            let me_reload = me.clone();
            let me_close = me.clone();
            let me_text = me.clone();
            let me_hex_rows = me.clone();
            preview::render_preview_pane(
                &self.preview,
                connected,
                self.prod_lock.is_some(),
                side_split,
                compact,
                &p,
                preview::PreviewCallbacks {
                    on_toggle_pretty: Rc::new(move |_, _, cx| {
                        me_pretty.update(cx, |v, cx| {
                            if v.preview.toggle_pretty_json() {
                                cx.notify();
                            }
                        });
                    }),
                    on_toggle_hex: Rc::new(move |_, _, cx| {
                        me_hex.update(cx, |v, cx| {
                            if v.preview.toggle_hex_mode() {
                                cx.notify();
                            }
                        });
                    }),
                    on_copy: Rc::new(move |_, _, cx| {
                        me_copy.update(cx, |v, cx| v.copy_preview_text(cx));
                    }),
                    on_quick_edit: Rc::new(move |_, _, cx| {
                        me_quick_edit.update(cx, |v, cx| v.start_inline_edit_previewed(cx));
                    }),
                    on_download: Rc::new(move |_, _, cx| {
                        me_dl.update(cx, |v, cx| v.download_previewed(cx));
                    }),
                    on_reload: Rc::new(move |_, _, cx| {
                        me_reload.update(cx, |v, cx| v.reload_preview(cx));
                    }),
                    on_close: Rc::new(move |_, _, cx| {
                        me_close.update(cx, |v, cx| v.close_preview(cx));
                    }),
                },
                move |range, _w, cx| me_text.read(cx).render_preview_text_rows(range, &p),
                move |range, _w, cx| me_hex_rows.read(cx).render_preview_hex_rows(range, &p),
            )
        } else {
            None
        };
        let mut view = match preview_pane {
            Some(pane) if side_split => view.child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .hbox()
                    .overflow_hidden()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(260.0))
                            .min_h(px(0.0))
                            .vbox()
                            .overflow_hidden()
                            .child(header)
                            .child(body),
                    )
                    .child(pane),
            ),
            Some(pane) => view.child(header).child(body).child(pane),
            None => view.child(header).child(body),
        };
        // Offline, the disconnect banner covers the transfer list below: say what is waiting here.
        if matches!(self.link, Link::Down(_) | Link::WaitingReconnect(_))
            && let Some(t) = board::offline_transfers_line(&self.board.rows)
        {
            view = view.child(
                div()
                    .id("files-offline-transfers")
                    .flex_none()
                    .px(px(8.0))
                    .py(px(2.0))
                    .truncate()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.warn))
                    .child(t),
            );
        }
        view = view.child(self.status_line(picked, &p, cx));
        if let Some(edits_bar) = self.active_edits_bar(&p, cx) {
            view = view.child(edits_bar);
        }
        view.child(self.transfers_panel(&p, cx))
    }
}

fn combine_close_decision(
    base: CloseDecision,
    active_edits: usize,
    unsent: Vec<String>,
    in_flight: Vec<RemotePath>,
    sync_ops_running: usize,
) -> CloseDecision {
    if active_edits == 0 && in_flight.is_empty() && sync_ops_running == 0 {
        return base;
    }
    let (mut running, queued, paused, waiting, failed, mut places) = match base {
        CloseDecision::Close => (0, 0, 0, 0, 0, Vec::new()),
        CloseDecision::Ask {
            running,
            queued,
            paused,
            waiting,
            failed,
            places,
            ..
        } => (running, queued, paused, waiting, failed, places),
    };
    running += in_flight.len() + sync_ops_running;
    for rp in in_flight {
        if let Some(parent) = rp.parent() {
            let place = path_text(parent.as_bytes());
            if !place.is_empty() && !places.contains(&place) {
                places.push(place);
            }
        }
    }
    CloseDecision::Ask {
        running,
        queued,
        paused,
        waiting,
        failed,
        edits: active_edits,
        unsent,
        places,
    }
}

impl Drop for FilesView {
    fn drop(&mut self) {
        self.close_flight_undos();
        self.preview.close();
        if let Some(tok) = self.archive_cancel.take() {
            tok.cancel();
        }
        self.sync_ops = None;
        if let Some((store, id)) = self.pins_sub.take() {
            store.unsubscribe_events(id);
        }
        self.edit_watch = None;
        self.edit_poll_busy = false;
        self.edit_poll_epoch = self.edit_poll_epoch.wrapping_add(1);
        let cancelled_ledger = if self.shutting_down {
            Vec::new()
        } else {
            self.take_cancelled_ledger_entries()
        };
        let ledger_store = self.ledger_store.clone();
        let stop = self.stop_edits_keeping_quietly();
        // The pane is gone. Transfers and edit uploads that are still running are cancelled and
        // cleaned up with a bound; nothing blocks the UI thread here.
        let failed_to_sweep = self.board.to_sweep();
        let need_async = !self.shutting_down
            && (self.board.unfinished() > 0
                || !failed_to_sweep.is_empty()
                || self.board.rows.iter().any(|r| r.cleaning())
                || !stop.upload_handles.is_empty()
                || stop.old_session_dir.is_some()
                || (!cancelled_ledger.is_empty() && ledger_store.is_some()));
        if need_async {
            let q = self.queue.clone();
            let slot = self.slot.clone();
            let old_dir = stop.old_session_dir.clone();
            let root = stop.edit_tmp_root.clone();
            let cancelled_async = cancelled_ledger.clone();
            let store_async = ledger_store.clone();
            if runtime::spawn(async move {
                if let Some(store) = store_async
                    && !cancelled_async.is_empty()
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        for entry in &cancelled_async {
                            crate::lasting_status::ledger_write(store.upsert_transfer(entry));
                        }
                    })
                    .await;
                }
                if !stop.upload_handles.is_empty() {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(10),
                        futures::future::join_all(stop.upload_handles),
                    )
                    .await;
                }
                if let Some(dir) = old_dir {
                    let _ = tokio::task::spawn_blocking(move || {
                        edit::cleanup_session_dir(&dir, &root);
                    })
                    .await;
                }
                slot.close();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                let _ = q.shutdown(rem).await;
                for id in failed_to_sweep {
                    if q.clean_failed(id).is_ok() {
                        let _ = tokio::time::timeout_at(deadline, q.wait_cleaned(id)).await;
                    }
                }
            })
            .is_err()
            {
                if let Some(store) = ledger_store {
                    for entry in &cancelled_ledger {
                        crate::lasting_status::ledger_write(store.upsert_transfer(entry));
                    }
                }
                if let Some(dir) = stop.old_session_dir {
                    edit::cleanup_session_dir(&dir, &stop.edit_tmp_root);
                }
                self.slot.close();
            }
        } else {
            if let Some(dir) = stop.old_session_dir {
                edit::cleanup_session_dir(&dir, &stop.edit_tmp_root);
            }
            self.slot.close();
            self.queue.cancel_all();
        }
    }
}

/// The connection ended: every queued upload is dropped. The toast says to drop the files again
/// once connected. `None` when nothing was queued.
fn discard_uploads_for_lost_link(pending: &mut Vec<PendingUpload>) -> Option<String> {
    if pending.is_empty() {
        return None;
    }
    let gone = std::mem::take(pending);
    Some(discarded_uploads_text(
        "The connection ended before the queued upload could start.",
        gone.iter().flat_map(|p| p.paths.iter()),
        true,
    ))
}

/// The home folder could not be found: the uploads that waited for it are dropped (the others
/// have a folder and stay). The connection is up, so the files can be dropped again at once.
fn discard_uploads_waiting_for_home(pending: &mut Vec<PendingUpload>, why: &str) -> Option<String> {
    let (kept, gone): (Vec<_>, Vec<_>) = std::mem::take(pending)
        .into_iter()
        .partition(|item| item.into.is_some());
    *pending = kept;
    if gone.is_empty() {
        return None;
    }
    Some(discarded_uploads_text(
        why,
        gone.iter().flat_map(|p| p.paths.iter()),
        false,
    ))
}

/// The toast for queued drop uploads that were thrown away: why, how many files, and the first
/// one's name, so the user knows what to drop again (audit 5 E4). `link_down`: there is no
/// connection to drop them on yet.
fn discarded_uploads_text<'a>(
    why: &str,
    files: impl Iterator<Item = &'a PathBuf>,
    link_down: bool,
) -> String {
    let when = if link_down { " once connected" } else { "" };
    let names: Vec<String> = files
        .map(|p| {
            crate::inband_ui::sanitize_filename(&p.file_name().map_or_else(
                || p.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            ))
        })
        .collect();
    let Some(first) = names.first() else {
        return why.to_string();
    };
    match names.len() {
        1 => format!("{why} Not uploaded: {first}. Drop it again{when}."),
        n => {
            format!("{why} Not uploaded: {n} files, starting with {first}. Drop them again{when}.")
        }
    }
}

#[cfg(test)]
mod prod_lock_tests {
    use super::*;
    use crate::prod_shield::PaneEnv;

    fn prod(name: &str) -> PaneEnv {
        PaneEnv {
            is_production: true,
            label_id: Some("production".into()),
            label_name: Some(name.into()),
        }
    }

    #[test]
    fn the_prod_lock_names_its_reason() {
        // Audit 2 K8: a docked browser locks because another tab to the same host is
        // Production; the lock says so, naming that tab, instead of a bare "Production host".
        let others = vec![
            ("web dev".to_string(), PaneEnv::NONE),
            ("web prod".to_string(), prod("Prod")),
        ];
        let lock = files_prod_lock(true, &PaneEnv::NONE, &others).expect("locked");
        assert_eq!(
            lock.reason,
            ProdLockReason::SameHostTab {
                label: "Prod".into(),
                tab: "web prod".into(),
            }
        );
        assert_eq!(
            lock.reason_text(),
            "Another tab to this host (\"web prod\") is marked Prod"
        );
        // Its own label wins, and says so.
        let own = files_prod_lock(true, &prod("Live"), &others).expect("locked");
        assert_eq!(own.reason_text(), "This tab is marked Live");
        // No Production anywhere, or the setting off: no lock.
        assert_eq!(files_prod_lock(true, &PaneEnv::NONE, &others[..1]), None);
        assert_eq!(files_prod_lock(false, &prod("Prod"), &others), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_queued_uploads_are_counted_and_named() {
        let a = [PathBuf::from("/home/u/report.pdf")];
        let t = discarded_uploads_text("Link lost.", a.iter(), true);
        assert_eq!(
            t,
            "Link lost. Not uploaded: report.pdf. Drop it again once connected."
        );
        let t = discarded_uploads_text("No home.", a.iter(), false);
        assert_eq!(t, "No home. Not uploaded: report.pdf. Drop it again.");
        let b = [
            PathBuf::from("/x/one.txt"),
            PathBuf::from("/x/two.txt"),
            PathBuf::from("/y/three.txt"),
        ];
        let t = discarded_uploads_text("Link lost.", b.iter(), true);
        assert!(t.contains("3 files, starting with one.txt"), "{t}");
        assert_eq!(discarded_uploads_text("Why.", [].iter(), true), "Why.");
    }

    fn queued(into: Option<&str>, files: &[&str]) -> PendingUpload {
        PendingUpload {
            into: into.map(|p| RemotePath::new(p.as_bytes().to_vec())),
            paths: files.iter().map(PathBuf::from).collect(),
            route: StripRoute::Local,
        }
    }

    #[test]
    fn a_lost_link_drops_every_queued_upload_and_says_to_drop_them_when_connected() {
        let mut pending = vec![
            queued(Some("/srv"), &["/a/one.txt"]),
            queued(None, &["/a/two.txt"]),
        ];
        let text = discard_uploads_for_lost_link(&mut pending).expect("a toast");
        assert!(pending.is_empty());
        assert!(
            text.contains("2 files, starting with one.txt") && text.ends_with("once connected."),
            "{text}"
        );
        assert_eq!(discard_uploads_for_lost_link(&mut pending), None);
    }

    #[test]
    fn a_failed_home_lookup_drops_only_the_uploads_that_waited_for_it() {
        let mut pending = vec![
            queued(Some("/srv"), &["/a/one.txt"]),
            queued(None, &["/a/two.txt"]),
            queued(None, &["/a/three.txt"]),
        ];
        let text = discard_uploads_waiting_for_home(&mut pending, "No home.").expect("a toast");
        assert_eq!(pending.len(), 1);
        assert!(
            text.contains("2 files, starting with two.txt") && text.ends_with("Drop them again."),
            "{text}"
        );
    }
    #[test]
    fn the_title_has_no_stray_punctuation() {
        assert_eq!(files_title("h", b"/home/me"), "Files \u{2014} h:/home/me");
        // No folder yet (the first listing is still coming): no dangling colon.
        assert_eq!(files_title("h", b""), "Files \u{2014} h");
        // Control characters and line breaks in the host never reach the tab strip.
        assert_eq!(files_title("ho\u{1b}st\n", b"/x"), "Files \u{2014} host:/x");
        assert_eq!(files_title("h", b"/"), "Files \u{2014} h:/");
    }

    #[test]
    fn typed_paths_expand_the_home_folder() {
        if let Some(home) = nekoterm_core::platform::home_dir() {
            assert_eq!(expand_home("~/x"), home.join("x"));
            assert_eq!(expand_home("~"), home);
        }
        assert_eq!(expand_home("/tmp/a"), PathBuf::from("/tmp/a"));
        assert_eq!(expand_home("rel/a"), PathBuf::from("rel/a"));
    }

    #[test]
    fn the_slot_hands_out_nothing_without_a_session() {
        let s = Slot::new();
        assert!(s.get().is_none());
    }

    /// While the pane has no session a transfer that asks for one waits: failing would use up one
    /// automatic retry every few seconds. A closing pane does not wait.
    #[tokio::test]
    async fn the_provider_waits_for_a_session_and_gives_up_only_when_the_pane_closes() {
        use futures::FutureExt;
        let slot = Arc::new(Slot::new());
        let p = SlotProvider(slot.clone());
        assert!(p.client().now_or_never().is_none(), "pending, not an error");
        slot.close();
        assert!(p.client().await.is_err());
    }

    #[test]
    fn checkpoint_fields_never_inflate_acked_and_clear_for_dirs() {
        let cp = ResumeCheckpoint {
            partial_name: b".big.bin.0123456789abcdef.nekopart".to_vec(),
            acked: 65_536,
            local_id: Some((11, 22)),
        };
        // Pipelined writes can report row.bytes_done > cp.acked; checkpoint_acked stays at cp.acked.
        let (done, partial, ck_acked, dev, ino) =
            checkpoint_fields_for_ledger(false, 262_144, Some(&cp));
        assert_eq!(done, 262_144);
        assert_eq!(partial, ".big.bin.0123456789abcdef.nekopart");
        assert_eq!(ck_acked, 65_536);
        assert_eq!(dev, Some(11));
        assert_eq!(ino, Some(22));

        // Directory transfers never persist single-file checkpoint data.
        let (dir_done, dir_partial, dir_acked, dir_dev, dir_ino) =
            checkpoint_fields_for_ledger(true, 262_144, Some(&cp));
        assert_eq!(dir_done, 262_144);
        assert!(dir_partial.is_empty());
        assert_eq!(dir_acked, 0);
        assert_eq!(dir_dev, None);
        assert_eq!(dir_ino, None);

        // Resuming uses checkpoint_acked (not done_bytes) and never seeds a checkpoint for dirs.
        let entry = nekoterm_store::TransferLedgerEntry {
            id: "sftp:ck".into(),
            protocol: nekoterm_store::TransferProtocol::Sftp,
            direction: nekoterm_store::TransferDirection::Download,
            host_key: "host:a@b:22".into(),
            host_label: "b".into(),
            name: "big.bin".into(),
            local_path: "/tmp/big.bin".into(),
            remote_path: "/srv/big.bin".into(),
            total_bytes: Some(1_000_000),
            done_bytes: 262_144,
            checkpoint_acked: 65_536,
            is_dir: false,
            status: nekoterm_store::TransferStatus::Interrupted,
            error_text: String::new(),
            partial_name: ".big.bin.0123456789abcdef.nekopart".into(),
            local_dev: Some(11),
            local_ino: Some(22),
            write_seq: 3,
            created_at: 10,
            updated_at: 20,
        };
        let seeded = resume_checkpoint_from_entry(&entry, false).expect("file checkpoint");
        assert_eq!(seeded.acked, 65_536);
        assert!(resume_checkpoint_from_entry(&entry, true).is_none());
    }

    #[test]
    fn duplicate_resume_is_rejected_and_close_persists_cancelled() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let mut board = Board::default();
        let tid = TransferId(7);
        board.add(Row::new(tid, 1, "archive.tar".into(), Direction::Download));
        let mut ledger_meta = HashMap::new();
        ledger_meta.insert(
            tid,
            SftpLedgerMeta {
                ledger_id: "sftp:dup".into(),
                local_path: "/tmp/archive.tar".into(),
                remote_path: "/srv/archive.tar".into(),
                is_dir: false,
                write_seq: 2,
                created_at: 100,
                last_saved: None,
            },
        );
        // Seed Active row with write_seq = 2 in SQLite.
        store
            .upsert_transfer(&nekoterm_store::TransferLedgerEntry {
                id: "sftp:dup".into(),
                protocol: nekoterm_store::TransferProtocol::Sftp,
                direction: nekoterm_store::TransferDirection::Download,
                host_key: "host:a@b:22".into(),
                host_label: "b".into(),
                name: "archive.tar".into(),
                local_path: "/tmp/archive.tar".into(),
                remote_path: "/srv/archive.tar".into(),
                total_bytes: Some(1024),
                done_bytes: 512,
                checkpoint_acked: 512,
                is_dir: false,
                status: nekoterm_store::TransferStatus::Active,
                error_text: String::new(),
                partial_name: ".archive.tar.0123456789abcdef.nekopart".into(),
                local_dev: Some(1),
                local_ino: Some(2),
                write_seq: 2,
                created_at: 100,
                updated_at: 200,
            })
            .unwrap();

        // Duplicate resume for same ledger_id is detected while unfinished.
        assert!(has_unfinished_ledger_id_in(
            &board,
            &ledger_meta,
            "sftp:dup"
        ));
        assert!(!has_unfinished_ledger_id_in(
            &board,
            &ledger_meta,
            "sftp:other"
        ));

        // Closing builds Cancelled entries with write_seq = 3 and empty partial_name.
        let cancelled =
            build_cancelled_ledger_entries(false, "host:a@b:22", "b", &board, &mut ledger_meta);
        assert_eq!(cancelled.len(), 1);
        assert_eq!(
            cancelled[0].status,
            nekoterm_store::TransferStatus::Cancelled
        );
        assert_eq!(cancelled[0].write_seq, 3);
        assert!(cancelled[0].partial_name.is_empty());
        assert_eq!(cancelled[0].checkpoint_acked, 0);
        // Second call (e.g. Drop after shutdown) produces nothing.
        assert!(
            build_cancelled_ledger_entries(false, "host:a@b:22", "b", &board, &mut ledger_meta)
                .is_empty()
        );

        for entry in &cancelled {
            store.upsert_transfer(entry).unwrap();
        }
        let stored = store.list_transfers(10).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].status, nekoterm_store::TransferStatus::Cancelled);
        assert!(stored[0].partial_name.is_empty());
        assert_eq!(stored[0].write_seq, 3);
    }

    #[test]
    fn close_decision_asks_while_sync_ops_are_active() {
        assert_eq!(
            combine_close_decision(CloseDecision::Close, 0, Vec::new(), Vec::new(), 0),
            CloseDecision::Close
        );
        assert_eq!(
            combine_close_decision(CloseDecision::Close, 0, Vec::new(), Vec::new(), 1),
            CloseDecision::Ask {
                running: 1,
                queued: 0,
                paused: 0,
                waiting: 0,
                failed: 0,
                edits: 0,
                unsent: Vec::new(),
                places: Vec::new(),
            }
        );
    }

    #[tokio::test]
    async fn sync_ops_run_drop_cancels_token_and_aborts_handle() {
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        let handle = tokio::spawn(async move {
            c2.cancelled().await;
        });
        let run = SyncOpsRun {
            id: 1,
            owner: None,
            cancel: cancel.clone(),
            handle: Some(handle),
        };
        assert!(!cancel.is_cancelled());
        drop(run);
        assert!(cancel.is_cancelled());
    }
}

#[cfg(all(test, not(windows)))]
mod focus_tests {
    use super::*;
    use gpui::{Keystroke, Modifiers, TestAppContext, VisualTestContext, size};

    fn changed_skip() -> TransferResult {
        TransferResult::File(FileOutcome::Skipped(SkipReason::ChangedSinceScan))
    }

    type Toasts = Rc<RefCell<Vec<(ToastLevel, String)>>>;

    /// Put rows (id, state) of one Compare & Sync batch on the view and record its toasts.
    fn sync_batch(
        view: &Entity<FilesView>,
        vcx: &mut VisualTestContext,
        rows: &[(u64, RowState)],
    ) -> Toasts {
        let toasts: Toasts = Rc::new(Default::default());
        let sub = toasts.clone();
        vcx.update(|_, cx| {
            cx.subscribe(view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Toast(lvl, text)) = ev {
                    sub.borrow_mut().push((*lvl, text.clone()));
                }
            })
            .detach();
            view.update(cx, |v, _| {
                for (id, state) in rows {
                    let mut r = Row::new(TransferId(*id), 7, format!("f{id}"), Direction::Upload);
                    r.state = state.clone();
                    v.board.add(r);
                    v.batch_of.insert(TransferId(*id), 7);
                }
                v.compare_batches.insert(7, 0);
            });
        });
        toasts
    }
    /// One copy, skipped as changed since the scan, is the whole batch: it is the transfer that ends
    /// the batch, and it is still counted (one toast).
    #[gpui::test]
    fn a_single_skipped_sync_copy_raises_the_changed_toast_once(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, vcx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let toasts = sync_batch(&view, vcx, &[(1, RowState::Completed)]);
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.finished_transfer(TransferId(1), Some(&changed_skip()), cx);
                // A second look at the same end finds the batch gone: no second toast.
                v.finished_transfer(TransferId(1), Some(&changed_skip()), cx);
            });
        });
        let guard = toasts.borrow();
        assert_eq!(guard.len(), 1, "{guard:?}");
        assert_eq!(guard[0].0, ToastLevel::Warning);
        assert_eq!(guard[0].1, compare::changed_since_scan_text(1));
    }

    /// The skipped copy is the last transfer of a batch of three: the toast comes when it ends, and
    /// counts the earlier skip too; the copy that was not skipped is not counted.
    #[gpui::test]
    fn a_skipped_copy_that_ends_the_batch_is_counted_with_the_earlier_ones(
        cx: &mut TestAppContext,
    ) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, vcx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let toasts = sync_batch(
            &view,
            vcx,
            &[
                (1, RowState::Completed),
                (2, RowState::Completed),
                (3, RowState::Running),
            ],
        );
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.finished_transfer(TransferId(1), Some(&changed_skip()), cx);
                v.finished_transfer(
                    TransferId(2),
                    Some(&TransferResult::File(FileOutcome::Skipped(
                        SkipReason::Existing,
                    ))),
                    cx,
                );
            });
        });
        assert!(toasts.borrow().is_empty(), "the batch is still running");
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.board.rows[2].state = RowState::Completed;
                v.finished_transfer(TransferId(3), Some(&changed_skip()), cx);
            });
        });
        let guard = toasts.borrow();
        assert_eq!(guard.len(), 1, "{guard:?}");
        assert_eq!(guard[0].1, compare::changed_since_scan_text(2));
    }

    /// In a lagged resync, `ended_attempts` and multiple `newly_terminal` rows of the same
    /// Compare & Sync batch arrive after all rows are already terminal on the board: every report
    /// must be recorded before `note_compare_batch_end` fires its single toast.
    #[gpui::test]
    fn resync_counts_all_skipped_sync_copies_before_batch_toast(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, vcx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let toasts = sync_batch(
            &view,
            vcx,
            &[
                (1, RowState::Completed),
                (2, RowState::Completed),
                (3, RowState::Failed),
            ],
        );
        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.reconcile_resync_terminal(
                    &[(TransferId(3), 1)],
                    &[
                        (TransferId(1), Some(changed_skip())),
                        (TransferId(2), Some(changed_skip())),
                        (TransferId(3), None),
                    ],
                    cx,
                );
            });
        });
        let guard = toasts.borrow();
        assert_eq!(guard.len(), 1, "{guard:?}");
        assert_eq!(guard[0].0, ToastLevel::Warning);
        assert_eq!(guard[0].1, compare::changed_since_scan_text(2));
    }

    /// A completed listing whose row for the previewed file changed marks the preview stale,
    /// even when a filter or the hidden-file setting leaves that row out of the drawn rows.
    #[gpui::test]
    fn a_changed_row_through_list_finished_marks_the_preview_stale(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_window, cx| {
            view.update(cx, |v, cx| {
                v.cwd = RemotePath::from("/srv");
                let entry = |mtime| {
                    FileEntry::new(b".a.txt".to_vec(), FileType::File, Some(10), mtime, None)
                };
                let gn = v.listing.begin(false);
                v.listing.batch(gn, vec![entry(Some(1))]);
                v.listing.finish(gn, 0);
                let seq = v.preview.begin_load(
                    RemotePath::from("/srv"),
                    RemotePath::from("/srv/.a.txt"),
                    b".a.txt".to_vec(),
                    FileType::File,
                    ".a.txt".into(),
                    v.attach_epoch,
                    v.nav_epoch,
                );
                assert!(v.preview.accept_result_stamped(
                    seq,
                    v.attach_epoch,
                    v.nav_epoch,
                    v.attach_epoch,
                    v.nav_epoch,
                    preview::PreviewContent::Error("x".into()),
                    Some(preview_model::FileStamp {
                        size: Some(10),
                        mtime: Some(1),
                    }),
                ));
                // Same row again: still current. Hidden, so not among the drawn rows.
                let gn = v.listing.begin(true);
                v.listing.batch(gn, vec![entry(Some(1))]);
                v.listing.finish(gn, 0);
                v.list_finished(cx);
                assert_eq!(v.listing.row_of(b".a.txt"), None);
                assert!(!v.preview.is_stale());
                // The file changed on the server.
                let gn = v.listing.begin(true);
                v.listing.batch(gn, vec![entry(Some(2))]);
                v.listing.finish(gn, 0);
                v.list_finished(cx);
                assert!(v.preview.is_stale());
            });
        });
    }

    /// When a listing refresh finishes before `Msg::PreviewLoaded` arrives, `PreviewLoaded` must
    /// immediately compare its loaded stamp against the already-done listing and mark stale.
    #[gpui::test]
    fn preview_loaded_checks_already_done_listing_for_staleness(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_window, cx| {
            view.update(cx, |v, cx| {
                v.cwd = RemotePath::from("/srv");
                let gn = v.listing.begin(false);
                v.listing.batch(
                    gn,
                    vec![FileEntry::new(
                        b"a.txt".to_vec(),
                        FileType::File,
                        Some(10),
                        Some(2),
                        None,
                    )],
                );
                v.listing.finish(gn, 0);
                assert_eq!(v.listing.state, LoadState::Done);

                let seq = v.preview.begin_load(
                    RemotePath::from("/srv"),
                    RemotePath::from("/srv/a.txt"),
                    b"a.txt".to_vec(),
                    FileType::File,
                    "a.txt".into(),
                    v.attach_epoch,
                    v.nav_epoch,
                );
                let attach_epoch = v.attach_epoch;
                let nav_epoch = v.nav_epoch;
                v.on_msg(
                    Msg::PreviewLoaded {
                        seq,
                        attach_epoch,
                        nav_epoch,
                        content: preview::PreviewContent::Error("x".into()),
                        stamp: Some(preview_model::FileStamp {
                            size: Some(10),
                            mtime: Some(1),
                        }),
                    },
                    cx,
                );
                assert!(
                    v.preview.is_stale(),
                    "preview loaded with older stamp must be marked stale against done listing"
                );
            });
        });
    }

    /// `live_transfer_snapshots` propagates `is_dir` from `dests` even when no ledger metadata is
    /// recorded (such as private/temporary sessions).
    #[gpui::test]
    fn live_transfer_snapshots_preserve_is_dir_from_dests(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, true, None, cx));
        cx.update(|_, cx| {
            view.update(cx, |v, _| {
                let dir_id = TransferId(10);
                let file_id = TransferId(11);
                v.board
                    .add(Row::new(dir_id, 1, "photos".into(), Direction::Download));
                v.board
                    .add(Row::new(file_id, 1, "a.bin".into(), Direction::Download));
                v.dests.insert(
                    dir_id,
                    ops::DestInfo {
                        at: ops::Where::Local(PathBuf::from("/tmp/photos")),
                        is_dir: true,
                    },
                );
                v.dests.insert(
                    file_id,
                    ops::DestInfo {
                        at: ops::Where::Local(PathBuf::from("/tmp/a.bin")),
                        is_dir: false,
                    },
                );
                let snaps = v.live_transfer_snapshots();
                let dir_snap = snaps.iter().find(|s| s.transfer_id == dir_id).unwrap();
                let file_snap = snaps.iter().find(|s| s.transfer_id == file_id).unwrap();
                assert!(dir_snap.is_dir);
                assert!(!file_snap.is_dir);
            });
        });
    }

    /// Every field the Files view can hold the keyboard in is listed in `handles` (see the same
    /// test of the local browser).
    #[gpui::test]
    fn the_remote_browser_lists_every_focusable_child(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_, cx| {
            let v = view.read(cx);
            let listed = v.handles(cx);
            assert_eq!(listed.len(), 3, "list, path bar, filter box");
            assert!(listed.contains(&v.focus));
            assert!(listed.contains(&v.path_field.read(cx).focus_handle(cx)));
            assert!(listed.contains(&v.filter_field.read(cx).focus_handle(cx)));
        });
    }

    /// A→B→A for one docked browser: A's place is read, B (first visit) starts fresh while a path
    /// was being typed, then A's place comes back once its listing is complete; a restore whose
    /// folder fails to list does not stay pending. The listings are fed by hand (no server).
    #[gpui::test]
    fn terminal_place_round_trip_and_switch_while_typing_a_path(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let entry =
            |n: &str| FileEntry::new(n.as_bytes().to_vec(), FileType::File, Some(1), None, None);
        // Terminal A: /a with b selected and the filter "b".
        let saved = cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.cwd = RemotePath::from("/a");
                let gn = v.listing.begin(false);
                v.listing
                    .batch(gn, vec![entry("a1"), entry("b1"), entry("b2")]);
                v.listing.finish(gn, 0);
                let row = v.listing.row_of(b"b1").expect("row");
                v.sel.click(row, Mods::None, &v.listing);
                v.filter_field.update(cx, |f, cx| f.set_text("b", cx));
                v.listing.set_filter("b");
                v.place(cx).expect("a place")
            })
        });
        assert_eq!(saved.path, RemotePath::from("/a"));
        assert!(saved.sel.is_selected(b"b1"));
        assert_eq!(saved.filter, "b");
        // Switch to terminal B (first visit) while a path is being typed: the edit ends, nothing
        // of A is carried over, the folder shown stays.
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.editing_path = true;
                v.path_field.update(cx, |f, cx| f.set_text("/half-typ", cx));
                v.fresh_place(cx);
                assert!(!v.editing_path);
                assert_eq!(v.path_field.read(cx).text(), path_text(b"/a"));
                assert!(v.sel.is_empty());
                assert!(v.filter_field.read(cx).text().is_empty());
                assert_eq!(v.listing.filter(), "");
                assert_eq!(v.cwd, RemotePath::from("/a"));
            })
        });
        // Back to A: its listing arrives (b2 is gone meanwhile), then its place is put back.
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.leave_place(cx);
                let gn = v.listing.begin(true);
                v.pending_cwd = Some(saved.path.clone());
                v.note_restore(saved.clone(), false, None);
                assert_eq!(
                    v.place(cx).map(|p| p.filter),
                    Some("b".to_string()),
                    "a switch away before the listing comes saves the place being restored"
                );
                v.on_msg(Msg::Batch(gn, vec![entry("a1"), entry("b1")]), cx);
                v.on_msg(Msg::Done(gn, 0), cx);
                assert!(v.restoring.is_none());
                assert!(v.sel.is_selected(b"b1"));
                assert_eq!(v.filter_field.read(cx).text(), "b");
                assert_eq!(v.listing.filter(), "b");
            })
        });
        // A restore whose folder is gone: not left pending (with no connection the fallback
        // cannot list, so the error stays).
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.leave_place(cx);
                let gn = v.listing.begin(true);
                let gone = Place {
                    path: RemotePath::from("/a/gone"),
                    scroll_y: 0.0,
                    sel: Selection::default(),
                    filter: String::new(),
                };
                v.pending_cwd = Some(gone.path.clone());
                v.note_restore(gone, false, None);
                v.on_msg(
                    Msg::ListFailed(gn, SftpError::Protocol("no such folder".into())),
                    cx,
                );
                assert!(v.restoring.is_none());
                assert!(v.pending_cwd.is_none());
            })
        });
    }

    #[gpui::test]
    fn stale_drag_epoch_or_missing_anchor_resolves_empty(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        view.update(cx, |v, _| {
            v.cwd = RemotePath::from("/dir-a");
            v.nav_epoch = 1;
            let gn = v.listing.begin(false);
            v.listing.batch(
                gn,
                vec![FileEntry::new(
                    b"old.txt".to_vec(),
                    FileType::File,
                    Some(1),
                    None,
                    None,
                )],
            );
            v.listing.finish(gn, 0);
        });
        cx.update(|_, cx| {
            let v = view.read(cx);
            let ok = v.resolve_drag(b"old.txt", FileType::File, view.downgrade(), 1);
            assert_eq!(ok.items.len(), 1);
            assert_eq!(ok.label, "old.txt");
            let missing = v.resolve_drag(b"gone.txt", FileType::File, view.downgrade(), 1);
            assert!(missing.items.is_empty());
            assert!(missing.label.is_empty());
        });
        view.update(cx, |v, _| {
            v.cwd = RemotePath::from("/dir-b");
            v.nav_epoch = 2;
            let gn = v.listing.begin(false);
            v.listing.batch(
                gn,
                vec![FileEntry::new(
                    b"old.txt".to_vec(),
                    FileType::File,
                    Some(1),
                    None,
                    None,
                )],
            );
            v.listing.finish(gn, 0);
        });
        cx.update(|_, cx| {
            let v = view.read(cx);
            let stale = v.resolve_drag(b"old.txt", FileType::File, view.downgrade(), 1);
            assert!(stale.items.is_empty());
            assert!(stale.label.is_empty());
        });
    }

    #[gpui::test]
    fn active_edits_are_cleaned_up_on_stop_and_disconnect(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let local_path = cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/notes.txt");
                let (id, epoch, lp, _cancel) =
                    v.edits.begin_download(&remote, b"notes.txt").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"hello").unwrap();
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "notes.txt".into(),
                    lp.clone(),
                    edit::RemoteBaseline {
                        size: Some(5),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"hello"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    edit::stamp_of(&lp),
                    edit::sha256_bytes(b"hello"),
                ));
                v.start_edit_watch(cx);
                assert!(!v.edits.is_empty());
                assert!(v.edit_watch.is_some());
                assert!(lp.exists());
                assert!(matches!(
                    v.close_decision(),
                    CloseDecision::Ask { edits: 1, .. }
                ));
                // Disconnecting cleans up temp files and stops the poll timer.
                v.set_link(Link::Down("lost".into()), cx);
                assert!(v.edits.is_empty());
                assert!(v.edit_watch.is_none());
                assert_eq!(v.close_decision(), CloseDecision::Close);
                lp
            })
        });
        cx.run_until_parked();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while local_path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !local_path.exists(),
            "temp file must be removed on disconnect"
        );
    }

    #[gpui::test]
    fn connecting_keeps_edits_and_down_keeps_the_unsent_file(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let seen: Rc<RefCell<Vec<(String, PathBuf)>>> = Rc::new(Default::default());
        let seen_sub = seen.clone();
        let local_path = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::ToastOpenFolder(_, text, dir)) = ev {
                    seen_sub.borrow_mut().push((text.clone(), dir.clone()));
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.link = Link::Up;
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/notes.txt");
                let (id, epoch, lp, _cancel) =
                    v.edits.begin_download(&remote, b"notes.txt").unwrap();
                edit::write_owner_only_atomic(&lp, b"hello").unwrap();
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "notes.txt".into(),
                    lp.clone(),
                    edit::RemoteBaseline {
                        size: Some(5),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"hello"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    edit::stamp_of(&lp),
                    edit::sha256_bytes(b"hello"),
                ));
                // The user saved a change that was never uploaded.
                std::fs::write(&lp, b"hello, edited").unwrap();
                let f = std::fs::OpenOptions::new().write(true).open(&lp).unwrap();
                f.set_modified(std::time::SystemTime::now() + Duration::from_secs(30))
                    .unwrap();
                drop(f);
                // Connecting must not touch the edit.
                v.set_link(Link::Connecting, cx);
                assert!(!v.edits.is_empty());
                assert!(lp.exists());
                // The connection ended: the file is kept and named, not removed.
                v.set_link(Link::Down("lost".into()), cx);
                assert!(v.edits.is_empty());
                lp
            })
        });
        cx.run_until_parked();
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1, "one toast naming the kept file");
        assert!(seen[0].0.contains("notes.txt"), "{}", seen[0].0);
        assert!(seen[0].1.starts_with(dir.path().join("edit-kept")));
        assert_eq!(
            std::fs::read(seen[0].1.join("notes.txt")).unwrap(),
            b"hello, edited"
        );
        assert!(!local_path.exists());
    }

    /// An edit session for `/srv/notes.txt` whose saved change was never uploaded.
    fn add_unsent_edit(v: &mut FilesView, data: &std::path::Path) -> PathBuf {
        v.link = Link::Up;
        v.edits = edit::EditManager::new(data);
        let remote = RemotePath::from("/srv/notes.txt");
        let (id, epoch, lp, _cancel) = v.edits.begin_download(&remote, b"notes.txt").unwrap();
        edit::write_owner_only_atomic(&lp, b"hello").unwrap();
        assert!(v.edits.activate(
            id,
            epoch,
            remote,
            "notes.txt".into(),
            lp.clone(),
            edit::RemoteBaseline {
                size: Some(5),
                mtime: Some(100),
                mode: Some(0o644),
                remote_hash: edit::sha256_bytes(b"hello"),
                observed_at: std::time::SystemTime::now(),
            },
            edit::stamp_of(&lp),
            edit::sha256_bytes(b"hello"),
        ));
        std::fs::write(&lp, b"hello, edited").unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&lp).unwrap();
        f.set_modified(std::time::SystemTime::now() + Duration::from_secs(30))
            .unwrap();
        drop(f);
        lp
    }

    /// The kept copy of `notes.txt` under `<data>/edit-kept/*/`, if there is one.
    fn kept_notes(data: &std::path::Path) -> Option<PathBuf> {
        std::fs::read_dir(data.join("edit-kept"))
            .ok()?
            .flatten()
            .map(|d| d.path().join("notes.txt"))
            .find(|p| p.exists())
    }

    #[gpui::test]
    fn connection_lost_then_auto_reconnect_keeps_edit_sessions_in_the_view(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let lp = cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let lp = add_unsent_edit(v, dir.path());
                v.start_edit_watch(cx);
                // The connection dropped and a reconnect is scheduled: the session stays and
                // keeps watching; nothing is moved.
                v.set_link(Link::lost("lost".into(), true), cx);
                assert!(!v.edits.is_empty());
                assert!(v.edit_watch.is_some());
                assert!(lp.exists());
                // A failed attempt that schedules the next one, then an attempt.
                v.set_link(Link::lost("refused".into(), true), cx);
                v.set_link(Link::Connecting, cx);
                assert!(!v.edits.is_empty());
                v.set_link(Link::lost("refused".into(), true), cx);
                assert!(!v.edits.is_empty());
                // The reconnect gives up: stop, and the unsent file is kept.
                let down = v.link_state().without_reconnect().expect("down for good");
                v.set_link(down, cx);
                assert!(v.edits.is_empty());
                lp
            })
        });
        cx.run_until_parked();
        assert!(!lp.exists());
        assert!(kept_notes(dir.path()).is_some(), "the unsent file is kept");
    }

    #[gpui::test]
    fn file_browsers_of_one_app_share_the_edit_registry(cx: &mut TestAppContext) {
        let dir_a = tempfile::tempdir().expect("temp dir");
        let queue_a = TransferQueue::new(Default::default()).expect("queue");
        let queue_b = TransferQueue::new(Default::default()).expect("queue");
        let (a, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue_a, false, None, cx));
        let b = cx.update(|window, cx| {
            cx.new(|cx| {
                let _ = window;
                FilesView::new("host".into(), queue_b, false, None, cx)
            })
        });
        cx.update(|_, cx| {
            let remote = RemotePath::from("/srv/notes.txt");
            // Both keep the registry made for the app (the managers are not replaced here).
            a.update(cx, |v, _| {
                assert!(v.edits.begin_download(&remote, b"notes.txt").is_ok());
            });
            b.update(cx, |v, _| {
                let err = v
                    .edits
                    .begin_download(&remote, b"notes.txt")
                    .expect_err("the file is being edited in the other browser");
                assert!(err.contains("notes.txt"), "{err}");
            });
        });
        drop(dir_a);
    }

    #[gpui::test]
    fn shutdown_keeps_the_unsent_edit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let lp = cx.update(|_, cx| {
            view.update(cx, |v, _| {
                let lp = add_unsent_edit(v, dir.path());
                let _rx = v.shutdown(Duration::from_secs(1));
                assert!(v.edits.is_empty());
                lp
            })
        });
        let kept = kept_notes(dir.path()).expect("the unsent file is kept");
        assert_eq!(std::fs::read(kept).unwrap(), b"hello, edited");
        assert!(!lp.exists(), "the file left edit-tmp/<session>");
    }

    #[gpui::test]
    fn dropping_the_view_keeps_the_unsent_edit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let entity = cx.new(|cx| FilesView::new("host".into(), queue, false, None, cx));
        let lp = entity.update(cx, |v, _| add_unsent_edit(v, dir.path()));
        drop(entity);
        // A dropped handle is released when effects are flushed, at the end of an update.
        cx.update(|_| {});
        cx.run_until_parked();
        let kept = kept_notes(dir.path()).expect("the unsent file is kept");
        assert_eq!(std::fs::read(kept).unwrap(), b"hello, edited");
        assert!(!lp.exists(), "the file left edit-tmp/<session>");
    }

    #[gpui::test]
    fn keep_unsent_before_drop_keeps_the_unsent_edit(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let (lp, text) = cx.update(|_, cx| {
            view.update(cx, |v, _| {
                let lp = add_unsent_edit(v, dir.path());
                (lp, v.keep_unsent_before_drop("Target changed."))
            })
        });
        assert!(text.is_some_and(|t| t.contains("notes.txt")));
        let kept = kept_notes(dir.path()).expect("the unsent file is kept");
        assert_eq!(std::fs::read(kept).unwrap(), b"hello, edited");
        assert!(!lp.exists(), "the file left edit-tmp/<session>");
    }

    #[gpui::test]
    fn link_back_after_connecting_retries_unsent_edits(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.link = Link::Up;
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/notes.txt");
                let (id, epoch, lp, _cancel) =
                    v.edits.begin_download(&remote, b"notes.txt").unwrap();
                edit::write_owner_only_atomic(&lp, b"hello").unwrap();
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "notes.txt".into(),
                    lp.clone(),
                    edit::RemoteBaseline {
                        size: Some(5),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"hello"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    edit::stamp_of(&lp),
                    edit::sha256_bytes(b"hello"),
                ));
                std::fs::write(&lp, b"hello, edited").unwrap();
                let f = std::fs::OpenOptions::new().write(true).open(&lp).unwrap();
                f.set_modified(std::time::SystemTime::now() + Duration::from_secs(30))
                    .unwrap();
                drop(f);
                // A failed upload marked the stamp handled.
                let stamp = edit::stamp_of(&lp);
                v.edits.find_by_id_mut(id).unwrap().local_handled = stamp;
                v.set_link(Link::Connecting, cx);
                assert_eq!(v.edits.sessions()[0].local_handled, stamp);
                // The connection comes back.
                v.set_link(Link::Up, cx);
                let s = &v.edits.sessions()[0];
                assert_eq!(
                    s.local_handled, s.uploaded,
                    "the poll picks the file up again"
                );
                // The close question names the unsent file.
                let CloseDecision::Ask { unsent, .. } = v.close_decision() else {
                    panic!("an unsent edit must make close ask");
                };
                assert_eq!(unsent, vec!["notes.txt".to_string()]);
            })
        });
    }

    #[gpui::test]
    fn sync_ops_lifecycle_blocks_close_and_cancels_on_disconnect_and_shutdown(
        cx: &mut TestAppContext,
    ) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                assert_eq!(v.close_decision(), CloseDecision::Close);

                let cancel1 = CancellationToken::new();
                v.sync_ops = Some(SyncOpsRun {
                    id: 1,
                    owner: None,
                    cancel: cancel1.clone(),
                    handle: None,
                });
                assert!(matches!(
                    v.close_decision(),
                    CloseDecision::Ask { running: 1, .. }
                ));

                // Disconnect cancels the active sync-ops task and clears state.
                v.set_link(Link::Down("lost".into()), cx);
                assert!(cancel1.is_cancelled());
                assert!(v.sync_ops.is_none());
                assert_eq!(v.close_decision(), CloseDecision::Close);

                // Shutdown also cancels an active sync-ops task and clears state.
                let cancel2 = CancellationToken::new();
                v.sync_ops = Some(SyncOpsRun {
                    id: 2,
                    owner: None,
                    cancel: cancel2.clone(),
                    handle: None,
                });
                assert!(matches!(
                    v.close_decision(),
                    CloseDecision::Ask { running: 1, .. }
                ));
                let _rx = v.shutdown(Duration::from_millis(50));
                assert!(cancel2.is_cancelled());
                assert!(v.sync_ops.is_none());
                assert_eq!(v.close_decision(), CloseDecision::Close);
            });
        });
    }

    struct FilesKeyHost {
        view: Entity<FilesView>,
        propagated: Rc<std::cell::Cell<usize>>,
    }

    impl Render for FilesKeyHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let propagated = self.propagated.clone();
            div()
                .size_full()
                .on_key_down(move |_ev, _w, _cx| {
                    propagated.set(propagated.get() + 1);
                })
                .child(self.view.clone())
        }
    }

    #[gpui::test]
    fn cmd_keys_outside_afl_do_not_navigate_delete_or_type_to_find(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let propagated = Rc::new(std::cell::Cell::new(0));
        let events = Rc::new(RefCell::new(Vec::<String>::new()));
        let prop_in = propagated.clone();
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(move |_, cx| {
            let view = cx.new(|cx| FilesView::new("host".into(), queue, false, None, cx));
            FilesKeyHost {
                view,
                propagated: prop_in,
            }
        });
        cx.simulate_resize(size(px(800.0), px(500.0)));
        let view = host.read_with(cx, |h, _| h.view.clone());
        let events_in = events.clone();
        cx.update(|window, cx| {
            cx.subscribe(&view, move |_v, ev, _| match ev {
                FilesEvent::App(_) => events_in.borrow_mut().push("app".into()),
                FilesEvent::Leave => events_in.borrow_mut().push("leave".into()),
                FilesEvent::Menu(_) => events_in.borrow_mut().push("menu".into()),
                FilesEvent::TitleChanged
                | FilesEvent::Flight(_)
                | FilesEvent::Attention
                | FilesEvent::TransfersChanged
                | FilesEvent::LocalChanged(_)
                | FilesEvent::CopyToServer(_) => {}
            })
            .detach();
            view.update(cx, |v, _cx| {
                v.cwd = RemotePath::from("/parent/child");
                let gn = v.listing.begin(false);
                v.listing.batch(
                    gn,
                    vec![
                        FileEntry::new(b"alpha.txt".to_vec(), FileType::File, None, None, None),
                        FileEntry::new(b"charlie.txt".to_vec(), FileType::File, None, None, None),
                        FileEntry::new(b"kilo.txt".to_vec(), FileType::File, None, None, None),
                    ],
                );
                v.listing.finish(gn, 0);
                v.sel.move_to(0, false, &v.listing);
                v.focus.focus(window);
            });
            window.refresh();
        });
        cx.run_until_parked();

        for (key, key_char) in [
            ("k", Some("k")),
            ("c", Some("c")),
            ("backspace", None),
            ("delete", None),
            ("down", None),
        ] {
            cx.simulate_event(KeyDownEvent {
                keystroke: Keystroke {
                    modifiers: Modifiers::command(),
                    key: key.into(),
                    key_char: key_char.map(Into::into),
                },
                is_held: false,
            });
            cx.run_until_parked();
        }

        view.read_with(cx, |v, _| {
            assert!(
                !v.find.is_active(Instant::now()),
                "Cmd+K / Cmd+C must not trigger type-to-find"
            );
            assert_eq!(
                v.sel.cursor_row(&v.listing),
                Some(0),
                "Cmd+Down / Cmd+K / Cmd+C must not move cursor"
            );
            assert_eq!(
                v.cwd,
                RemotePath::from("/parent/child"),
                "Cmd+Backspace must not navigate up"
            );
            assert!(v.pending_cwd.is_none());
        });
        assert!(
            events.borrow().is_empty(),
            "Cmd+Delete must not open delete prompt: {:?}",
            events.borrow()
        );
        assert_eq!(
            propagated.get(),
            5,
            "unhandled Cmd keys must propagate without stop_propagation"
        );
    }

    #[gpui::test]
    fn private_tabs_refuse_local_editing_with_clear_message(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, true, None, cx));
        let toasts: Rc<RefCell<Vec<(ToastLevel, String)>>> = Rc::new(Default::default());
        let toasts_sub = toasts.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Toast(lvl, text)) = ev {
                    toasts_sub.borrow_mut().push((*lvl, text.clone()));
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.link = Link::Up;
                v.start_edit_selected(cx);
            });
        });
        let guard = toasts.borrow();
        assert_eq!(guard.len(), 1);
        assert_eq!(guard[0].0, ToastLevel::Warning);
        assert!(guard[0].1.contains("disabled in Private tabs"));
    }

    #[gpui::test]
    fn failed_edit_upload_marks_stamp_handled_and_stops_retry_toast_loop(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let toasts: Rc<RefCell<Vec<(ToastLevel, String)>>> = Rc::new(Default::default());
        let toasts_sub = toasts.clone();

        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Toast(lvl, text)) = ev {
                    toasts_sub.borrow_mut().push((*lvl, text.clone()));
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/app.conf");
                let (id, epoch, lp, _) = v.edits.begin_download(&remote, b"app.conf").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                let init_stamp = edit::stamp_of(&lp);
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "app.conf".into(),
                    lp.clone(),
                    edit::RemoteBaseline {
                        size: Some(2),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"v1"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    init_stamp,
                    edit::sha256_bytes(b"v1"),
                ));

                // User saves v2 locally; upload fails.
                let failed_stamp = (std::time::UNIX_EPOCH + Duration::from_secs(200), 2u64);
                let snap = v.edits.next_snapshot_path(id);
                v.on_msg(
                    Msg::EditUploaded {
                        id,
                        epoch,
                        stamp: failed_stamp,
                        hash: edit::sha256_bytes(b"v2"),
                        snapshot_path: snap,
                        result: Err(SftpError::SessionClosed),
                    },
                    cx,
                );
                assert_eq!(
                    v.edits.find_by_id_mut(id).unwrap().local_handled,
                    Some(failed_stamp)
                );

                // Simulate 4 poll ticks seeing the same failed_stamp: zero retries!
                for _ in 0..4 {
                    let pe = v.edit_poll_epoch;
                    v.on_edit_polled(pe, vec![(id, epoch, Some(failed_stamp))], cx);
                    assert!(!v.edits.find_by_id_mut(id).unwrap().in_flight);
                }
            });
        });
        let guard = toasts.borrow();
        assert_eq!(guard.len(), 1, "expected only 1 warning toast: {guard:?}");
        assert_eq!(guard[0].0, ToastLevel::Warning);
    }

    /// Closing a browser with an unsent edit keeps the file with its origin note and leaves the
    /// sentence and folder for the owner (the root) to show in an Open-folder toast.
    #[gpui::test]
    fn closing_a_browser_keeps_unsent_edits_and_hands_over_the_toast(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.edits = edit::EditManager::new(dir.path());
                v.edits.set_origin(edit::EditOrigin {
                    host: "host".into(),
                    connection: "me@host:22".into(),
                    bookmark: None,
                });
                let remote = RemotePath::from("/srv/app.conf");
                let (id, epoch, lp, _) = v.edits.begin_download(&remote, b"app.conf").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                let stamp = edit::stamp_of(&lp);
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "app.conf".into(),
                    lp.clone(),
                    edit::RemoteBaseline {
                        size: Some(2),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"v1"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    stamp,
                    edit::sha256_bytes(b"v1"),
                ));
                std::fs::write(&lp, b"v2 edited").unwrap();
                let f = std::fs::OpenOptions::new().write(true).open(&lp).unwrap();
                f.set_modified(std::time::SystemTime::now() + Duration::from_secs(30))
                    .unwrap();
                drop(f);
                let _rx = v.shutdown(Duration::from_secs(1));
                let (text, kept) = v.take_kept_on_close().expect("a toast for the owner");
                assert!(kept.starts_with(dir.path().join("edit-kept")));
                assert!(text.contains("app.conf"), "{text}");
                assert!(kept.join("app.conf").exists());
                let note = std::fs::read_to_string(kept.join(edit::sidecar_name("app.conf")))
                    .expect("origin note");
                assert!(note.contains("Connection: me@host:22"), "{note}");
                assert!(note.contains("Remote path: /srv/app.conf"), "{note}");
                // Not announced until the owner shows the toast.
                assert!(kept.join(edit::UNANNOUNCED_NAME).exists());
                edit::mark_announced(&kept);
                assert!(!kept.join(edit::UNANNOUNCED_NAME).exists());
                assert!(v.take_kept_on_close().is_none(), "handed over once");
            });
        });
    }
    /// A saved edit of a session that was not confirmed for Production is held while the
    /// browser's lock is on: the bar says why, one question is asked (not one per save), and when
    /// the lock goes off the next poll goes on to the upload step.
    #[gpui::test]
    fn prod_lock_on_unconfirmed_edit_is_held_then_released(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let asks: Rc<RefCell<usize>> = Rc::new(Default::default());
        let asks_sub = asks.clone();
        let (id, epoch, lp) = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Open(DialogKind::Confirm(_))) = ev {
                    *asks_sub.borrow_mut() += 1;
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.edits = edit::EditManager::new(dir.path());
                v.link = Link::Up;
                // The edit started with the lock off; it turns on afterwards.
                let remote = RemotePath::from("/srv/app.conf");
                let (id, epoch, lp, _) = v.edits.begin_download(&remote, b"app.conf").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                let stamp = edit::stamp_of(&lp);
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "app.conf".into(),
                    lp.clone(),
                    edit::RemoteBaseline {
                        size: Some(2),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"v1"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    stamp,
                    edit::sha256_bytes(b"v1"),
                ));
                v.set_prod_lock(
                    Some(ProdLockInfo {
                        reason: ProdLockReason::OwnTab {
                            label: "Prod".into(),
                        },
                    }),
                    cx,
                );
                (id, epoch, lp)
            })
        });
        let save_and_poll = |cx: &mut VisualTestContext, text: &[u8]| {
            std::fs::write(&lp, text).unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&lp).unwrap();
            f.set_modified(std::time::SystemTime::now() + Duration::from_secs(30))
                .unwrap();
            drop(f);
            // Two polls with the same stamp make a read.
            for _ in 0..2 {
                cx.update(|_, cx| {
                    view.update(cx, |v, cx| {
                        let pe = v.edit_poll_epoch;
                        v.on_edit_polled(pe, vec![(id, epoch, edit::stamp_of(&lp))], cx);
                    })
                });
            }
            cx.run_until_parked();
        };
        let state = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                view.update(cx, |v, _| {
                    let s = v.edits.find_by_id_mut(id).unwrap();
                    (s.state(), s.in_flight)
                })
            })
        };
        save_and_poll(cx, b"v2");
        assert_eq!(
            state(cx),
            (
                edit::EditState::NotUploaded(edit::UnsentReason::ProdLocked),
                false
            ),
            "held, nothing uploading"
        );
        assert_eq!(*asks.borrow(), 1, "one question");
        save_and_poll(cx, b"v3 longer");
        assert_eq!(
            state(cx).0,
            edit::EditState::NotUploaded(edit::UnsentReason::ProdLocked)
        );
        assert_eq!(*asks.borrow(), 1, "a later save does not ask again");
        // The lock goes off: the next poll goes on (it stops at the missing connection).
        cx.update(|_, cx| view.update(cx, |v, cx| v.set_prod_lock(None, cx)));
        // No new save: the same stamp twice is enough for the held file to be picked up.
        for _ in 0..2 {
            cx.update(|_, cx| {
                view.update(cx, |v, cx| {
                    let pe = v.edit_poll_epoch;
                    v.on_edit_polled(pe, vec![(id, epoch, edit::stamp_of(&lp))], cx);
                })
            });
        }
        cx.run_until_parked();
        assert_ne!(
            state(cx).0,
            edit::EditState::NotUploaded(edit::UnsentReason::ProdLocked)
        );
        assert_eq!(*asks.borrow(), 1);
    }

    /// The Production answer given when an edit was started belongs to the lock-on period it was
    /// asked in: a download that spans the lock going off and on again is not confirmed (its saves
    /// are held and asked about), one with no change is, and a start answered for an earlier
    /// period is dropped before any download begins.
    #[gpui::test]
    fn edit_started_after_a_lock_off_on_is_not_confirmed(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let asks: Rc<RefCell<usize>> = Rc::new(Default::default());
        let asks_sub = asks.clone();
        let lock = || {
            Some(ProdLockInfo {
                reason: ProdLockReason::OwnTab {
                    label: "Prod".into(),
                },
            })
        };
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Open(DialogKind::Confirm(_))) = ev {
                    *asks_sub.borrow_mut() += 1;
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.edits = edit::EditManager::new(dir.path());
                v.link = Link::Up;
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                v.set_prod_lock(lock(), cx);
            })
        });
        // Starts an edit (the download is faked) and answers EditStarted as the download ends.
        let start = |cx: &mut VisualTestContext, name: &str, confirmed: bool, period: u64| {
            cx.update(|_, cx| {
                view.update(cx, |v, cx| {
                    let remote = RemotePath::from(format!("/srv/{name}").as_str());
                    let (id, epoch, lp, _) =
                        v.edits.begin_download(&remote, name.as_bytes()).unwrap();
                    edit::create_owner_only_dir(lp.parent().unwrap()).unwrap();
                    edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                    let stamp = edit::stamp_of(&lp);
                    v.on_msg(
                        Msg::EditStarted {
                            id,
                            epoch,
                            remote_path: remote,
                            display_name: name.into(),
                            local_path: lp.clone(),
                            prod_confirmed: confirmed,
                            prod_period: period,
                            result: Ok(edit::DownloadedEdit {
                                baseline: edit::RemoteBaseline {
                                    size: Some(2),
                                    mtime: Some(100),
                                    mode: Some(0o644),
                                    remote_hash: edit::sha256_bytes(b"v1"),
                                    observed_at: std::time::SystemTime::now(),
                                },
                                local_stamp: stamp,
                                local_hash: edit::sha256_bytes(b"v1"),
                                open_err: None,
                            }),
                        },
                        cx,
                    );
                    (id, epoch, lp)
                })
            })
        };
        let save_and_state = |cx: &mut VisualTestContext, (id, epoch, lp): &(u64, u64, PathBuf)| {
            std::fs::write(lp, b"v2 changed").unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(lp).unwrap();
            f.set_modified(std::time::SystemTime::now() + Duration::from_secs(30))
                .unwrap();
            drop(f);
            for _ in 0..2 {
                cx.update(|_, cx| {
                    view.update(cx, |v, cx| {
                        let pe = v.edit_poll_epoch;
                        v.on_edit_polled(pe, vec![(*id, *epoch, edit::stamp_of(lp))], cx);
                    })
                });
            }
            cx.run_until_parked();
            cx.update(|_, cx| view.update(cx, |v, _| v.edits.find_by_id_mut(*id).unwrap().state()))
        };
        let held = edit::EditState::NotUploaded(edit::UnsentReason::ProdLocked);
        let period =
            |cx: &mut VisualTestContext| cx.update(|_, cx| view.update(cx, |v, _| v.prod_period));

        // The question was answered in this period and nothing changed: confirmed, not held.
        let p0 = period(cx);
        let same = start(cx, "same.conf", true, p0);
        assert_ne!(save_and_state(cx, &same), held, "a current answer is kept");
        assert_eq!(*asks.borrow(), 0);

        // The lock went off and on while the download ran: the old answer does not count.
        cx.update(|_, cx| view.update(cx, |v, cx| v.set_prod_lock(None, cx)));
        cx.update(|_, cx| view.update(cx, |v, cx| v.set_prod_lock(lock(), cx)));
        assert_ne!(period(cx), p0);
        let spanned = start(cx, "spanned.conf", true, p0);
        assert_eq!(save_and_state(cx, &spanned), held, "held, not confirmed");
        assert_eq!(*asks.borrow(), 1, "asked once");

        // The user answers a question of the old period after the lock went off and on again:
        // no download starts at all.
        let remote = RemotePath::from("/srv/late.conf");
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.begin_edit_download(
                    remote.clone(),
                    b"late.conf".to_vec(),
                    "late.conf".into(),
                    Some(p0),
                    cx,
                );
                assert!(
                    !v.edits.is_pending(&remote),
                    "no download for a stale answer"
                );
                assert!(v.edits.find_by_path(&remote).is_none());
            })
        });
    }

    /// An edit-conflict dialog that is open when the lock turns on ignores an Overwrite that was
    /// not armed; Cancel still answers.
    #[gpui::test]
    fn edit_conflict_dialog_ignores_unarmed_overwrite_after_lock_turns_on(cx: &mut TestAppContext) {
        let (dialog, cx) = cx.add_window_view(|_, cx| {
            edit::EditConflictDialog::new("The file changed.".into(), false, cx)
        });
        let got: Rc<RefCell<Vec<edit::EditConflictChoice>>> = Rc::new(Default::default());
        let got_sub = got.clone();
        cx.update(|_, cx| {
            cx.subscribe(&dialog, move |_, ev: &edit::EditConflictChoice, _| {
                got_sub.borrow_mut().push(*ev);
            })
            .detach();
            dialog.update(cx, |d, cx| d.set_prod_lock(true, cx));
        });
        // Past the dialog's grace period, so only the arming can refuse.
        std::thread::sleep(Duration::from_millis(600));
        cx.update(|_, cx| {
            dialog.update(cx, |d, cx| {
                d.choose(edit::EditConflictChoice::Overwrite, cx)
            });
        });
        assert!(got.borrow().is_empty(), "unarmed Overwrite is ignored");
        cx.update(|_, cx| {
            dialog.update(cx, |d, cx| d.choose(edit::EditConflictChoice::Cancel, cx));
        });
        assert_eq!(*got.borrow(), vec![edit::EditConflictChoice::Cancel]);
    }
    #[gpui::test]
    fn disconnect_closes_open_chmod_dialog(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let closed: Rc<RefCell<Vec<gpui::EntityId>>> = Rc::new(Default::default());
        let closed_sub = closed.clone();

        let dialog_id = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::CloseDialogOf(eid)) = ev {
                    closed_sub.borrow_mut().push(*eid);
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.link = Link::Up;
                let entry = FileEntry::new(
                    b"a.sh".to_vec(),
                    FileType::File,
                    Some(10),
                    Some(0),
                    Some(0o100_644),
                );
                let gn = v.listing.begin(false);
                v.listing.batch(gn, vec![entry]);
                v.listing.promote(gn);
                v.listing.finish(gn, 0);
                v.sel.click(0, Mods::None, &v.listing);
                v.show_chmod(cx);
                let eid = v
                    .chmod_dialog
                    .as_ref()
                    .expect("chmod dialog open")
                    .0
                    .entity_id();
                v.set_link(Link::Connecting, cx);
                assert!(v.chmod_dialog.is_none());
                eid
            })
        });
        assert!(closed.borrow().contains(&dialog_id));
    }

    #[gpui::test]
    fn disconnect_closes_open_symlink_dialog(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let closed: Rc<RefCell<Vec<gpui::EntityId>>> = Rc::new(Default::default());
        let closed_sub = closed.clone();

        let dialog_id = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::CloseDialogOf(eid)) = ev {
                    closed_sub.borrow_mut().push(*eid);
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.link = Link::Up;
                v.show_symlink_dialog(Some("target.txt".into()), cx);
                let eid = v
                    .symlink_dialog
                    .as_ref()
                    .expect("symlink dialog open")
                    .0
                    .entity_id();
                assert!(v.open_dialog_entities().contains(&eid));
                v.set_link(Link::Connecting, cx);
                assert!(v.symlink_dialog.is_none());
                eid
            })
        });
        assert!(closed.borrow().contains(&dialog_id));
    }

    #[gpui::test]
    fn prod_lock_mid_dialog_aborts_symlink_creation(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let toasts: Rc<RefCell<Vec<String>>> = Rc::new(Default::default());
        let toasts_sub = toasts.clone();

        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Toast(_, msg)) = ev {
                    toasts_sub.borrow_mut().push(msg.clone());
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.link = Link::Up;
                v.set_prod_lock(
                    Some(ProdLockInfo {
                        reason: ProdLockReason::OwnTab {
                            label: "Production".into(),
                        },
                    }),
                    cx,
                );
                let folder = v.here();
                // Simulate a confirm from a dialog opened before prod lock turned on.
                v.apply_symlink(folder, "cur".into(), "../v2".into(), false, cx);
            });
        });
        assert!(
            toasts
                .borrow()
                .iter()
                .any(|m| m.contains("Production lock became active")),
            "expected TOCTOU abort toast, got {:?}",
            toasts.borrow()
        );
    }

    #[gpui::test]
    fn stale_remote_properties_symlink_target_is_dropped(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let opened: Rc<RefCell<Vec<String>>> = Rc::new(Default::default());
        let opened_sub = opened.clone();

        let (stale_seq, current_seq) = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))) = ev {
                    opened_sub.borrow_mut().push(spec.title.clone());
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.link = Link::Up;
                v.cwd = RemotePath::from("/srv");
                let entry = FileEntry::new(
                    b"ln".to_vec(),
                    FileType::Symlink,
                    Some(0),
                    Some(0),
                    Some(0o120_777),
                );
                let gn = v.listing.begin(false);
                v.listing.batch(gn, vec![entry]);
                v.listing.promote(gn);
                v.listing.finish(gn, 0);
                v.sel.click(0, Mods::None, &v.listing);
                // First show_properties advances properties_seq; second advances it further.
                v.show_properties(cx);
                let stale_seq = v.properties_seq;
                v.show_properties(cx);
                let current_seq = v.properties_seq;
                assert!(current_seq > stale_seq);
                (stale_seq, current_seq)
            })
        });
        cx.run_until_parked();
        let base = opened.borrow().len();

        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let folder = v.here();
                let entry = v.listing.at(0).cloned().expect("listing entry");

                // Stale seq response must be dropped.
                v.on_msg(
                    Msg::PropertiesLinkTarget {
                        seq: stale_seq,
                        folder: folder.clone(),
                        entry: entry.clone(),
                        path_text: "/srv/ln".into(),
                        target: Ok(b"old-target".to_vec()),
                    },
                    cx,
                );
                // Current seq response opens the dialog.
                v.on_msg(
                    Msg::PropertiesLinkTarget {
                        seq: current_seq,
                        folder,
                        entry,
                        path_text: "/srv/ln".into(),
                        target: Ok(b"new-target".to_vec()),
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();
        assert_eq!(opened.borrow().len(), base + 1);
    }

    #[gpui::test]
    fn standalone_edit_path_toggles_editing_and_focuses_path_field(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                assert!(!v.editing_path);
                v.bar(BarAction::EditPath, window, cx);
                assert!(v.editing_path);
                assert!(v.path_field.read(cx).focus_handle(cx).is_focused(window));
            });
        });
    }

    #[gpui::test]
    fn standalone_editing_path_exits_on_blur_and_navigation(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.simulate_resize(gpui::size(px(800.0), px(400.0)));
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.bar(BarAction::EditPath, window, cx);
                assert!(v.editing_path);
            });
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.bar(BarAction::Filter, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(
                !v.editing_path,
                "moving focus to filter_field must exit editing_path via on_blur"
            );
        });

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.bar(BarAction::EditPath, window, cx);
                assert!(v.editing_path);
                v.go_up(cx);
                assert!(!v.editing_path, "go_up must exit editing_path");
                v.bar(BarAction::EditPath, window, cx);
                assert!(v.editing_path);
                v.set_link(Link::Connecting, cx);
                assert!(!v.editing_path, "disconnect must exit editing_path");
            });
        });
    }

    /// Moving a `FilesView` to another host window clears its old `_path_blur` subscription so
    /// `ensure_path_blur` binds to the new window instead of keeping a dead subscription.
    #[gpui::test]
    fn path_blur_resets_when_host_window_changes_and_resubscribes_in_new_window(
        cx: &mut TestAppContext,
    ) {
        let queue1 = TransferQueue::new(Default::default()).expect("queue");
        let queue2 = TransferQueue::new(Default::default()).expect("queue");
        let w1 = cx.add_window(|_, cx| FilesView::new("host".into(), queue1, false, None, cx));
        let w2 = cx.add_window(|_, cx| FilesView::new("host2".into(), queue2, false, None, cx));
        let (view, id1) = w1
            .update(cx, |_, window, cx| {
                (cx.entity(), window.window_handle().window_id())
            })
            .expect("w1");
        let id2 = w2
            .update(cx, |_, window, _| window.window_handle().window_id())
            .expect("w2");
        assert_ne!(id1, id2);

        w1.update(cx, |v, window, cx| {
            v.set_host_window(id1);
            v.ensure_path_blur(window, cx);
            assert_eq!(v._path_blur.as_ref().map(|(w, _)| *w), Some(id1));
            // Same host window keeps the existing subscription.
            v.set_host_window(id1);
            assert_eq!(v._path_blur.as_ref().map(|(w, _)| *w), Some(id1));
            // Moving to another host window drops the old window's blur subscription.
            v.set_host_window(id2);
            assert!(v._path_blur.is_none());
        })
        .expect("w1 update");

        w2.update(cx, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.ensure_path_blur(window, cx);
                assert_eq!(v._path_blur.as_ref().map(|(w, _)| *w), Some(id2));
            });
        })
        .expect("w2 update");
    }

    /// Mutating an `EditSession` in `on_edit_polled`, `on_edit_read`, or `Msg::EditUploaded` must
    /// call `cx.notify()` so the edits status bar repaints immediately.
    #[gpui::test]
    fn edit_poll_read_and_upload_notify_on_state_mutations(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let notified = Rc::new(std::cell::Cell::new(0usize));
        let n = notified.clone();
        let (id, epoch, pe, hash_v1) = cx.update(|_, cx| {
            cx.observe(&view, move |_, _| n.set(n.get() + 1)).detach();
            view.update(cx, |v, _| {
                v.link = Link::Up;
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/app.conf");
                let (id, epoch, lp, _) = v.edits.begin_download(&remote, b"app.conf").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                let init_stamp = edit::stamp_of(&lp);
                let hash_v1 = edit::sha256_bytes(b"v1");
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "app.conf".into(),
                    lp,
                    edit::RemoteBaseline {
                        size: Some(2),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: hash_v1,
                        observed_at: std::time::SystemTime::now(),
                    },
                    init_stamp,
                    hash_v1,
                ));
                (id, epoch, v.edit_poll_epoch, hash_v1)
            })
        });

        // First poll sees a new stamp (Wait -> updates local_now, notifies).
        let stamp2 = (std::time::UNIX_EPOCH + Duration::from_secs(200), 2u64);
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.on_edit_polled(pe, vec![(id, epoch, Some(stamp2))], cx);
            });
        });

        // Second poll sees the same stamp2 (Read -> sets in_flight = true, must notify).
        let before = notified.get();
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.on_edit_polled(pe, vec![(id, epoch, Some(stamp2))], cx);
                assert!(v.edits.find_by_id_mut(id).unwrap().in_flight);
            });
        });
        assert!(
            notified.get() > before,
            "on_edit_polled setting in_flight must notify"
        );
        // Drain the spawned snapshot read (returns ChangedDuringRead for synthetic stamp2).
        cx.run_until_parked();

        // on_edit_read with unchanged hash (touch/undo) clears in_flight and marks uploaded.
        cx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.edits.find_by_id_mut(id).unwrap().in_flight = true;
            });
        });
        let before = notified.get();
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let snap = v.edits.next_snapshot_path(id);
                v.on_edit_read(id, epoch, stamp2, snap, Ok(hash_v1), cx);
                assert!(!v.edits.find_by_id_mut(id).unwrap().in_flight);
            });
        });
        assert!(
            notified.get() > before,
            "on_edit_read hash == local_hash must notify"
        );

        // on_edit_read with ChangedDuringRead clears in_flight and notifies.
        cx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.edits.find_by_id_mut(id).unwrap().in_flight = true;
            });
        });
        let before = notified.get();
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let snap = v.edits.next_snapshot_path(id);
                v.on_edit_read(
                    id,
                    epoch,
                    stamp2,
                    snap,
                    Err(edit::EditReadError::ChangedDuringRead),
                    cx,
                );
                assert!(!v.edits.find_by_id_mut(id).unwrap().in_flight);
            });
        });
        assert!(
            notified.get() > before,
            "on_edit_read ChangedDuringRead must notify"
        );

        // Msg::EditUploaded with NotAFile early return must notify.
        let stamp3 = (std::time::UNIX_EPOCH + Duration::from_secs(300), 4u64);
        cx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.edits.find_by_id_mut(id).unwrap().in_flight = true;
            });
        });
        let before = notified.get();
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let snap = v.edits.next_snapshot_path(id);
                v.on_msg(
                    Msg::EditUploaded {
                        id,
                        epoch,
                        stamp: stamp3,
                        hash: edit::sha256_bytes(b"v2"),
                        snapshot_path: snap,
                        result: Ok(edit::EditUploadOutcome::Conflict(
                            edit::RemoteConflict::NotAFile,
                        )),
                    },
                    cx,
                );
                assert_eq!(
                    v.edits.find_by_id_mut(id).unwrap().unsent_reason,
                    Some(edit::UnsentReason::ServerChanged)
                );
            });
        });
        assert!(
            notified.get() > before,
            "Msg::EditUploaded NotAFile must notify"
        );

        // Msg::EditUploaded with Err must notify.
        let stamp4 = (std::time::UNIX_EPOCH + Duration::from_secs(400), 4u64);
        cx.update(|_, cx| {
            view.update(cx, |v, _| {
                v.edits.find_by_id_mut(id).unwrap().in_flight = true;
            });
        });
        let before = notified.get();
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let snap = v.edits.next_snapshot_path(id);
                v.on_msg(
                    Msg::EditUploaded {
                        id,
                        epoch,
                        stamp: stamp4,
                        hash: edit::sha256_bytes(b"v3"),
                        snapshot_path: snap,
                        result: Err(SftpError::SessionClosed),
                    },
                    cx,
                );
            });
        });
        assert!(notified.get() > before, "Msg::EditUploaded Err must notify");
    }

    #[gpui::test]
    fn pending_drop_uploads_block_silent_close_and_enforce_queue_cap(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_window, cx| {
            view.update(cx, |v, cx| {
                assert_eq!(v.close_decision(), CloseDecision::Close);
                // Queue up to the cap while connecting.
                for i in 0..crate::drop_escape::MAX_PENDING_DROP_UPLOADS {
                    let ok = v.queue_or_upload_paths(
                        Some(RemotePath::from("/tmp")),
                        vec![PathBuf::from(format!("/local/f{i}.txt"))],
                        StripRoute::FilesPane,
                        cx,
                    );
                    assert!(ok, "batch {i} should queue");
                }
                // One more exceeds the cap and is refused.
                assert!(!v.queue_or_upload_paths(
                    Some(RemotePath::from("/tmp")),
                    vec![PathBuf::from("/local/overflow.txt")],
                    StripRoute::FilesPane,
                    cx,
                ));
                assert_eq!(
                    v.close_decision(),
                    CloseDecision::Ask {
                        running: 0,
                        queued: crate::drop_escape::MAX_PENDING_DROP_UPLOADS,
                        paused: 0,
                        waiting: 0,
                        failed: 0,
                        edits: 0,
                        unsent: Vec::new(),
                        places: Vec::new(),
                    }
                );
                // Disconnect clears pending uploads so close_decision returns to Close.
                v.set_link(Link::Down("lost".into()), cx);
                assert!(!v.has_pending_uploads());
                assert_eq!(v.close_decision(), CloseDecision::Close);
            });
        });
    }

    #[gpui::test]
    fn set_pin_host_key_switches_loaded_pins_and_invalidates_prior_host(cx: &mut TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        let old_key = nekoterm_store::pinned_paths::host_key_for_target("alice", "h.example", 22);
        let new_key = nekoterm_store::pinned_paths::host_key_for_bookmark("bm-1");
        store.add_pinned_path(&old_key, "/var/log", "Logs").unwrap();
        store.add_pinned_path(&new_key, "/srv/app", "App").unwrap();
        cx.update(|cx| cx.set_global(crate::app::Services::new(store)));

        let queue = TransferQueue::new(Default::default()).expect("queue");
        let k1 = old_key.clone();
        let (view, cx) = cx.add_window_view(move |_, cx| {
            FilesView::new("h.example".into(), queue, false, Some(k1), cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.pinned_paths().len(), 1);
            assert_eq!(v.pinned_paths()[0].path, "/var/log");
        });

        let k2 = new_key.clone();
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.set_pin_host_key(Some(k2), cx);
                assert!(v.pinned_paths().is_empty());
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.pinned_paths().len(), 1);
            assert_eq!(v.pinned_paths()[0].path, "/srv/app");
        });
    }

    /// The window's strips hear when a finished row is taken off the board (a dismiss, Clear
    /// finished), not only when the number of unfinished ones changes: a failed row cleared here
    /// must leave the strip too (its Retry would act on nothing).
    #[gpui::test]
    fn removing_a_finished_row_tells_the_window(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let heard = Rc::new(std::cell::Cell::new(0usize));
        let h = heard.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if matches!(ev, FilesEvent::TransfersChanged) {
                    h.set(h.get() + 1);
                }
            })
            .detach();
        });
        let finished = |id: u64, state: RowState| {
            let mut r = Row::new(TransferId(id), 1, format!("f{id}"), Direction::Upload);
            r.state = state;
            // Its partial files are known to be gone: nothing to sweep first.
            r.leftover = Some(String::new());
            r
        };
        view.update(cx, |v, cx| {
            v.board.add(finished(1, RowState::Failed));
            v.board.add(finished(2, RowState::Completed));
            v.board.add(finished(3, RowState::Cancelled));
            v.sync_transfers_event(cx);
        });
        let base = heard.get();
        view.update(cx, |v, cx| v.dismiss(TransferId(1), cx));
        assert_eq!(v_rows(&view, cx), 2);
        assert_eq!(heard.get(), base + 1, "a dismissed failure is heard");
        view.update(cx, |v, cx| v.clear_finished(cx));
        assert_eq!(v_rows(&view, cx), 0);
        assert_eq!(heard.get(), base + 2, "Clear finished is heard");
        // The link going down is heard too (a retrying row stops moving).
        view.update(cx, |v, cx| v.set_link(Link::Up, cx));
        assert_eq!(heard.get(), base + 3);
    }

    #[gpui::test]
    fn home_error_with_non_empty_cwd_notifies_view(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, vcx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let notified = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let n2 = notified.clone();
        let _sub = vcx.update(|_, cx| cx.observe(&view, move |_, _| n2.set(n2.get() + 1)));

        let epoch = view.update(vcx, |v, _| {
            v.cwd = RemotePath::from("/srv/app");
            v.attach_epoch
        });
        notified.set(0);
        view.update(vcx, |v, cx| {
            v.on_msg(
                Msg::Home(
                    epoch,
                    Err(nekoterm_core::ssh::sftp::SftpError::Protocol(
                        "home failed".into(),
                    )),
                ),
                cx,
            );
            assert!(v.status.as_ref().is_some_and(|(_, is_err)| *is_err));
        });
        assert!(
            notified.get() > 0,
            "Msg::Home(Err) with non-empty cwd must call cx.notify()"
        );
    }

    fn v_rows(view: &Entity<FilesView>, cx: &mut VisualTestContext) -> usize {
        view.read_with(cx, |v, _| v.board.rows.len())
    }

    /// A docked browser leaves its transfer list as the user set it when a transfer fails (the
    /// strip under the list shows it); a Files pane opens its list as before.
    #[gpui::test]
    fn a_docked_browser_does_not_open_its_list_by_itself(cx: &mut TestAppContext) {
        for docked in [true, false] {
            let queue = TransferQueue::new(Default::default()).expect("queue");
            let (view, vcx) =
                cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
            view.update(vcx, |v, cx| {
                if docked {
                    v.set_docked(Some("srv".into()), None);
                }
                v.board.add(
                    Row::new(TransferId(1), 1, "a".into(), Direction::Upload)
                        .with_route(StripRoute::Server(None)),
                );
                v.on_queue_event(
                    QueueEvent::State {
                        id: TransferId(1),
                        state: TransferState::Running,
                        attempt: 1,
                    },
                    cx,
                );
                assert!(!v.panel_open, "a start does not open it");
                v.on_queue_event(
                    QueueEvent::State {
                        id: TransferId(1),
                        state: TransferState::Failed {
                            error: SftpError::Protocol("refused".into()),
                        },
                        attempt: 1,
                    },
                    cx,
                );
                assert_eq!(
                    v.board.row(TransferId(1)).map(|r| r.state.clone()),
                    Some(RowState::Failed)
                );
                assert_eq!(v.panel_open, !docked, "docked: {docked}");
            });
        }
    }

    /// A drop records the list it was dropped for on the row (the strip reads it from there).
    #[gpui::test]
    fn a_dropped_upload_carries_its_route_to_the_row(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let term = crate::ui::panes::PaneId::alloc();
        view.update(cx, |v, cx| {
            v.link = Link::Up;
            v.upload_paths(
                RemotePath::from("/srv"),
                vec![PathBuf::from("/local/report.pdf")],
                StripRoute::Server(Some(term)),
                cx,
            );
            assert_eq!(v.board.rows.len(), 1);
            assert_eq!(v.board.rows[0].route, StripRoute::Server(Some(term)));
            assert_eq!(
                v.live_transfer_snapshots()[0].route,
                StripRoute::Server(Some(term))
            );
        });
    }

    #[gpui::test]
    fn batch_answer_survives_first_file_completing_and_applies_to_siblings(
        cx: &mut TestAppContext,
    ) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let mut r1 = Row::new(TransferId(1), 7, "f1".into(), Direction::Download);
                r1.batch = 7;
                let mut r2 = Row::new(TransferId(2), 7, "f2".into(), Direction::Download);
                r2.batch = 7;
                v.board.add(r1);
                v.board.add(r2);
                v.batch_of.insert(TransferId(1), 7);
                v.batch_of.insert(TransferId(2), 7);
                v.answers.remember(
                    7,
                    1,
                    nekoterm_core::ssh::sftp::ConflictDecision {
                        action: nekoterm_core::ssh::sftp::ConflictAction::Overwrite,
                        apply_to_all: true,
                    },
                );
                v.on_queue_event(
                    QueueEvent::State {
                        id: TransferId(1),
                        state: TransferState::Completed,
                        attempt: 1,
                    },
                    cx,
                );
                assert_eq!(
                    v.answers.get(7, 1).map(|d| d.action),
                    Some(nekoterm_core::ssh::sftp::ConflictAction::Overwrite),
                    "file 1 completing must NOT erase the batch answer while file 2 is still live"
                );
                v.on_queue_event(
                    QueueEvent::State {
                        id: TransferId(2),
                        state: TransferState::Completed,
                        attempt: 1,
                    },
                    cx,
                );
                assert!(
                    v.answers.get(7, 1).is_none(),
                    "batch answer clears once the last file in the batch finishes"
                );
            });
        });
    }

    #[gpui::test]
    fn initial_unbuffered_listing_sets_cwd_on_first_batch_and_clears_on_failure(
        cx: &mut TestAppContext,
    ) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                // Case 1: unbuffered initial listing enters pending_cwd on first Msg::Batch.
                let gn = v.listing.begin(false);
                assert!(!v.listing.is_buffered());
                v.pending_cwd = Some(RemotePath::from("/home/user"));
                v.on_msg(
                    Msg::Batch(
                        gn,
                        vec![FileEntry::new(
                            b"a.txt".to_vec(),
                            FileType::File,
                            Some(1),
                            None,
                            None,
                        )],
                    ),
                    cx,
                );
                assert_eq!(v.cwd, RemotePath::from("/home/user"));
                assert_eq!(v.listing.len(), 1);
            });

            // Case 2: if initial listing fails while cwd is empty, phantom rows are cleared.
            view.update(cx, |v, cx| {
                v.cwd = RemotePath::from("");
                let gn = v.listing.begin(false);
                v.listing.batch(
                    gn,
                    vec![FileEntry::new(
                        b"phantom.txt".to_vec(),
                        FileType::File,
                        Some(1),
                        None,
                        None,
                    )],
                );
                assert_eq!(v.listing.len(), 1);
                v.pending_cwd = Some(RemotePath::from("/broken"));
                v.on_msg(Msg::ListFailed(gn, SftpError::SessionClosed), cx);
                assert!(v.cwd.is_empty());
                assert_eq!(v.listing.len(), 0);
            });
        });
    }

    #[gpui::test]
    fn row_menu_moves_cursor_and_targets_right_clicked_entry(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let opened: Rc<RefCell<Vec<Vec<String>>>> = Rc::new(Default::default());
        let opened_sub = opened.clone();
        let menus: Rc<RefCell<Vec<menu::MenuRequest>>> = Rc::new(Default::default());
        let menus_sub = menus.clone();

        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| match ev {
                FilesEvent::Menu(req) => menus_sub.borrow_mut().push(req.clone()),
                FilesEvent::App(AppRequest::Open(DialogKind::Confirm(spec))) => {
                    opened_sub
                        .borrow_mut()
                        .push(spec.details.iter().map(|d| d.text.clone()).collect());
                }
                _ => {}
            })
            .detach();
            view.update(cx, |v, cx| {
                v.link = Link::Up;
                v.cwd = RemotePath::from("/srv");
                let gn = v.listing.begin(false);
                v.listing.batch(
                    gn,
                    vec![
                        FileEntry::new(b"alpha.txt".to_vec(), FileType::File, Some(1), None, None),
                        FileEntry::new(b"beta.txt".to_vec(), FileType::File, Some(2), None, None),
                    ],
                );
                v.listing.finish(gn, 0);
                v.sel.click(0, Mods::None, &v.listing);
                v.sel.click(1, Mods::Ctrl, &v.listing);
                assert_eq!(v.sel.cursor_name(), Some(b"beta.txt".as_slice()));

                v.row_menu(b"alpha.txt", gpui::point(px(10.0), px(10.0)), cx);
                assert_eq!(v.sel.cursor_name(), Some(b"alpha.txt".as_slice()));
            });
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let req = menus.borrow_mut().pop().expect("menu request");
            (req.choose)(menu::Choice::Properties.id(), cx);
        });
        cx.run_until_parked();
        let got = opened.borrow();
        assert_eq!(got.len(), 1);
        assert!(
            got[0].iter().any(|t| t.contains("alpha.txt")),
            "expected alpha.txt in properties: {:?}",
            got[0]
        );
    }

    #[gpui::test]
    fn edit_conflict_dialog_pauses_polling_and_rejects_stale_overwrite(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let toasts: Rc<RefCell<Vec<(ToastLevel, String)>>> = Rc::new(Default::default());
        let toasts_sub = toasts.clone();

        let edit_id = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Toast(lvl, text)) = ev {
                    toasts_sub.borrow_mut().push((*lvl, text.clone()));
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/app.conf");
                let (id, epoch, lp, _) = v.edits.begin_download(&remote, b"app.conf").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                let init_stamp = edit::stamp_of(&lp);
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote.clone(),
                    "app.conf".into(),
                    lp.clone(),
                    edit::RemoteBaseline {
                        size: Some(2),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"v1"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    init_stamp,
                    edit::sha256_bytes(b"v1"),
                ));

                // Save v2 locally and simulate a remote conflict response opening a conflict dialog.
                let stamp2 = (std::time::UNIX_EPOCH + Duration::from_secs(200), 2u64);
                let snap2 = v.edits.next_snapshot_path(id);
                edit::write_owner_only_atomic(&snap2, b"v2").unwrap();
                let hash2 = edit::sha256_bytes(b"v2");
                v.on_msg(
                    Msg::EditUploaded {
                        id,
                        epoch,
                        stamp: stamp2,
                        hash: hash2,
                        snapshot_path: snap2.clone(),
                        result: Ok(edit::EditUploadOutcome::Conflict(
                            edit::RemoteConflict::Changed {
                                size: Some(3),
                                mtime: Some(150),
                            },
                        )),
                    },
                    cx,
                );
                assert!(v.edit_conflict_dialogs.contains_key(&id));
                let cur_seq = v.edit_conflict_seq[&id];

                // While the conflict dialog is open, poll_edits & on_edit_polled must NOT start an upload.
                let pe = v.edit_poll_epoch;
                let stamp3 = (std::time::UNIX_EPOCH + Duration::from_secs(300), 3u64);
                v.on_edit_polled(pe, vec![(id, epoch, Some(stamp3))], cx);
                assert!(!v.edits.find_by_id_mut(id).unwrap().in_flight);

                // Calling force_upload_edit with a stale sequence must be rejected without starting upload.
                v.force_upload_edit(
                    id,
                    epoch,
                    cur_seq.wrapping_sub(1),
                    remote,
                    lp,
                    snap2,
                    edit::RemoteBaseline {
                        size: Some(2),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"v1"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    Some((Some(3), Some(150))),
                    stamp2,
                    hash2,
                    cx,
                );
                assert!(!v.edits.find_by_id_mut(id).unwrap().in_flight);

                // Dismissing the dialog clears s.conflict and bumps conflict_seq.
                let dialog = v.edit_conflict_dialogs[&id].0.clone();
                dialog.update(cx, |_, cx| cx.emit(edit::EditConflictChoice::Cancel));
                id
            })
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            view.update(cx, |v, _| {
                assert!(v.edits.find_by_id_mut(edit_id).unwrap().conflict.is_none());
                assert!(!v.edit_conflict_dialogs.contains_key(&edit_id));
            });
        });
    }

    #[gpui::test]
    fn conflict_question_closed_by_a_link_change_is_asked_again(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let snap_path = cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/app.conf");
                let (id, epoch, lp, _) = v.edits.begin_download(&remote, b"app.conf").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                let init_stamp = edit::stamp_of(&lp);
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "app.conf".into(),
                    lp,
                    edit::RemoteBaseline {
                        size: Some(2),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"v1"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    init_stamp,
                    edit::sha256_bytes(b"v1"),
                ));
                let stamp2 = (std::time::UNIX_EPOCH + Duration::from_secs(200), 2u64);
                let snap2 = v.edits.next_snapshot_path(id);
                edit::write_owner_only_atomic(&snap2, b"v2").unwrap();
                v.on_msg(
                    Msg::EditUploaded {
                        id,
                        epoch,
                        stamp: stamp2,
                        hash: edit::sha256_bytes(b"v2"),
                        snapshot_path: snap2.clone(),
                        result: Ok(edit::EditUploadOutcome::Conflict(
                            edit::RemoteConflict::Changed {
                                size: Some(3),
                                mtime: Some(150),
                            },
                        )),
                    },
                    cx,
                );
                assert!(v.edit_conflict_dialogs.contains_key(&id));
                assert!(v.edits.find_by_id_mut(id).unwrap().conflict.is_some());

                // The connection is lost and comes back: the question is gone, so the conflict
                // goes too, and the file is picked up again.
                v.set_link(Link::Connecting, cx);
                assert!(v.edit_conflict_dialogs.is_empty());
                let s = v.edits.find_by_id_mut(id).unwrap();
                assert!(
                    s.conflict.is_none(),
                    "nothing is left waiting for an answer"
                );
                v.set_link(Link::Up, cx);
                let s = v.edits.find_by_id_mut(id).unwrap();
                assert_eq!(s.local_handled, s.uploaded, "the poll uploads it again");
                assert_eq!(s.unsent_reason, Some(edit::UnsentReason::Saved));
                snap2
            })
        });
        assert!(!snap_path.exists(), "the conflict's snapshot is removed");
    }

    #[gpui::test]
    fn an_overwrite_answer_is_used_once(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let toasts: Rc<RefCell<Vec<(ToastLevel, String)>>> = Rc::new(Default::default());
        let toasts_sub = toasts.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Toast(lvl, text)) = ev {
                    toasts_sub.borrow_mut().push((*lvl, text.clone()));
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/app.conf");
                let (id, epoch, lp, _) = v.edits.begin_download(&remote, b"app.conf").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                let init_stamp = edit::stamp_of(&lp);
                let baseline = edit::RemoteBaseline {
                    size: Some(2),
                    mtime: Some(100),
                    mode: Some(0o644),
                    remote_hash: edit::sha256_bytes(b"v1"),
                    observed_at: std::time::SystemTime::now(),
                };
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote.clone(),
                    "app.conf".into(),
                    lp.clone(),
                    baseline,
                    init_stamp,
                    edit::sha256_bytes(b"v1"),
                ));
                let stamp2 = (std::time::UNIX_EPOCH + Duration::from_secs(200), 2u64);
                let snap2 = v.edits.next_snapshot_path(id);
                edit::write_owner_only_atomic(&snap2, b"v2").unwrap();
                v.on_msg(
                    Msg::EditUploaded {
                        id,
                        epoch,
                        stamp: stamp2,
                        hash: edit::sha256_bytes(b"v2"),
                        snapshot_path: snap2.clone(),
                        result: Ok(edit::EditUploadOutcome::Conflict(
                            edit::RemoteConflict::Changed {
                                size: Some(3),
                                mtime: Some(150),
                            },
                        )),
                    },
                    cx,
                );
                let seq = v.edit_conflict_seq[&id];
                // The same answer twice (a double click): only the first one is used. Without a
                // connection the first says so; the second is stale and says nothing.
                for _ in 0..2 {
                    v.force_upload_edit(
                        id,
                        epoch,
                        seq,
                        remote.clone(),
                        lp.clone(),
                        snap2.clone(),
                        baseline,
                        Some((Some(3), Some(150))),
                        stamp2,
                        edit::sha256_bytes(b"v2"),
                        cx,
                    );
                }
                assert_ne!(
                    v.edit_conflict_seq[&id], seq,
                    "the answer used the sequence"
                );
            })
        });
        let n = toasts
            .borrow()
            .iter()
            .filter(|(_, m)| m == "Not connected.")
            .count();
        assert_eq!(n, 1, "the repeated answer is stale: {:?}", toasts.borrow());
    }

    #[gpui::test]
    fn a_poll_that_sees_a_newer_save_drops_the_old_failure_reason(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/app.conf");
                let (id, epoch, lp, _) = v.edits.begin_download(&remote, b"app.conf").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                let init_stamp = edit::stamp_of(&lp);
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "app.conf".into(),
                    lp,
                    edit::RemoteBaseline {
                        size: Some(2),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"v1"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    init_stamp,
                    edit::sha256_bytes(b"v1"),
                ));
                let stamp2 = (std::time::UNIX_EPOCH + Duration::from_secs(200), 2u64);
                let stamp3 = (std::time::UNIX_EPOCH + Duration::from_secs(300), 3u64);
                {
                    let s = v.edits.find_by_id_mut(id).unwrap();
                    s.local_handled = Some(stamp2);
                    s.local_now = Some(stamp2);
                    s.unsent_reason = Some(edit::UnsentReason::Failed);
                }
                let pe = v.edit_poll_epoch;
                v.on_edit_polled(pe, vec![(id, epoch, Some(stamp2))], cx);
                let s = v.edits.find_by_id_mut(id).unwrap();
                assert_eq!(s.unsent_reason, Some(edit::UnsentReason::Failed));
                v.on_edit_polled(pe, vec![(id, epoch, Some(stamp3))], cx);
                let s = v.edits.find_by_id_mut(id).unwrap();
                assert_eq!(s.unsent_reason, None, "the reason was for the earlier save");
            })
        });
    }

    #[gpui::test]
    fn replacing_conflict_dialog_and_disconnected_overwrite_do_not_wedge_edits(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("temp dir");
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let toasts: Rc<RefCell<Vec<(ToastLevel, String)>>> = Rc::new(Default::default());
        let toasts_sub = toasts.clone();

        let (edit_id, snap2_path, snap3_path) = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Toast(lvl, text)) = ev {
                    toasts_sub.borrow_mut().push((*lvl, text.clone()));
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.edits = edit::EditManager::new(dir.path());
                let remote = RemotePath::from("/srv/app.conf");
                let (id, epoch, lp, _) = v.edits.begin_download(&remote, b"app.conf").unwrap();
                edit::create_owner_only_dir(v.edits.edit_tmp_root()).unwrap();
                edit::create_owner_only_dir(v.edits.session_dir()).unwrap();
                edit::write_owner_only_atomic(&lp, b"v1").unwrap();
                let init_stamp = edit::stamp_of(&lp);
                assert!(v.edits.activate(
                    id,
                    epoch,
                    remote,
                    "app.conf".into(),
                    lp,
                    edit::RemoteBaseline {
                        size: Some(2),
                        mtime: Some(100),
                        mode: Some(0o644),
                        remote_hash: edit::sha256_bytes(b"v1"),
                        observed_at: std::time::SystemTime::now(),
                    },
                    init_stamp,
                    edit::sha256_bytes(b"v1"),
                ));

                // First conflict opens dialog 1.
                let stamp2 = (std::time::UNIX_EPOCH + Duration::from_secs(200), 2u64);
                let snap2 = v.edits.next_snapshot_path(id);
                edit::write_owner_only_atomic(&snap2, b"v2").unwrap();
                v.on_msg(
                    Msg::EditUploaded {
                        id,
                        epoch,
                        stamp: stamp2,
                        hash: edit::sha256_bytes(b"v2"),
                        snapshot_path: snap2.clone(),
                        result: Ok(edit::EditUploadOutcome::Conflict(
                            edit::RemoteConflict::Changed {
                                size: Some(3),
                                mtime: Some(150),
                            },
                        )),
                    },
                    cx,
                );
                assert!(v.edit_conflict_dialogs.contains_key(&id));
                let seq1 = v.edit_conflict_seq[&id];

                // Second conflict replaces dialog 1 with dialog 2; seq must match the new dialog
                // (not double-bumped).
                let stamp3 = (std::time::UNIX_EPOCH + Duration::from_secs(300), 3u64);
                let snap3 = v.edits.next_snapshot_path(id);
                edit::write_owner_only_atomic(&snap3, b"v3").unwrap();
                v.on_msg(
                    Msg::EditUploaded {
                        id,
                        epoch,
                        stamp: stamp3,
                        hash: edit::sha256_bytes(b"v3"),
                        snapshot_path: snap3.clone(),
                        result: Ok(edit::EditUploadOutcome::Conflict(
                            edit::RemoteConflict::Changed {
                                size: Some(4),
                                mtime: Some(160),
                            },
                        )),
                    },
                    cx,
                );
                assert!(
                    !snap2.exists(),
                    "replaced conflict snapshot must be removed"
                );
                let seq2 = v.edit_conflict_seq[&id];
                assert!(seq2 > seq1);

                // Click Overwrite on the replacement dialog while disconnected (slot is None).
                // Must NOT be rejected as stale, must clear s.conflict, and must remove snap3.
                let dialog2 = v.edit_conflict_dialogs[&id].0.clone();
                dialog2.update(cx, |_, cx| cx.emit(edit::EditConflictChoice::Overwrite));
                (id, snap2, snap3)
            })
        });
        cx.run_until_parked();

        assert!(!snap2_path.exists());
        assert!(
            !snap3_path.exists(),
            "stale conflict snapshot must be removed when disconnected force_upload_edit returns early"
        );
        assert!(
            toasts
                .borrow()
                .iter()
                .any(|(lvl, msg)| *lvl == ToastLevel::Warning && msg == "Not connected."),
            "replacement dialog Overwrite must reach force_upload_edit (not be dropped by double-bump seq): {:?}",
            toasts.borrow()
        );
        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                let s = v.edits.find_by_id_mut(edit_id).unwrap();
                assert!(
                    s.conflict.is_none(),
                    "s.conflict must be cleared so poll_edits is not permanently stuck"
                );
                assert!(!v.edit_conflict_dialogs.contains_key(&edit_id));
                let epoch = s.epoch;

                // Subsequent save must be observed by on_edit_polled (not skipped due to stuck
                // conflict) once the connection is back: nothing is read while it is down.
                v.link = Link::Up;
                let pe = v.edit_poll_epoch;
                let stamp4 = (std::time::UNIX_EPOCH + Duration::from_secs(400), 4u64);
                v.on_edit_polled(pe, vec![(edit_id, epoch, Some(stamp4))], cx);
                assert_eq!(
                    v.edits.find_by_id_mut(edit_id).unwrap().local_seen,
                    Some(stamp4),
                    "poll_edits/on_edit_polled must resume observing saves after conflict clears"
                );
            });
        });
    }

    /// The Transfers view offers Retry on every failed row and calls `retry_transfer`: a row whose
    /// partial files are being removed is not retried from there either. Before, the request
    /// went to the queue (here it answers with an error, shown as a toast, because the test's
    /// transfer is not one of its own; a real one was requeued over the files being removed).
    #[gpui::test]
    fn a_row_being_swept_is_not_retried(cx: &mut TestAppContext) {
        let queue = TransferQueue::new(Default::default()).expect("queue");
        let (view, cx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), queue, false, None, cx));
        let toasts: Rc<RefCell<Vec<(ToastLevel, String)>>> = Rc::new(Default::default());
        let toasts_sub = toasts.clone();
        let id = TransferId(77);
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev, _| {
                if let FilesEvent::App(AppRequest::Toast(lvl, text)) = ev {
                    toasts_sub.borrow_mut().push((*lvl, text.clone()));
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                let mut r = Row::new(id, 1, "f".into(), Direction::Download);
                r.state = RowState::Failed;
                v.board.add(r);
                v.board.sweeping(id);
                v.retry_transfer(id, cx);
            });
        });
        assert!(
            toasts.borrow().is_empty(),
            "the queue was not asked: {:?}",
            toasts.borrow()
        );
        view.read_with(cx, |v, _| {
            let r = v.board.row(id).expect("the row is still there");
            assert_eq!(r.clean_up, Some(board::CleanUp::Sweep));
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn shutdown_and_clear_finished_clean_overlapping_failed_transfers_without_conflict(
        cx: &mut TestAppContext,
    ) {
        fn list_partials(dir: &std::path::Path) -> Vec<PathBuf> {
            let mut out = Vec::new();
            let Ok(rd) = std::fs::read_dir(dir) else {
                return out;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    out.extend(list_partials(&p));
                } else if p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(".nekopart"))
                {
                    out.push(p);
                }
            }
            out
        }

        fn enqueue_failed_with_partial(
            rt: &tokio::runtime::Runtime,
            q: &TransferQueue,
            src_dir: &std::path::Path,
            dst_dir: &std::path::Path,
        ) -> TransferId {
            std::fs::create_dir_all(src_dir).unwrap();
            std::fs::create_dir_all(dst_dir).unwrap();
            std::fs::write(src_dir.join("1.bin"), vec![1u8; 5_000]).unwrap();
            std::fs::write(src_dir.join("2.bin"), vec![2u8; 5_000]).unwrap();
            let opts = TransferOptions {
                max_total_bytes: Some(7_000),
                keep_partial_on_failure: true,
                tree_concurrency: 1,
                ..Default::default()
            };
            let spec = TransferSpec {
                source: Location::Local(src_dir.to_path_buf()),
                destination: Location::Local(dst_dir.to_path_buf()),
                options: opts,
                priority: 0,
            };
            let id = q.enqueue(spec).unwrap();
            let state = rt
                .block_on(async { tokio::time::timeout(Duration::from_secs(5), q.wait(id)).await })
                .expect("timed out waiting for failed transfer")
                .expect("transfer state");
            assert!(matches!(state, TransferState::Failed { .. }), "{state:?}");
            id
        }

        let rt = runtime::runtime().expect("tokio runtime");

        // Part 1: FilesView::shutdown with two overlapping failed transfers AND an active paused
        // transfer on the same destination directory must cancel/clean the active transfer first
        // and then clean both failed transfers sequentially without Conflict leaks.
        {
            let tmp = tempfile::tempdir().unwrap();
            let dst_dir = tmp.path().join("dst");
            let q = TransferQueue::new(Default::default()).unwrap();
            let f1 = enqueue_failed_with_partial(rt, &q, &tmp.path().join("src1"), &dst_dir);
            let f2 = enqueue_failed_with_partial(rt, &q, &tmp.path().join("src2"), &dst_dir);
            assert!(
                list_partials(&dst_dir).len() >= 2,
                "expected partial files from both failed transfers: {:?}",
                list_partials(&dst_dir)
            );

            // Start an overlapping paused transfer inside dst_dir so any clean_failed before
            // q.shutdown() hits SftpError::Conflict.
            let active_src = tmp.path().join("active.bin");
            std::fs::write(&active_src, vec![3u8; 2_000_000]).unwrap();
            let active_opts = TransferOptions {
                rate_limit: Some(500_000),
                ..Default::default()
            };
            let ev = q.events();
            let active_id = q
                .enqueue(TransferSpec {
                    source: Location::Local(active_src),
                    destination: Location::Local(dst_dir.join("active.bin")),
                    options: active_opts,
                    priority: 0,
                })
                .unwrap();
            rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let QueueEvent::Progress { id, progress, .. } = ev.recv().await
                            && id == active_id
                            && progress.bytes_done > 0
                        {
                            break;
                        }
                    }
                })
                .await
            })
            .expect("timed out waiting for active transfer progress");
            assert!(q.pause(active_id));
            rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let QueueEvent::State {
                            id,
                            state: TransferState::Paused,
                            ..
                        } = ev.recv().await
                            && id == active_id
                        {
                            break;
                        }
                    }
                })
                .await
            })
            .expect("timed out waiting for active transfer pause");

            let (view, vcx) =
                cx.add_window_view(|_, cx| FilesView::new("host".into(), q, false, None, cx));
            let done_rx = view.update(vcx, |v, _| {
                for id in [f1, f2] {
                    let mut r = Row::new(id, 1, format!("f{}", id.0), Direction::Download);
                    r.state = RowState::Failed;
                    v.board.add(r);
                }
                let mut active_row = Row::new(active_id, 1, "active".into(), Direction::Download);
                active_row.state = RowState::Paused;
                v.board.add(active_row);
                v.shutdown(Duration::from_secs(5))
            });
            let ok = rt
                .block_on(async { tokio::time::timeout(Duration::from_secs(10), done_rx).await })
                .expect("shutdown timed out")
                .expect("shutdown channel dropped");
            assert!(ok, "shutdown should finish within bound");
            assert!(
                list_partials(&dst_dir).is_empty(),
                "shutdown leaked .nekopart partials: {:?}",
                list_partials(&dst_dir)
            );
        }

        // Part 2: FilesView::clear_finished with two overlapping failed transfers must serialize
        // clean_failed + wait_cleaned before find_leftovers so both clean without Conflict.
        {
            let tmp = tempfile::tempdir().unwrap();
            let dst_dir = tmp.path().join("dst");
            let q = TransferQueue::new(Default::default()).unwrap();
            let g1 = enqueue_failed_with_partial(rt, &q, &tmp.path().join("src1"), &dst_dir);
            let g2 = enqueue_failed_with_partial(rt, &q, &tmp.path().join("src2"), &dst_dir);
            assert!(
                list_partials(&dst_dir).len() >= 2,
                "expected partial files from both failed transfers: {:?}",
                list_partials(&dst_dir)
            );

            let (view, vcx) =
                cx.add_window_view(|_, cx| FilesView::new("host".into(), q, false, None, cx));
            view.update(vcx, |v, cx| {
                for id in [g1, g2] {
                    let mut r = Row::new(id, 1, format!("g{}", id.0), Direction::Download);
                    r.state = RowState::Failed;
                    v.board.add(r);
                    v.dests.insert(
                        id,
                        ops::DestInfo {
                            at: ops::Where::Local(dst_dir.clone()),
                            is_dir: true,
                        },
                    );
                }
                v.clear_finished(cx);
            });

            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(10) {
                vcx.run_until_parked();
                let still_cleaning =
                    view.read_with(vcx, |v, _| v.board.rows.iter().any(|r| r.cleaning()));
                if !still_cleaning {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }

            assert!(
                list_partials(&dst_dir).is_empty(),
                "clear_finished leaked .nekopart partials: {:?}",
                list_partials(&dst_dir)
            );
            view.read_with(vcx, |v, _| {
                assert!(
                    v.board.rows.is_empty(),
                    "both swept rows should be cleared without leftover warnings: {:?}",
                    v.board
                        .rows
                        .iter()
                        .map(|r| (r.id, &r.leftover, r.cleaning()))
                        .collect::<Vec<_>>()
                );
            });
        }
    }

    #[gpui::test]
    fn download_to_inspects_destinations_off_ui_thread_and_guards_stale_session(
        cx: &mut TestAppContext,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("downloads");
        std::fs::create_dir(&dst).expect("mkdir");
        // Existing subfolder triggers merge confirmation dialog.
        std::fs::create_dir(dst.join("existing_dir")).expect("mkdir existing_dir");
        let not_a_dir = tmp.path().join("regular.txt");
        std::fs::write(&not_a_dir, b"hi").expect("write");

        let q = TransferQueue::new(Default::default()).expect("queue");
        let (view, vcx) =
            cx.add_window_view(|_, cx| FilesView::new("host".into(), q, false, None, cx));

        let toasts = Arc::new(Mutex::new(Vec::<String>::new()));
        let confirms = Arc::new(Mutex::new(Vec::<String>::new()));
        let toasts_c = toasts.clone();
        let confirms_c = confirms.clone();
        vcx.update(|_, app| {
            app.subscribe(&view, move |_, ev: &FilesEvent, _| {
                if let FilesEvent::App(req) = ev {
                    match req {
                        AppRequest::Toast(_, text) => {
                            toasts_c.lock().unwrap().push(text.clone());
                        }
                        AppRequest::Open(DialogKind::Confirm(spec)) => {
                            confirms_c.lock().unwrap().push(spec.title.clone());
                        }
                        _ => {}
                    }
                }
            })
            .detach();
        });

        // 1. Non-directory target emits warning toast asynchronously.
        view.update(vcx, |v, cx| {
            v.download_to(
                RemotePath::new(b"/srv".to_vec()),
                vec![(b"a.txt".to_vec(), FileType::File)],
                not_a_dir.clone(),
                StripRoute::FilesPane,
                cx,
            );
        });
        vcx.run_until_parked();
        assert!(
            toasts
                .lock()
                .unwrap()
                .iter()
                .any(|t| t.contains("is not a folder")),
            "expected not-a-folder warning: {:?}",
            *toasts.lock().unwrap()
        );
        view.read_with(vcx, |v, _| assert!(v.board.rows.is_empty()));

        // 2. Valid directory enqueues fresh file and asks merge confirmation for existing folder.
        view.update(vcx, |v, cx| {
            v.download_to(
                RemotePath::new(b"/srv".to_vec()),
                vec![
                    (b"fresh.txt".to_vec(), FileType::File),
                    (b"existing_dir".to_vec(), FileType::Dir),
                ],
                dst.clone(),
                StripRoute::FilesPane,
                cx,
            );
        });
        vcx.run_until_parked();
        view.read_with(vcx, |v, _| {
            assert_eq!(v.last_dir.as_deref(), Some(dst.as_path()));
            assert_eq!(
                v.board.rows.len(),
                1,
                "only fresh.txt should be enqueued before merge confirm"
            );
            assert_eq!(v.board.rows[0].name, "fresh.txt");
        });
        assert_eq!(
            confirms.lock().unwrap().len(),
            1,
            "existing_dir should trigger merge confirmation dialog"
        );

        // 3. Stale session (link lost before background inspection completes) discards the plan.
        let before_rows = view.read_with(vcx, |v, _| v.board.rows.len());
        view.update(vcx, |v, cx| {
            v.download_to(
                RemotePath::new(b"/srv".to_vec()),
                vec![(b"stale.txt".to_vec(), FileType::File)],
                dst.clone(),
                StripRoute::FilesPane,
                cx,
            );
            v.set_link(Link::lost("disconnected".into(), false), cx);
        });
        vcx.run_until_parked();
        view.read_with(vcx, |v, _| {
            assert_eq!(
                v.board.rows.len(),
                before_rows,
                "stale download plan must not enqueue after link loss"
            );
        });
    }
}
