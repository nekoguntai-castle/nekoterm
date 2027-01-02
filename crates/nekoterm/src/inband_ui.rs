//! In-band file transfer UI (ZMODEM, XMODEM, YMODEM, trzsz).
//!
//! Pure state machine and sanitization helpers live at the top (unit tested without a window);
//! the GPUI banner, progress strip, file/folder pickers, and collision prompt sit on `TerminalView`
//! at the bottom of this file.

use crate::session::InbandMsg;
use crate::terminal::Shared;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CARD, R_CONTROL, T_BODY, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, badge, progress_bar};
use crate::view::TerminalView;
use gpui::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement, IntoElement, MouseButton,
    ParentElement, PathPromptOptions, StatefulInteractiveElement, Styled, Subscription, Window,
    div, px,
};
use nekoterm_core::inband::{
    AskAnswer, AskRequest, ControlKind, DEFAULT_ASK_TIMEOUT, DirSink, DirSource, Direction,
    FileResult, FileSink, OfferedFile, OutFile, Protocol, Role, TransferEvent, TransferId,
    XmodemKind,
};
use nekoterm_store::settings::AppSettings;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Stored under the generic `ui.*` settings keys: absent means on.
pub const SETTING_KEY: &str = "ui.inband_transfers";

/// How long a completed transfer summary stays visible before auto-dismissing.
const DONE_AUTO_DISMISS: Duration = Duration::from_secs(8);
/// Minimum interval between progress checkpoints written to `transfer_ledger`.
const LEDGER_PROGRESS_INTERVAL: Duration = Duration::from_secs(2);

pub fn ledger_protocol(p: Protocol) -> nekoterm_store::TransferProtocol {
    match p {
        Protocol::Zmodem => nekoterm_store::TransferProtocol::Zmodem,
        Protocol::Xmodem(_) => nekoterm_store::TransferProtocol::Xmodem,
        Protocol::Ymodem { .. } => nekoterm_store::TransferProtocol::Ymodem,
        Protocol::Trzsz => nekoterm_store::TransferProtocol::Trzsz,
    }
}

pub fn ledger_direction(d: Direction) -> nekoterm_store::TransferDirection {
    match d {
        Direction::Download => nekoterm_store::TransferDirection::Download,
        Direction::Upload => nekoterm_store::TransferDirection::Upload,
    }
}

/// Snapshot of a currently active in-band transfer on a `TerminalView`, for the unified Transfers view.
#[derive(Clone, Debug)]
pub struct LiveInbandSnapshot {
    pub ledger_id: String,
    pub protocol: nekoterm_store::TransferProtocol,
    pub direction: nekoterm_store::TransferDirection,
    pub host_key: String,
    pub host_label: String,
    pub name: String,
    pub local_path: String,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub rate_bps: f64,
    pub cancelling: bool,
    pub created_at: i64,
}

/// Is automatic in-band transfer detection enabled? (Absent or unreadable: on.)
pub fn enabled(s: &AppSettings) -> bool {
    s.extra
        .get(SETTING_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Enable or disable automatic in-band transfer detection (`true` removes the key).
pub fn set_enabled(s: &mut AppSettings, on: bool) {
    if on {
        s.extra.remove(SETTING_KEY);
    } else {
        s.extra.insert(SETTING_KEY.to_string(), false.into());
    }
}

/// Default destination folder for received files: the user's Downloads directory when it exists,
/// else the home directory. Returns `None` if neither exists.
pub fn default_download_dir() -> Option<PathBuf> {
    let home = nekoterm_core::platform::home_dir()?;
    let dl = home.join("Downloads");
    if dl.is_dir() {
        Some(dl)
    } else if home.is_dir() {
        Some(home)
    } else {
        None
    }
}

/// Sanitise a remote-supplied file name for display in chrome.
pub fn sanitize_filename(name: &str) -> String {
    let clean = display_text(name, 120);
    if clean.is_empty() {
        "file".to_string()
    } else {
        clean
    }
}

/// Sanitise an error or remote status string for display in chrome.
pub fn sanitize_error(err: &str) -> String {
    let clean = display_text(err, 200);
    if clean.is_empty() {
        "transfer failed".to_string()
    } else {
        clean
    }
}

/// Sanitise a local path for display on one line.
pub fn sanitize_path_display(path: &Path) -> String {
    let raw = path.display().to_string();
    let clean = display_text(&raw, 160);
    if clean.is_empty() {
        ".".to_string()
    } else {
        clean
    }
}

/// Format a byte count for humans (`"512 B"`, `"3.4 KB"`, `"12.5 MB"`, `"1.20 GB"`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let b = bytes as f64;
    if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

/// Format a transfer rate in bytes/sec (`"0 B/s"`, `"12.4 KB/s"`, `"18.5 MB/s"`).
pub fn format_rate(bps: f64) -> String {
    if !bps.is_finite() || bps <= 0.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", format_bytes(bps.round() as u64))
}

/// Format progress line and optional fraction `0.0..=1.0`.
pub fn format_progress(bytes: u64, total: Option<u64>, rate_bps: f64) -> (String, Option<f32>) {
    let rate = format_rate(rate_bps);
    match total {
        Some(0) => ("0 B / 0 B (100%)".to_string(), Some(1.0)),
        Some(t) => {
            let frac = (bytes as f64 / t as f64).clamp(0.0, 1.0);
            let pct = (frac * 100.0).round() as u32;
            let text = if rate_bps > 0.0 {
                format!(
                    "{} / {} ({pct}%) \u{00b7} {rate}",
                    format_bytes(bytes),
                    format_bytes(t)
                )
            } else {
                format!("{} / {} ({pct}%)", format_bytes(bytes), format_bytes(t))
            };
            (text, Some(frac as f32))
        }
        None => {
            let text = if rate_bps > 0.0 {
                format!("{} \u{00b7} {rate}", format_bytes(bytes))
            } else {
                format_bytes(bytes)
            };
            (text, None)
        }
    }
}

/// Headline for a detected or offered transfer.
pub fn offer_headline(direction: Direction, protocol: Protocol) -> String {
    match direction {
        Direction::Download => format!("Remote wants to send files via {protocol}"),
        Direction::Upload => format!("Remote is ready to receive files via {protocol}"),
    }
}

/// What the offer says about a line that cannot carry all 8 bits (a 5-, 6- or 7-bit serial line, a
/// telnet connection without BINARY): `None` for a clean line (audit 5 F2).
pub fn eight_bit_note(props: nekoterm_core::inband::PipeProps) -> Option<&'static str> {
    (!props.eight_bit).then_some(
        "This line is not 8-bit clean (7-bit serial line, or telnet without BINARY): ZMODEM escapes the high bit (slower); XMODEM and YMODEM cannot carry binary files over it.",
    )
}

/// Protocols offered in the manual Send picker.
pub const MANUAL_SEND_PROTOCOLS: &[Protocol] = &[
    Protocol::Xmodem(XmodemKind::Checksum),
    Protocol::Xmodem(XmodemKind::Crc),
    Protocol::Xmodem(XmodemKind::OneK),
    Protocol::Ymodem { g: false },
    Protocol::Ymodem { g: true },
    Protocol::Zmodem,
];

/// Protocols offered in the manual Receive picker.
pub const MANUAL_RECEIVE_PROTOCOLS: &[Protocol] = &[
    Protocol::Xmodem(XmodemKind::Checksum),
    Protocol::Xmodem(XmodemKind::Crc),
    Protocol::Xmodem(XmodemKind::OneK),
    Protocol::Ymodem { g: false },
    Protocol::Ymodem { g: true },
];

pub fn protocol_supports_batch(protocol: Protocol) -> bool {
    !matches!(protocol, Protocol::Xmodem(_))
}

/// Build a safe filesystem sink (`DirSink`) that never silently overwrites existing files,
/// refuses dotfiles and directories by default, and routes collisions to `shared`.
pub fn build_dir_sink(
    dir: &Path,
    shared: Option<Arc<Shared>>,
) -> Result<Box<dyn FileSink>, String> {
    if !dir.is_dir() {
        return Err(format!(
            "destination folder does not exist: {}",
            sanitize_path_display(dir)
        ));
    }
    let mut sink = DirSink::new(dir, nekoterm_core::inband::Collision::Ask);
    if let Some(shared) = shared {
        let weak = Arc::downgrade(&shared);
        sink = sink.on_ask(
            move |req| {
                if let Some(s) = weak.upgrade() {
                    s.push_inband_ask(req);
                }
            },
            DEFAULT_ASK_TIMEOUT,
        );
    }
    Ok(Box::new(sink))
}

/// Build `OutFile` sources for the user-selected paths.
pub fn build_out_files(paths: &[PathBuf], protocol: Protocol) -> Result<Vec<OutFile>, String> {
    if paths.is_empty() {
        return Err("no files selected".to_string());
    }
    if !protocol_supports_batch(protocol) && paths.len() > 1 {
        return Err(format!("{protocol} can only send one file at a time"));
    }
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let f = DirSource::file(p).map_err(|e| {
            format!(
                "cannot read {}: {}",
                sanitize_path_display(p),
                sanitize_error(&e.to_string())
            )
        })?;
        out.push(f);
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq)]
pub struct OfferState {
    pub id: TransferId,
    pub direction: Direction,
    pub protocol: Protocol,
    pub files: Vec<OfferedFile>,
    pub dest_dir: Option<PathBuf>,
    pub error: Option<String>,
    /// Unfinished download files known in `dest_dir`: ends with this offer.
    pub leftovers: Leftovers,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ManualState {
    pub direction: Direction,
    pub protocol: Protocol,
    pub dest_dir: Option<PathBuf>,
    pub error: Option<String>,
    /// Unfinished download files known in `dest_dir`: ends with this picker.
    pub leftovers: Leftovers,
}

#[derive(Clone, Debug)]
pub struct AskPrompt {
    pub name: String,
    pub dir: Vec<String>,
    pub size: Option<u64>,
    req: Option<AskRequest>,
}

impl PartialEq for AskPrompt {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.dir == other.dir && self.size == other.size
    }
}

impl AskPrompt {
    pub fn from_request(req: AskRequest) -> Self {
        let name = sanitize_filename(&req.name);
        let dir = req.dir.iter().map(|d| sanitize_filename(d)).collect();
        let size = req.size;
        AskPrompt {
            name,
            dir,
            size,
            req: Some(req),
        }
    }

    pub fn display_name(&self) -> String {
        if self.dir.is_empty() {
            self.name.clone()
        } else {
            format!("{}/{}", self.dir.join("/"), self.name)
        }
    }

    pub fn answer(&mut self, ans: AskAnswer) -> bool {
        match self.req.take() {
            Some(r) => r.answer(ans),
            None => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TransferState {
    pub id: TransferId,
    pub direction: Direction,
    pub protocol: Protocol,
    pub dest_dir: Option<PathBuf>,
    pub current_file: Option<String>,
    pub file_index: u32,
    pub file_bytes: u64,
    pub file_total: Option<u64>,
    pub rate_bps: f64,
    pub last_stored_as: Option<String>,
    pub last_file_error: Option<String>,
    pub cancelling: bool,
    pub cancelled_for_dirs: bool,
    pub ask: Option<AskPrompt>,
}

impl TransferState {
    fn new(
        id: TransferId,
        direction: Direction,
        protocol: Protocol,
        dest_dir: Option<PathBuf>,
    ) -> Self {
        TransferState {
            id,
            direction,
            protocol,
            dest_dir,
            current_file: None,
            file_index: 0,
            file_bytes: 0,
            file_total: None,
            rate_bps: 0.0,
            last_stored_as: None,
            last_file_error: None,
            cancelling: false,
            cancelled_for_dirs: false,
            ask: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoneTone {
    Success,
    Warning,
    Info,
    Error,
}

/// How a transfer ended: ONE record read by the transfer strip and written to the ledger, so the two
/// cannot disagree (audit 5 F4). `tone` only says how loudly the banner shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoneState {
    pub tone: DoneTone,
    pub message: String,
    /// What the ledger records and the strip shows.
    pub outcome: nekoterm_store::TransferStatus,
    /// The ledger's error text; empty for a completed transfer.
    pub note: String,
}

/// The text History shows next to the status: what the status does not already say. A completed
/// transfer has none, and neither has a plain cancel ("Cancelled" says it); a failure loses its
/// "Transfer failed: " lead for the same reason.
fn ledger_note(outcome: nekoterm_store::TransferStatus, message: &str) -> String {
    use nekoterm_store::TransferStatus::{Cancelled, Completed};
    if outcome == Completed {
        return String::new();
    }
    let m = message
        .strip_prefix("Transfer failed: ")
        .or_else(|| message.strip_prefix("Transfer cancelled: "))
        .unwrap_or(message);
    if outcome == Cancelled
        && matches!(
            m,
            "Transfer cancelled"
                | "Transfer cancelled by remote"
                | "Transfer offer cancelled"
                | "Transfer offer timed out"
        )
    {
        return String::new();
    }
    m.to_string()
}

impl DoneState {
    /// The outcome follows the tone (an error failed, "info" was cancelled or skipped, the rest
    /// completed); `with_outcome` overrides it where the tone is not enough.
    pub fn new(tone: DoneTone, message: String) -> DoneState {
        let outcome = match tone {
            DoneTone::Error => nekoterm_store::TransferStatus::Failed,
            DoneTone::Info => nekoterm_store::TransferStatus::Cancelled,
            DoneTone::Success | DoneTone::Warning => nekoterm_store::TransferStatus::Completed,
        };
        DoneState {
            tone,
            outcome,
            note: String::new(),
            message,
        }
        .with_outcome(outcome)
    }

    pub fn with_outcome(mut self, outcome: nekoterm_store::TransferStatus) -> DoneState {
        self.outcome = outcome;
        self.note = ledger_note(outcome, &self.message);
        self
    }

    /// Add the last file error to the note of a failure, so History keeps it (the banner's text
    /// has only the counts).
    pub fn with_file_error(mut self, err: Option<&str>) -> DoneState {
        if self.outcome == nekoterm_store::TransferStatus::Failed
            && let Some(e) = err
            && !self.note.contains(e)
        {
            self.note = format!("{}: {e}", self.note);
        }
        self
    }

    /// A failure or a warning stays until it is dismissed; success and info go away by themselves.
    pub fn stays_until_dismissed(&self) -> bool {
        matches!(self.tone, DoneTone::Error | DoneTone::Warning)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StartingState {
    pub id: TransferId,
    pub direction: Direction,
    pub protocol: Protocol,
    pub dest_dir: Option<PathBuf>,
    pub cancelling: bool,
    pub cancelled_for_dirs: bool,
    pub stashed_offer: Option<OfferState>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InbandPhase {
    Idle,
    Offered(OfferState),
    ManualPicker(ManualState),
    Starting(Box<StartingState>),
    Transferring(Box<TransferState>),
    Done(DoneState),
}

/// Side effect the pure state machine asks the caller to perform on `InbandControl`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InbandEffect {
    Cancel(TransferId),
}

/// What is known about unfinished download files (`.nekoterm-recv-*.part`, left by a transfer cut
/// off by a crash or a power cut) in the folder a download would save to. Each answer is for one
/// folder: a different folder starts again at `Unchecked`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Leftovers {
    /// Not asked for the current folder.
    #[default]
    Unchecked,
    /// The folder is being read; the answer is taken only if it is still the folder asked about.
    Probing(PathBuf),
    /// The folder holds these.
    Found { dir: PathBuf, files: Vec<PathBuf> },
    /// The folder holds none (or they were just removed).
    Clear(PathBuf),
}

impl Leftovers {
    fn dir(&self) -> Option<&Path> {
        match self {
            Leftovers::Unchecked => None,
            Leftovers::Probing(d) | Leftovers::Clear(d) => Some(d),
            Leftovers::Found { dir, .. } => Some(dir),
        }
    }
}

/// The offer line for `n` unfinished download files (None for 0).
pub fn leftovers_offer_text(n: usize) -> Option<String> {
    (n > 0).then(|| {
        format!(
            "{n} unfinished download {} from an interrupted transfer {} in this folder.",
            if n == 1 { "file" } else { "files" },
            if n == 1 { "is" } else { "are" },
        )
    })
}

/// What the notice says after Remove: how many went, and how many stayed.
pub fn leftovers_removed_text(removed: usize, gone: usize, kept: usize) -> String {
    let files = |n: usize| if n == 1 { "file" } else { "files" };
    if removed == 0 && kept == 0 && gone > 0 {
        "The unfinished download files were already gone.".to_string()
    } else if kept == 0 {
        format!("Removed {removed} unfinished download {}.", files(removed))
    } else {
        format!(
            "Removed {removed} unfinished download {}; {kept} could not be removed.",
            files(removed)
        )
    }
}

/// Pure per-pane state machine for in-band file transfers.
#[derive(Clone, Debug)]
pub struct InbandPaneState {
    pub phase: InbandPhase,
    default_dir: Option<PathBuf>,
}

impl Default for InbandPaneState {
    fn default() -> Self {
        Self::new(default_download_dir())
    }
}

impl InbandPaneState {
    pub fn new(default_dir: Option<PathBuf>) -> Self {
        InbandPaneState {
            phase: InbandPhase::Idle,
            default_dir,
        }
    }

    /// What is known about leftovers, and the folder a download offered or about to start would
    /// save to. The answer lives in the offer or the picker itself, so it ends with it: the next
    /// offer or picker starts at `Unchecked` and reads the folder again.
    fn download_leftovers(&self) -> Option<(&Leftovers, &Path)> {
        match &self.phase {
            InbandPhase::Offered(o) if o.direction == Direction::Download => {
                o.dest_dir.as_deref().map(|d| (&o.leftovers, d))
            }
            InbandPhase::ManualPicker(m) if m.direction == Direction::Download => {
                m.dest_dir.as_deref().map(|d| (&m.leftovers, d))
            }
            _ => None,
        }
    }

    fn download_leftovers_mut(&mut self) -> Option<(&mut Leftovers, &Path)> {
        match &mut self.phase {
            InbandPhase::Offered(o) if o.direction == Direction::Download => {
                o.dest_dir.as_deref().map(|d| (&mut o.leftovers, d))
            }
            InbandPhase::ManualPicker(m) if m.direction == Direction::Download => {
                m.dest_dir.as_deref().map(|d| (&mut m.leftovers, d))
            }
            _ => None,
        }
    }

    /// The folder to read for leftovers now, once: marks it as being read. None when there is no
    /// download folder to ask about or it was already asked about.
    pub fn leftovers_to_probe(&mut self) -> Option<PathBuf> {
        let (slot, dest) = self.download_leftovers_mut()?;
        if slot.dir() == Some(dest) {
            return None;
        }
        let dest = dest.to_path_buf();
        *slot = Leftovers::Probing(dest.clone());
        Some(dest)
    }

    /// The answer of a read of `dir`: kept only while `dir` is the folder being asked about (a
    /// folder chosen since, or an offer that ended, leaves an old answer unused).
    pub fn leftovers_probed(&mut self, dir: &Path, files: Vec<PathBuf>) {
        let Some((slot, _)) = self.download_leftovers_mut() else {
            return;
        };
        if !matches!(slot, Leftovers::Probing(d) if d == dir) {
            return;
        }
        *slot = if files.is_empty() {
            Leftovers::Clear(dir.to_path_buf())
        } else {
            Leftovers::Found {
                dir: dir.to_path_buf(),
                files,
            }
        };
    }

    /// The line to offer cleaning with: only for the folder the download would save to now.
    pub fn leftovers_offer(&self) -> Option<String> {
        match self.download_leftovers()? {
            (Leftovers::Found { dir, files }, dest) if dir == dest => {
                leftovers_offer_text(files.len())
            }
            _ => None,
        }
    }

    /// The user pressed Remove: the folder and the files to remove, once (the offer is spent).
    pub fn take_leftovers_to_remove(&mut self) -> Option<(PathBuf, Vec<PathBuf>)> {
        let (slot, dest) = self.download_leftovers_mut()?;
        match std::mem::take(slot) {
            Leftovers::Found { dir, files } if dir == dest => {
                *slot = Leftovers::Clear(dir.clone());
                Some((dir, files))
            }
            other => {
                *slot = other;
                None
            }
        }
    }

    pub fn is_transfer_active(&self) -> bool {
        matches!(
            self.phase,
            InbandPhase::Starting(_) | InbandPhase::Transferring(_)
        )
    }

    /// True while terminal keyboard/IME/paste/mouse bytes must be gated from reaching the session.
    pub fn blocks_terminal_input(&self) -> bool {
        matches!(
            self.phase,
            InbandPhase::Starting(_) | InbandPhase::Transferring(_) | InbandPhase::ManualPicker(_)
        )
    }

    /// True while this pane must be excluded from broadcast typing and quick commands.
    pub fn blocks_batch_input(&self) -> bool {
        matches!(
            self.phase,
            InbandPhase::Starting(_)
                | InbandPhase::Transferring(_)
                | InbandPhase::ManualPicker(_)
                | InbandPhase::Offered(_)
        )
    }

    /// Close/quit confirmation note while active in-band transfers are running.
    pub fn close_warning_for_count(count: usize) -> Option<String> {
        match count {
            0 => None,
            1 => Some("An in-band file transfer is still running. Closing cancels it.".to_string()),
            n => Some(format!(
                "{n} in-band file transfers are still running. Closing cancels them."
            )),
        }
    }

    /// Close/quit confirmation note while an active transfer is running on this pane.
    #[cfg(test)]
    pub fn close_warning(&self) -> Option<&'static str> {
        self.is_transfer_active()
            .then_some("An in-band file transfer is still running. Closing cancels it.")
    }

    pub fn open_manual_picker(&mut self, direction: Direction) -> Result<(), &'static str> {
        match self.phase {
            InbandPhase::Starting(_) | InbandPhase::Transferring(_) => {
                Err("An in-band transfer is already running in this pane.")
            }
            InbandPhase::Offered(_) => Err("Answer or decline the pending transfer offer first."),
            InbandPhase::Idle | InbandPhase::ManualPicker(_) | InbandPhase::Done(_) => {
                let protocol = match direction {
                    Direction::Upload => Protocol::Ymodem { g: false },
                    Direction::Download => Protocol::Ymodem { g: false },
                };
                self.phase = InbandPhase::ManualPicker(ManualState {
                    direction,
                    protocol,
                    dest_dir: (direction == Direction::Download)
                        .then(|| self.default_dir.clone())
                        .flatten(),
                    error: None,
                    leftovers: Leftovers::Unchecked,
                });
                Ok(())
            }
        }
    }

    pub fn close_manual_picker(&mut self) {
        if matches!(self.phase, InbandPhase::ManualPicker(_)) {
            self.phase = InbandPhase::Idle;
        }
    }

    pub fn set_manual_protocol(&mut self, protocol: Protocol) {
        if let InbandPhase::ManualPicker(m) = &mut self.phase {
            m.protocol = protocol;
            m.error = None;
        }
    }

    pub fn set_dest_dir(&mut self, dir: PathBuf) {
        self.default_dir = Some(dir.clone());
        match &mut self.phase {
            InbandPhase::Offered(o) if o.direction == Direction::Download => {
                o.dest_dir = Some(dir);
                o.error = None;
                o.leftovers = Leftovers::Unchecked;
            }
            InbandPhase::ManualPicker(m) if m.direction == Direction::Download => {
                m.dest_dir = Some(dir);
                m.error = None;
                m.leftovers = Leftovers::Unchecked;
            }
            _ => {}
        }
    }

    pub fn set_offer_error(&mut self, err: String) {
        let err = sanitize_error(&err);
        match &mut self.phase {
            InbandPhase::Offered(o) => o.error = Some(err),
            InbandPhase::ManualPicker(m) => m.error = Some(err),
            _ => {}
        }
    }

    pub fn accept_receive(&mut self) -> Result<(TransferId, PathBuf), String> {
        let InbandPhase::Offered(o) = &self.phase else {
            return Err("no pending receive offer".into());
        };
        if o.direction != Direction::Download {
            return Err("offer is not a receive offer".into());
        }
        let dir = o
            .dest_dir
            .clone()
            .ok_or_else(|| "choose a destination folder first".to_string())?;
        if !dir.is_dir() {
            return Err(format!(
                "destination folder does not exist: {}",
                sanitize_path_display(&dir)
            ));
        }
        let id = o.id;
        let proto = o.protocol;
        self.phase = InbandPhase::Transferring(Box::new(TransferState::new(
            id,
            Direction::Download,
            proto,
            Some(dir.clone()),
        )));
        Ok((id, dir))
    }

    pub fn accept_send(&mut self) -> Result<(TransferId, Protocol), String> {
        let InbandPhase::Offered(o) = &self.phase else {
            return Err("no pending send offer".into());
        };
        if o.direction != Direction::Upload {
            return Err("offer is not a send offer".into());
        }
        let (id, proto) = (o.id, o.protocol);
        self.phase = InbandPhase::Transferring(Box::new(TransferState::new(
            id,
            Direction::Upload,
            proto,
            None,
        )));
        Ok((id, proto))
    }

    pub fn start_manual(
        &mut self,
        id: TransferId,
        direction: Direction,
        protocol: Protocol,
        dest_dir: Option<PathBuf>,
    ) {
        self.phase = InbandPhase::Starting(Box::new(StartingState {
            id,
            direction,
            protocol,
            dest_dir,
            cancelling: false,
            cancelled_for_dirs: false,
            stashed_offer: None,
        }));
    }

    pub fn decline_offer(&mut self) -> Option<TransferId> {
        let InbandPhase::Offered(o) = &self.phase else {
            return None;
        };
        let id = o.id;
        self.phase = InbandPhase::Idle;
        Some(id)
    }

    pub fn begin_cancel(&mut self) -> Option<TransferId> {
        match &mut self.phase {
            InbandPhase::Starting(s) => {
                s.cancelling = true;
                Some(s.id)
            }
            InbandPhase::Transferring(t) => {
                if let Some(mut ask) = t.ask.take() {
                    ask.answer(AskAnswer::Skip);
                }
                t.cancelling = true;
                Some(t.id)
            }
            _ => None,
        }
    }

    pub fn finish_cancel_if_driver_gone(&mut self) {
        if matches!(
            self.phase,
            InbandPhase::Starting(_) | InbandPhase::Transferring(_)
        ) {
            self.phase = InbandPhase::Done(DoneState::new(
                DoneTone::Info,
                "Transfer cancelled".to_string(),
            ));
        }
    }

    pub fn set_ask(&mut self, req: AskRequest) {
        if let InbandPhase::Starting(s) = &self.phase
            && s.direction == Direction::Download
            && !s.cancelling
        {
            let id = s.id;
            self.promote_starting(id);
        }
        if let InbandPhase::Transferring(t) = &mut self.phase
            && t.direction == Direction::Download
            && !t.cancelling
        {
            t.ask = Some(AskPrompt::from_request(req));
        } else {
            req.answer(AskAnswer::Skip);
        }
    }

    pub fn answer_ask(&mut self, ans: AskAnswer) {
        if let InbandPhase::Transferring(t) = &mut self.phase
            && let Some(mut ask) = t.ask.take()
        {
            ask.answer(ans);
        }
    }

    pub fn dismiss_done(&mut self) {
        if matches!(self.phase, InbandPhase::Done(_)) {
            self.phase = InbandPhase::Idle;
        }
    }

    pub fn on_session_ended(&mut self) {
        match &mut self.phase {
            InbandPhase::Idle | InbandPhase::Done(_) => {}
            InbandPhase::Offered(_) | InbandPhase::ManualPicker(_) => {
                self.phase = InbandPhase::Idle;
            }
            InbandPhase::Starting(_) => {
                self.phase = InbandPhase::Done(DoneState::new(
                    DoneTone::Error,
                    "Transfer failed: the session ended during the transfer".to_string(),
                ));
            }
            InbandPhase::Transferring(t) => {
                if let Some(mut ask) = t.ask.take() {
                    ask.answer(AskAnswer::Skip);
                }
                self.phase = InbandPhase::Done(DoneState::new(
                    DoneTone::Error,
                    "Transfer failed: the session ended during the transfer".to_string(),
                ));
            }
        }
    }

    fn promote_starting(&mut self, id: TransferId) {
        if matches!(&self.phase, InbandPhase::Starting(s) if s.id == id)
            && let InbandPhase::Starting(s) = std::mem::replace(&mut self.phase, InbandPhase::Idle)
        {
            let mut t = TransferState::new(s.id, s.direction, s.protocol, s.dest_dir);
            t.cancelling = s.cancelling;
            t.cancelled_for_dirs = s.cancelled_for_dirs;
            self.phase = InbandPhase::Transferring(Box::new(t));
        }
    }

    /// Apply one driver event. Returns an optional control effect to send back to the driver.
    pub fn apply_msg(&mut self, msg: InbandMsg) -> Option<InbandEffect> {
        match msg {
            InbandMsg::Transfer { id, event } => self.apply_transfer_event(id, event),
            InbandMsg::ControlIgnored(ignored) => {
                if let InbandPhase::Starting(s) = &self.phase
                    && ignored.id == Some(s.id)
                {
                    match ignored.control {
                        ControlKind::Start => {
                            if let InbandPhase::Starting(mut s) =
                                std::mem::replace(&mut self.phase, InbandPhase::Idle)
                            {
                                if let Some(offer) = s.stashed_offer.take() {
                                    self.phase = InbandPhase::Offered(offer);
                                } else {
                                    self.phase = InbandPhase::Done(DoneState::new(DoneTone::Warning, "Transfer could not start: another transfer or offer is active".to_string()).with_outcome(nekoterm_store::TransferStatus::Failed));
                                }
                            }
                        }
                        ControlKind::Cancel => {
                            self.phase = InbandPhase::Done(DoneState::new(
                                DoneTone::Info,
                                "Transfer cancelled".to_string(),
                            ));
                        }
                        ControlKind::Accept | ControlKind::Decline | ControlKind::Skip => {}
                    }
                    return None;
                }
                if let InbandPhase::Transferring(t) = &self.phase
                    && ignored.id == Some(t.id)
                {
                    let done = match ignored.control {
                        ControlKind::Start => Some(
                            DoneState::new(
                                DoneTone::Warning,
                                "Transfer could not start: another transfer or offer is active"
                                    .to_string(),
                            )
                            .with_outcome(nekoterm_store::TransferStatus::Failed),
                        ),
                        ControlKind::Accept => Some(
                            DoneState::new(
                                DoneTone::Warning,
                                "Transfer offer expired before it could start".to_string(),
                            )
                            .with_outcome(nekoterm_store::TransferStatus::Failed),
                        ),
                        ControlKind::Cancel => Some(DoneState::new(
                            DoneTone::Info,
                            "Transfer cancelled".to_string(),
                        )),
                        ControlKind::Decline | ControlKind::Skip => None,
                    };
                    if let Some(done) = done {
                        if let InbandPhase::Transferring(mut t) =
                            std::mem::replace(&mut self.phase, InbandPhase::Idle)
                            && let Some(mut ask) = t.ask.take()
                        {
                            ask.answer(AskAnswer::Skip);
                        }
                        self.phase = InbandPhase::Done(done);
                    }
                }
                None
            }
        }
    }

    fn apply_transfer_event(
        &mut self,
        id: TransferId,
        event: TransferEvent,
    ) -> Option<InbandEffect> {
        match event {
            TransferEvent::Offered(offer) => {
                let files = offer
                    .files
                    .into_iter()
                    .map(|mut f| {
                        f.name = sanitize_filename(&f.name);
                        f
                    })
                    .collect();
                let dest_dir = (offer.direction == Direction::Download)
                    .then(|| self.default_dir.clone())
                    .flatten();
                let offer_state = OfferState {
                    id,
                    direction: offer.direction,
                    protocol: offer.protocol,
                    files,
                    dest_dir,
                    error: None,
                    leftovers: Leftovers::Unchecked,
                };
                match &mut self.phase {
                    InbandPhase::Starting(s) => s.stashed_offer = Some(offer_state),
                    InbandPhase::Transferring(_) => {}
                    _ => self.phase = InbandPhase::Offered(offer_state),
                }
                None
            }
            TransferEvent::FileStarted {
                index,
                name,
                size,
                resumed_from,
            } => {
                self.promote_starting(id);
                if let InbandPhase::Transferring(t) = &mut self.phase
                    && t.id == id
                {
                    if let Some(mut ask) = t.ask.take() {
                        ask.answer(AskAnswer::Skip);
                    }
                    t.file_index = index;
                    t.current_file = Some(sanitize_filename(&name));
                    t.file_bytes = resumed_from;
                    t.file_total = size;
                    t.rate_bps = 0.0;
                }
                None
            }
            TransferEvent::Progress {
                index,
                bytes,
                total,
                rate_bps,
            } => {
                self.promote_starting(id);
                if let InbandPhase::Transferring(t) = &mut self.phase
                    && t.id == id
                {
                    t.file_index = index;
                    t.file_bytes = bytes;
                    t.file_total = total.or(t.file_total);
                    t.rate_bps = rate_bps;
                }
                None
            }
            TransferEvent::FileDone { name, result, .. } => {
                self.promote_starting(id);
                if let InbandPhase::Transferring(t) = &mut self.phase
                    && t.id == id
                {
                    if let Some(mut ask) = t.ask.take() {
                        ask.answer(AskAnswer::Skip);
                    }
                    match result {
                        FileResult::Done { stored_as, .. } => {
                            if let Some(s) = stored_as {
                                t.last_stored_as = Some(sanitize_filename(&s));
                            }
                        }
                        FileResult::Failed(why) => {
                            t.last_file_error = Some(format!(
                                "{}: {}",
                                sanitize_filename(&name),
                                sanitize_error(&why.to_string())
                            ));
                        }
                        FileResult::Skipped => {}
                    }
                }
                None
            }
            TransferEvent::CarriesDirectories => {
                self.promote_starting(id);
                if let InbandPhase::Transferring(t) = &mut self.phase
                    && t.id == id
                {
                    t.cancelled_for_dirs = true;
                    t.cancelling = true;
                    return Some(InbandEffect::Cancel(id));
                }
                None
            }
            TransferEvent::Finished {
                files_ok,
                files_skipped,
                files_failed,
                confirmed,
                ..
            } => {
                self.promote_starting(id);
                let InbandPhase::Transferring(mut t) =
                    std::mem::replace(&mut self.phase, InbandPhase::Idle)
                else {
                    return None;
                };
                if t.id != id {
                    self.phase = InbandPhase::Transferring(t);
                    return None;
                }
                if let Some(mut ask) = t.ask.take() {
                    ask.answer(AskAnswer::Skip);
                }
                let done = summarize_finished(
                    t.direction,
                    t.dest_dir.as_deref(),
                    t.last_file_error.as_deref(),
                    files_ok,
                    files_skipped,
                    files_failed,
                    confirmed,
                );
                self.phase = InbandPhase::Done(done);
                None
            }
            TransferEvent::Cancelled { by_user } => {
                match &mut self.phase {
                    InbandPhase::Offered(o) if o.id == id => {
                        self.phase = if by_user {
                            InbandPhase::Idle
                        } else {
                            InbandPhase::Done(DoneState::new(
                                DoneTone::Info,
                                "Transfer offer cancelled".to_string(),
                            ))
                        };
                    }
                    InbandPhase::Starting(s) if s.id == id => {
                        let tone = if s.cancelled_for_dirs {
                            DoneTone::Warning
                        } else {
                            DoneTone::Info
                        };
                        let msg = if s.cancelled_for_dirs {
                            "Transfer cancelled: remote batch contains folders (not enabled)"
                                .to_string()
                        } else if by_user {
                            "Transfer cancelled".to_string()
                        } else {
                            "Transfer cancelled by remote".to_string()
                        };
                        self.phase = InbandPhase::Done(
                            DoneState::new(tone, msg)
                                .with_outcome(nekoterm_store::TransferStatus::Cancelled),
                        );
                    }
                    InbandPhase::Starting(s)
                        if s.stashed_offer.as_ref().is_some_and(|o| o.id == id) =>
                    {
                        s.stashed_offer = None;
                    }
                    InbandPhase::Transferring(t) if t.id == id => {
                        if let Some(mut ask) = t.ask.take() {
                            ask.answer(AskAnswer::Skip);
                        }
                        let msg = if t.cancelled_for_dirs {
                            "Transfer cancelled: remote batch contains folders (not enabled)"
                                .to_string()
                        } else if by_user {
                            "Transfer cancelled".to_string()
                        } else {
                            "Transfer cancelled by remote".to_string()
                        };
                        let tone = if t.cancelled_for_dirs {
                            DoneTone::Warning
                        } else {
                            DoneTone::Info
                        };
                        self.phase = InbandPhase::Done(
                            DoneState::new(tone, msg)
                                .with_outcome(nekoterm_store::TransferStatus::Cancelled),
                        );
                    }
                    _ => {}
                }
                None
            }
            TransferEvent::Failed(reason) => {
                if let InbandPhase::Starting(s) = &mut self.phase
                    && s.stashed_offer.as_ref().is_some_and(|o| o.id == id)
                {
                    s.stashed_offer = None;
                    return None;
                }
                let matches_offered = matches!(&self.phase, InbandPhase::Offered(o) if o.id == id);
                let matches_starting =
                    matches!(&self.phase, InbandPhase::Starting(s) if s.id == id);
                let matches_transfer =
                    matches!(&self.phase, InbandPhase::Transferring(t) if t.id == id);
                if matches_offered || matches_starting || matches_transfer {
                    if let InbandPhase::Transferring(mut t) =
                        std::mem::replace(&mut self.phase, InbandPhase::Idle)
                        && let Some(mut ask) = t.ask.take()
                    {
                        ask.answer(AskAnswer::Skip);
                    }
                    self.phase = InbandPhase::Done(DoneState::new(
                        DoneTone::Error,
                        format!("Transfer failed: {}", sanitize_error(&reason.to_string())),
                    ));
                }
                None
            }
            TransferEvent::OfferExpired => {
                if let InbandPhase::Starting(s) = &mut self.phase
                    && s.stashed_offer.as_ref().is_some_and(|o| o.id == id)
                {
                    s.stashed_offer = None;
                    return None;
                }
                let matches = matches!(&self.phase, InbandPhase::Offered(o) if o.id == id)
                    || matches!(&self.phase, InbandPhase::Starting(s) if s.id == id)
                    || matches!(&self.phase, InbandPhase::Transferring(t) if t.id == id);
                if matches {
                    if let InbandPhase::Transferring(mut t) =
                        std::mem::replace(&mut self.phase, InbandPhase::Idle)
                        && let Some(mut ask) = t.ask.take()
                    {
                        ask.answer(AskAnswer::Skip);
                    }
                    self.phase = InbandPhase::Done(DoneState::new(
                        DoneTone::Info,
                        "Transfer offer timed out".to_string(),
                    ));
                }
                None
            }
            _ => None,
        }
    }
}

fn plural_files(n: u32) -> String {
    if n == 1 {
        "1 file".to_string()
    } else {
        format!("{n} files")
    }
}

fn summarize_finished(
    direction: Direction,
    dest_dir: Option<&Path>,
    last_file_error: Option<&str>,
    files_ok: u32,
    files_skipped: u32,
    files_failed: u32,
    confirmed: bool,
) -> DoneState {
    match direction {
        Direction::Download => {
            let where_to = dest_dir
                .map(sanitize_path_display)
                .unwrap_or_else(|| "destination".to_string());
            if files_ok > 0 && files_failed == 0 && files_skipped == 0 {
                DoneState::new(
                    DoneTone::Success,
                    format!("Received {} to {where_to}", plural_files(files_ok)),
                )
            } else if files_ok > 0 {
                DoneState::new(if files_failed > 0 {
                        DoneTone::Warning
                    } else {
                        DoneTone::Success
                    }, format!(
                        "Received {} to {where_to} ({files_skipped} skipped, {files_failed} failed)",
                        plural_files(files_ok)
                    ))
                    .with_outcome(if files_failed > 0 {
                        nekoterm_store::TransferStatus::Failed
                    } else {
                        nekoterm_store::TransferStatus::Completed
                    })
                    .with_file_error(last_file_error)
            } else if files_failed > 0 {
                let detail = last_file_error
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default();
                DoneState::new(
                    DoneTone::Error,
                    format!("Receive failed ({files_failed} failed){detail}"),
                )
            } else if files_skipped > 0 {
                DoneState::new(
                    DoneTone::Info,
                    format!("Skipped {}", plural_files(files_skipped)),
                )
                .with_outcome(nekoterm_store::TransferStatus::Completed)
            } else {
                DoneState::new(DoneTone::Info, "Transfer finished (0 files)".to_string())
                    .with_outcome(nekoterm_store::TransferStatus::Completed)
            }
        }
        Direction::Upload => {
            if !confirmed {
                DoneState::new(
                    DoneTone::Warning,
                    format!("Sent {}, not confirmed by remote", plural_files(files_ok)),
                )
            } else if files_ok > 0 && files_failed == 0 && files_skipped == 0 {
                DoneState::new(
                    DoneTone::Success,
                    format!("Sent {}", plural_files(files_ok)),
                )
            } else if files_ok > 0 {
                DoneState::new(
                    if files_failed > 0 {
                        DoneTone::Warning
                    } else {
                        DoneTone::Success
                    },
                    format!(
                        "Sent {} ({files_skipped} skipped, {files_failed} failed)",
                        plural_files(files_ok)
                    ),
                )
                .with_outcome(if files_failed > 0 {
                    nekoterm_store::TransferStatus::Failed
                } else {
                    nekoterm_store::TransferStatus::Completed
                })
                .with_file_error(last_file_error)
            } else if files_failed > 0 {
                let detail = last_file_error
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default();
                DoneState::new(
                    DoneTone::Error,
                    format!("Send failed ({files_failed} failed){detail}"),
                )
            } else {
                DoneState::new(DoneTone::Info, "Transfer finished (0 files)".to_string())
                    .with_outcome(nekoterm_store::TransferStatus::Completed)
            }
        }
    }
}

// ========================================================================= GPUI integration

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathEntryTarget {
    ReceiveFolder,
    SendFiles,
}

pub struct InbandPathField {
    pub target: PathEntryTarget,
    pub field: Entity<TextField>,
    _sub: Subscription,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerTarget {
    Offered(TransferId, Direction),
    Manual(Direction),
}

fn picker_target(phase: &InbandPhase) -> Option<PickerTarget> {
    match phase {
        InbandPhase::Offered(o) => Some(PickerTarget::Offered(o.id, o.direction)),
        InbandPhase::ManualPicker(m) => Some(PickerTarget::Manual(m.direction)),
        _ => None,
    }
}

fn phase_tag(phase: &InbandPhase) -> (std::mem::Discriminant<InbandPhase>, Option<TransferId>) {
    let id = match phase {
        InbandPhase::Offered(o) => Some(o.id),
        InbandPhase::Starting(s) => Some(s.id),
        InbandPhase::Transferring(t) => Some(t.id),
        _ => None,
    };
    (std::mem::discriminant(phase), id)
}

#[derive(Default)]
pub struct InbandUi {
    pub state: InbandPaneState,
    pub path_entry: Option<InbandPathField>,
    pub done_timer: Option<gpui::Task<()>>,
    pub picker_task: Option<gpui::Task<()>>,
    pub picker_gen: u64,
    pub private: bool,
    pub host_key: String,
    pub host_label: String,
    pub active_ledger_id: Option<String>,
    pub active_created_at: i64,
    pub active_write_seq: u64,
    pub active_protocol: Option<Protocol>,
    pub active_direction: Option<Direction>,
    pub active_bytes: u64,
    pub active_total: Option<u64>,
    pub ledger_store: Option<nekoterm_store::Store>,
    pub last_ledger_save: Option<std::time::Instant>,
    pub last_file_name: Option<String>,
    pub last_local_path: Option<String>,
}

impl InbandUi {
    pub(crate) fn cancel_picker(&mut self) {
        self.picker_gen = self.picker_gen.wrapping_add(1);
        self.picker_task = None;
    }

    pub(crate) fn reset_for_restart(&mut self) {
        self.path_entry = None;
        self.done_timer = None;
        self.cancel_picker();
        self.active_ledger_id = None;
        self.active_write_seq = 0;
        self.active_protocol = None;
        self.active_direction = None;
        self.active_bytes = 0;
        self.active_total = None;
        self.last_ledger_save = None;
        self.last_file_name = None;
        self.last_local_path = None;
        self.state.phase = InbandPhase::Idle;
    }

    /// Build a terminal `Cancelled` ledger entry for an in-flight in-band transfer when its
    /// terminal closes, restarts, or drops, clearing `active_ledger_id` so it is persisted once.
    pub(crate) fn take_cancelled_ledger_entry(
        &mut self,
        fallback_title: &str,
    ) -> Option<(nekoterm_store::Store, nekoterm_store::TransferLedgerEntry)> {
        let id = self.active_ledger_id.take()?;
        let store = self.ledger_store.clone()?;
        let (protocol, direction, done_bytes, total_bytes) = match &self.state.phase {
            InbandPhase::Starting(s) => (s.protocol, s.direction, 0, None),
            InbandPhase::Transferring(t) => (t.protocol, t.direction, t.file_bytes, t.file_total),
            _ => (
                self.active_protocol.unwrap_or(Protocol::Zmodem),
                self.active_direction.unwrap_or(Direction::Download),
                self.active_bytes,
                self.active_total,
            ),
        };
        self.active_write_seq = self.active_write_seq.saturating_add(1);
        let name = self
            .last_file_name
            .clone()
            .unwrap_or_else(|| format!("{protocol} transfer"));
        let local_path = self.last_local_path.clone().unwrap_or_default();
        let host_label = if self.host_label.is_empty() {
            if fallback_title.is_empty() {
                "Local".to_string()
            } else {
                fallback_title.to_string()
            }
        } else {
            self.host_label.clone()
        };
        let entry = nekoterm_store::TransferLedgerEntry {
            id,
            protocol: ledger_protocol(protocol),
            direction: ledger_direction(direction),
            host_key: self.host_key.clone(),
            host_label,
            name,
            local_path,
            remote_path: String::new(),
            total_bytes,
            done_bytes,
            checkpoint_acked: 0,
            is_dir: false,
            status: nekoterm_store::TransferStatus::Cancelled,
            error_text: String::new(),
            partial_name: String::new(),
            local_dev: None,
            local_ino: None,
            write_seq: self.active_write_seq,
            created_at: self.active_created_at,
            updated_at: nekoterm_store::util::now_ms(),
        };
        Some((store, entry))
    }
}

/// Persist a terminal `Cancelled` ledger entry for a closing/restarting terminal and return a
/// bounded oneshot receiver that resolves only after SQLite has finished the upsert.
pub(crate) fn persist_cancelled_inband_entry(
    store: nekoterm_store::Store,
    entry: nekoterm_store::TransferLedgerEntry,
) -> futures::channel::oneshot::Receiver<bool> {
    let (tx, rx) = futures::channel::oneshot::channel();
    let store_bg = store.clone();
    let entry_bg = entry.clone();
    let spawned = nekoterm_core::ssh::runtime::spawn(async move {
        let ok = tokio::task::spawn_blocking(move || {
            crate::lasting_status::ledger_write(store_bg.upsert_transfer(&entry_bg))
        })
        .await
        .unwrap_or(false);
        let _ = tx.send(ok);
    });
    if spawned.is_err() {
        let ok = crate::lasting_status::ledger_write(store.upsert_transfer(&entry));
        let (tx2, rx2) = futures::channel::oneshot::channel();
        let _ = tx2.send(ok);
        return rx2;
    }
    rx
}

impl TerminalView {
    pub fn set_inband_ledger_context(
        &mut self,
        private: bool,
        host_key: String,
        host_label: String,
    ) {
        self.inband.private = private;
        self.inband.host_key = if private { String::new() } else { host_key };
        self.inband.host_label = host_label;
    }

    /// How the last in-band transfer of this terminal ended, while its result is shown (the outcome the
    /// ledger records: the Done state's own). None while nothing has ended or the result was put away.
    pub fn inband_outcome(&self) -> Option<nekoterm_store::TransferStatus> {
        match &self.inband.state.phase {
            InbandPhase::Done(d) => Some(d.outcome),

            _ => None,
        }
    }

    /// The offer's note about a line that is not 8-bit clean, read from the live session.
    fn inband_line_note(&self) -> Option<&'static str> {
        let byte = self.terminal()?.session.byte_session()?;
        eight_bit_note(nekoterm_core::inband::PipeProps::of_session(byte.as_ref()))
    }

    /// A failed or warned transfer result waits to be dismissed: the pane's (and its tab's)
    /// "needs you" mark.
    pub fn inband_needs_you(&self) -> bool {
        matches!(&self.inband.state.phase, InbandPhase::Done(d) if d.stays_until_dismissed())
    }

    pub fn active_inband_snapshot(&self) -> Option<LiveInbandSnapshot> {
        let (
            id,
            protocol,
            direction,
            dest_dir,
            current_file,
            bytes_done,
            bytes_total,
            rate_bps,
            cancelling,
        ) = match &self.inband.state.phase {
            InbandPhase::Starting(s) => (
                s.id,
                s.protocol,
                s.direction,
                s.dest_dir.as_ref(),
                None,
                0,
                None,
                0.0,
                s.cancelling,
            ),
            InbandPhase::Transferring(t) => (
                t.id,
                t.protocol,
                t.direction,
                t.dest_dir.as_ref(),
                t.current_file.as_deref(),
                t.file_bytes,
                t.file_total,
                t.rate_bps,
                t.cancelling,
            ),
            _ => return None,
        };
        let ledger_id = self
            .inband
            .active_ledger_id
            .clone()
            .unwrap_or_else(|| format!("inband-live:{id}"));
        let name = current_file
            .map(ToString::to_string)
            .or_else(|| self.inband.last_file_name.clone())
            .unwrap_or_else(|| format!("{protocol} transfer"));
        let local_path = self
            .inband
            .last_local_path
            .clone()
            .or_else(|| dest_dir.map(|d| d.display().to_string()))
            .unwrap_or_default();
        let host_label = if self.inband.host_label.is_empty() {
            if self.title.is_empty() {
                "Local".to_string()
            } else {
                self.title.clone()
            }
        } else {
            self.inband.host_label.clone()
        };
        Some(LiveInbandSnapshot {
            ledger_id,
            protocol: ledger_protocol(protocol),
            direction: ledger_direction(direction),
            host_key: self.inband.host_key.clone(),
            host_label,
            name,
            local_path,
            bytes_done,
            bytes_total,
            rate_bps,
            cancelling,
            created_at: self.inband.active_created_at,
        })
    }

    fn begin_inband_ledger(
        &mut self,
        protocol: Protocol,
        direction: Direction,
        initial_name: Option<String>,
        local_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let now = nekoterm_store::util::now_ms();
        self.inband.active_created_at = now;
        self.inband.active_write_seq = 0;
        self.inband.active_protocol = Some(protocol);
        self.inband.active_direction = Some(direction);
        self.inband.active_bytes = 0;
        self.inband.active_total = None;
        self.inband.last_file_name = initial_name;
        self.inband.last_local_path = local_path;
        self.inband.last_ledger_save = None;
        if self.inband.private || crate::app::is_temporary(cx) {
            self.inband.active_ledger_id = None;
            self.inband.ledger_store = None;
            return;
        }
        self.inband.ledger_store = crate::app::services(cx).map(|s| s.store().clone());
        let id = format!("inband:{}", nekoterm_store::util::new_id());
        self.inband.active_ledger_id = Some(id);
        self.persist_inband_ledger(
            protocol,
            direction,
            0,
            None,
            nekoterm_store::TransferStatus::Active,
            String::new(),
            true,
            cx,
        );
    }

    /// Cancel any active in-band transfer because this terminal is closing, restarting, or
    /// reconnecting, and immediately persist `Cancelled` to `transfer_ledger` without waiting for
    /// a post-drop `TransferEvent::Cancelled`. Returns a oneshot receiver that resolves once the
    /// SQLite write completes (when a ledger row was active) so window/app shutdown can await it.
    pub fn cancel_inband_for_close(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<futures::channel::oneshot::Receiver<bool>> {
        if let Some(t) = self.terminal() {
            t.shared.skip_pending_inband_asks();
        }
        let cancelled_driver = if let Some(id) = self.inband.state.begin_cancel()
            && let Some(ctl) = self.inband_control()
        {
            ctl.cancel(id);
            true
        } else {
            false
        };
        if let Some((store, entry)) = self.inband.take_cancelled_ledger_entry(&self.title) {
            let id = entry.id.clone();
            let written = persist_cancelled_inband_entry(store, entry);
            // The answer goes to the lasting entries on the way to the caller.
            let (tx, rx) = futures::channel::oneshot::channel();
            cx.spawn(async move |this, cx| {
                let ok = written.await.unwrap_or(false);
                this.update(cx, |_, cx| {
                    crate::lasting_status::ledger_outcome(cx, &id, ok);
                })
                .ok();
                let _ = tx.send(ok);
            })
            .detach();
            cx.emit(crate::view::ViewEvent::InbandTransferChanged);
            cx.notify();
            Some(rx)
        } else {
            if cancelled_driver {
                cx.emit(crate::view::ViewEvent::InbandTransferChanged);
                cx.notify();
            }
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn persist_inband_ledger(
        &mut self,
        protocol: Protocol,
        direction: Direction,
        done_bytes: u64,
        total_bytes: Option<u64>,
        status: nekoterm_store::TransferStatus,
        error_text: String,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if self.inband.private || crate::app::is_temporary(cx) {
            return;
        }
        let Some(id) = self.inband.active_ledger_id.clone() else {
            return;
        };
        if !force
            && self
                .inband
                .last_ledger_save
                .is_some_and(|t| t.elapsed() < LEDGER_PROGRESS_INTERVAL)
        {
            return;
        }
        self.inband.last_ledger_save = Some(std::time::Instant::now());
        self.inband.active_protocol = Some(protocol);
        self.inband.active_direction = Some(direction);
        self.inband.active_bytes = done_bytes;
        self.inband.active_total = total_bytes;
        self.inband.active_write_seq = self.inband.active_write_seq.saturating_add(1);
        if self.inband.ledger_store.is_none() {
            self.inband.ledger_store = crate::app::services(cx).map(|s| s.store().clone());
        }
        let name = self
            .inband
            .last_file_name
            .clone()
            .unwrap_or_else(|| format!("{protocol} transfer"));
        let local_path = self.inband.last_local_path.clone().unwrap_or_default();
        let host_label = if self.inband.host_label.is_empty() {
            if self.title.is_empty() {
                "Local".to_string()
            } else {
                self.title.clone()
            }
        } else {
            self.inband.host_label.clone()
        };
        let now = nekoterm_store::util::now_ms();
        let entry = nekoterm_store::TransferLedgerEntry {
            id,
            protocol: ledger_protocol(protocol),
            direction: ledger_direction(direction),
            host_key: self.inband.host_key.clone(),
            host_label,
            name,
            local_path,
            remote_path: String::new(),
            total_bytes,
            done_bytes,
            checkpoint_acked: 0,
            is_dir: false,
            status,
            error_text,
            partial_name: String::new(),
            local_dev: None,
            local_ino: None,
            write_seq: self.inband.active_write_seq,
            created_at: self.inband.active_created_at,
            updated_at: now,
        };
        if status.is_terminal() {
            self.inband.active_ledger_id = None;
        }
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
    pub fn inband_handles(&self, cx: &gpui::App) -> Vec<gpui::FocusHandle> {
        let mut v = Vec::new();
        if let Some(p) = &self.inband.path_entry {
            v.push(gpui::Focusable::focus_handle(p.field.read(cx), cx));
        }
        v
    }

    pub(super) fn inband_field_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        use gpui::Focusable as _;
        self.inband
            .path_entry
            .as_ref()
            .is_some_and(|p| p.field.read(cx).focus_handle(cx).is_focused(window))
    }

    pub fn has_active_inband_transfer(&self) -> bool {
        self.inband.state.is_transfer_active()
    }

    pub(super) fn inband_blocks_input(&self) -> bool {
        self.inband.state.blocks_terminal_input()
    }

    pub(super) fn inband_blocks_batch(&self) -> bool {
        self.inband.state.blocks_batch_input()
    }

    pub fn inband_phase(&self) -> &InbandPhase {
        &self.inband.state.phase
    }

    #[cfg(all(test, not(windows)))]
    pub fn inband_banner_visible(&mut self, cx: &mut Context<Self>) -> bool {
        self.render_inband_banner(&crate::ui::palette::current(cx), cx)
            .is_some()
    }

    fn focus_terminal_pane(&self, window: &mut Window, cx: &mut Context<Self>) {
        let h = gpui::Focusable::focus_handle(self, cx);
        window.focus(&h);
    }

    pub fn inband_control(&self) -> Option<nekoterm_core::inband::InbandControl> {
        // A Mosh session shows screens only: a file protocol cannot run through it.
        self.terminal()
            .filter(|t| !t.screen_only())?
            .session
            .inband()
    }

    /// Sync the driver's automatic signature detection with `ui.inband_transfers`.
    pub(super) fn sync_inband_detection(&mut self, on: bool) {
        if let Some(tmux) = self.tmux_control() {
            tmux.set_inband_user_enabled(on);
            if tmux.is_active() {
                if let Some(ctl) = self.inband_control() {
                    ctl.pause_detection();
                }
                return;
            }
        }
        let Some(ctl) = self.inband_control() else {
            return;
        };
        if on {
            ctl.resume_detection();
        } else {
            ctl.pause_detection();
        }
    }

    pub(super) fn handle_inband_msg(&mut self, msg: InbandMsg, cx: &mut Context<Self>) {
        if let InbandMsg::Transfer {
            id,
            event: TransferEvent::Offered(_),
        } = &msg
            && !self.settings.inband_transfers
        {
            if let Some(ctl) = self.inband_control() {
                ctl.decline(*id, false);
            }
            return;
        }
        let prev_tag = phase_tag(&self.inband.state.phase);
        let was_done = matches!(self.inband.state.phase, InbandPhase::Done(_));
        let prev_transfer = match &self.inband.state.phase {
            InbandPhase::Starting(s) => Some((
                s.id,
                s.protocol,
                s.direction,
                s.dest_dir.clone(),
                0u64,
                None,
            )),
            InbandPhase::Transferring(t) => Some((
                t.id,
                t.protocol,
                t.direction,
                t.dest_dir.clone(),
                t.file_bytes,
                t.file_total,
            )),
            _ => None,
        };
        let msg_summary = match &msg {
            InbandMsg::Transfer { id, event } => Some((
                *id,
                match event {
                    TransferEvent::FileStarted { name, .. } => {
                        (1u8, Some(name.clone()), None, 0u64)
                    }
                    TransferEvent::Progress { .. } => (2, None, None, 0),
                    TransferEvent::Finished {
                        files_failed,
                        bytes,
                        ..
                    } => (
                        3,
                        None,
                        if *files_failed > 0 {
                            Some("Some files failed".to_string())
                        } else {
                            None
                        },
                        *bytes,
                    ),
                    TransferEvent::Cancelled { .. } => (4, None, None, 0),
                    TransferEvent::Failed(why) => (5, None, Some(why.to_string()), 0),
                    _ => (0, None, None, 0),
                },
            )),
            InbandMsg::ControlIgnored(ign) => ign.id.map(|id| {
                let code = match ign.control {
                    ControlKind::Cancel => 4u8,
                    ControlKind::Start | ControlKind::Accept => 5u8,
                    _ => 0u8,
                };
                (id, (code, None, None, 0))
            }),
        };
        if let Some(effect) = self.inband.state.apply_msg(msg) {
            match effect {
                InbandEffect::Cancel(id) => {
                    if let Some(ctl) = self.inband_control() {
                        ctl.cancel(id);
                    }
                }
            }
        }
        // An offer to receive names its folder: ask whether it holds unfinished files.
        self.refresh_inband_leftovers(cx);
        let mut emit_transfer_changed = false;
        if let InbandPhase::Starting(_) = &self.inband.state.phase {
            // Still waiting for the manual start to be confirmed (e.g. a raced Offer was stashed).
        } else if let InbandPhase::Transferring(t) = &self.inband.state.phase {
            if let Some(name) = &t.current_file {
                self.inband.last_file_name = Some(name.clone());
                if let Some(dir) = &t.dest_dir {
                    self.inband.last_local_path = Some(dir.join(name).display().to_string());
                }
            }
            if let Some((_, (code, _, _, _))) = &msg_summary
                && (*code == 1 || *code == 2)
            {
                let proto = t.protocol;
                let dir = t.direction;
                let bytes = t.file_bytes;
                let total = t.file_total;
                let force = *code == 1;
                self.persist_inband_ledger(
                    proto,
                    dir,
                    bytes,
                    total,
                    nekoterm_store::TransferStatus::Active,
                    String::new(),
                    force,
                    cx,
                );
                emit_transfer_changed = true;
            }
        } else if let Some((prev_id, proto, dir, _dest, prev_bytes, prev_total)) = prev_transfer {
            emit_transfer_changed = true;
            if matches!(self.inband.state.phase, InbandPhase::Offered(_)) {
                // ControlIgnored(Start) promoted a stashed offer: finalize the rejected manual
                // start and clear active_ledger_id so it never leaks onto the promoted offer.
                self.persist_inband_ledger(
                    proto,
                    dir,
                    prev_bytes,
                    prev_total,
                    nekoterm_store::TransferStatus::Cancelled,
                    String::new(),
                    true,
                    cx,
                );
                self.inband.active_ledger_id = None;
                self.inband.active_protocol = None;
                self.inband.active_direction = None;
                self.inband.active_bytes = 0;
                self.inband.active_total = None;
            } else {
                // The outcome and its note are the Done state's own (the strip reads the same ones).
                let done_bytes = match msg_summary {
                    Some((id, (3, _, _, fin_bytes))) if id == prev_id => fin_bytes.max(prev_bytes),
                    _ => prev_bytes,
                };
                let (status, err_text) = match &self.inband.state.phase {
                    InbandPhase::Done(d) => (d.outcome, d.note.clone()),
                    _ => (nekoterm_store::TransferStatus::Completed, String::new()),
                };
                let total = if status == nekoterm_store::TransferStatus::Completed {
                    prev_total.or(Some(done_bytes))
                } else {
                    prev_total
                };
                self.persist_inband_ledger(
                    proto, dir, done_bytes, total, status, err_text, true, cx,
                );
            }
        }
        if phase_tag(&self.inband.state.phase) != prev_tag {
            self.inband.path_entry = None;
            self.inband.cancel_picker();
            emit_transfer_changed = true;
        }
        if !matches!(self.inband.state.phase, InbandPhase::Done(_)) {
            self.inband.done_timer = None;
        } else if !was_done {
            self.schedule_inband_done_dismiss(cx);
        }
        if emit_transfer_changed {
            cx.emit(crate::view::ViewEvent::InbandTransferChanged);
        }
        cx.notify();
    }

    pub(super) fn on_inband_session_ended(&mut self, cx: &mut Context<Self>) {
        let was_done = matches!(self.inband.state.phase, InbandPhase::Done(_));
        let prev = match &self.inband.state.phase {
            InbandPhase::Starting(s) => Some((s.protocol, s.direction, 0, None)),
            InbandPhase::Transferring(t) => {
                Some((t.protocol, t.direction, t.file_bytes, t.file_total))
            }
            _ => None,
        };
        self.inband.state.on_session_ended();
        self.inband.path_entry = None;
        self.inband.cancel_picker();
        if let Some((proto, dir, bytes, total)) = prev {
            self.persist_inband_ledger(
                proto,
                dir,
                bytes,
                total,
                nekoterm_store::TransferStatus::Failed,
                "The session ended during the transfer".to_string(),
                true,
                cx,
            );
            cx.emit(crate::view::ViewEvent::InbandTransferChanged);
        }
        if !matches!(self.inband.state.phase, InbandPhase::Done(_)) {
            self.inband.done_timer = None;
        } else if !was_done {
            self.schedule_inband_done_dismiss(cx);
        }
    }

    pub(super) fn handle_inband_ask(&mut self, req: AskRequest, cx: &mut Context<Self>) {
        self.inband.state.set_ask(req);
        cx.notify();
    }

    /// A transfer's result goes away by itself after a while, except a failure or a warning: that
    /// stays until the user dismisses it (and marks the tab, `inband_needs_you`), so a background
    /// tab's failure is not lost and a private tab, which keeps no ledger row, still has a trace
    /// (audit 5 F5).
    fn schedule_inband_done_dismiss(&mut self, cx: &mut Context<Self>) {
        if self.inband_needs_you() {
            self.inband.done_timer = None;
            return;
        }
        self.inband.done_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DONE_AUTO_DISMISS).await;
            let _ = this.update(cx, |v, cx| {
                v.inband.done_timer = None;
                v.inband.state.dismiss_done();
                cx.notify();
            });
        }));
    }

    pub fn open_inband_picker(
        &mut self,
        direction: Direction,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        if self.is_observe() {
            return Err(crate::watch_only::TRANSFER_BLOCKED);
        }
        if self.tmux_blocks_input() {
            return Err(
                "tmux control mode is active on this gateway. Detach tmux before transferring files.",
            );
        }
        if !self.is_running() || self.inband_control().is_none() {
            return Err("There is no live terminal session in this pane.");
        }
        self.inband.state.open_manual_picker(direction)?;
        self.exit_copy_mode(false, cx);
        self.cancel_quick_select(cx);
        self.inband.done_timer = None;
        self.inband.path_entry = None;
        self.inband.cancel_picker();
        self.refresh_inband_leftovers(cx);
        cx.notify();
        Ok(())
    }

    pub fn close_inband_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.inband.path_entry = None;
        self.inband.cancel_picker();
        self.inband.state.close_manual_picker();
        let h = gpui::Focusable::focus_handle(self, cx);
        window.focus(&h);
        cx.notify();
    }

    pub fn accept_inband_receive(&mut self, cx: &mut Context<Self>) {
        if self.is_observe() {
            self.emit_observe_blocked_notice(cx);
            return;
        }
        if self.tmux_blocks_input() {
            return;
        }
        let shared = self.terminal().map(|t| t.shared.clone());
        let Some(ctl) = self.inband_control() else {
            return;
        };
        let dir = match &self.inband.state.phase {
            InbandPhase::Offered(o) if o.direction == Direction::Download => match &o.dest_dir {
                Some(d) => d.clone(),
                None => {
                    self.inband
                        .state
                        .set_offer_error("Choose a destination folder first".into());
                    cx.notify();
                    return;
                }
            },
            _ => return,
        };
        let sink = match build_dir_sink(&dir, shared) {
            Ok(s) => s,
            Err(e) => {
                self.inband.state.set_offer_error(e);
                cx.notify();
                return;
            }
        };
        let (offer_proto, initial_name) = match &self.inband.state.phase {
            InbandPhase::Offered(o) => (o.protocol, o.files.first().map(|f| f.name.clone())),
            _ => return,
        };
        let Ok((id, _)) = self.inband.state.accept_receive() else {
            return;
        };
        self.inband.path_entry = None;
        self.inband.done_timer = None;
        self.inband.cancel_picker();
        self.begin_inband_ledger(
            offer_proto,
            Direction::Download,
            initial_name,
            Some(dir.display().to_string()),
            cx,
        );
        if !ctl.accept(id, Role::Receive(sink)) {
            self.on_inband_session_ended(cx);
        } else {
            cx.emit(crate::view::ViewEvent::InbandTransferChanged);
        }
        cx.notify();
    }

    pub fn start_manual_inband_receive(&mut self, cx: &mut Context<Self>) {
        if self.is_observe() {
            self.emit_observe_blocked_notice(cx);
            return;
        }
        if self.tmux_blocks_input() {
            return;
        }
        let shared = self.terminal().map(|t| t.shared.clone());
        let Some(ctl) = self.inband_control() else {
            return;
        };
        let (protocol, dir) = match &self.inband.state.phase {
            InbandPhase::ManualPicker(m) if m.direction == Direction::Download => match &m.dest_dir
            {
                Some(d) => (m.protocol, d.clone()),
                None => {
                    self.inband
                        .state
                        .set_offer_error("Choose a destination folder first".into());
                    cx.notify();
                    return;
                }
            },
            _ => return,
        };
        let sink = match build_dir_sink(&dir, shared) {
            Ok(s) => s,
            Err(e) => {
                self.inband.state.set_offer_error(e);
                cx.notify();
                return;
            }
        };
        self.inband.path_entry = None;
        self.inband.done_timer = None;
        self.inband.cancel_picker();
        if let Some(id) = ctl.start(protocol, Role::Receive(sink)) {
            let local = dir.display().to_string();
            self.inband
                .state
                .start_manual(id, Direction::Download, protocol, Some(dir));
            self.begin_inband_ledger(protocol, Direction::Download, None, Some(local), cx);
            cx.emit(crate::view::ViewEvent::InbandTransferChanged);
        } else {
            self.on_inband_session_ended(cx);
        }
        cx.notify();
    }

    pub fn accept_inband_send_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.is_observe() {
            self.emit_observe_blocked_notice(cx);
            return;
        }
        if self.tmux_blocks_input() {
            return;
        }
        let Some(ctl) = self.inband_control() else {
            return;
        };
        let first_name = paths
            .first()
            .and_then(|p| p.file_name())
            .map(|n| sanitize_filename(&n.to_string_lossy()));
        let first_path = paths.first().map(|p| p.display().to_string());
        match &self.inband.state.phase {
            InbandPhase::Offered(o) if o.direction == Direction::Upload => {
                let proto = o.protocol;
                let files = match build_out_files(&paths, proto) {
                    Ok(f) => f,
                    Err(e) => {
                        self.inband.state.set_offer_error(e);
                        cx.notify();
                        return;
                    }
                };
                let Ok((id, _)) = self.inband.state.accept_send() else {
                    return;
                };
                self.inband.path_entry = None;
                self.inband.done_timer = None;
                self.inband.cancel_picker();
                self.begin_inband_ledger(proto, Direction::Upload, first_name, first_path, cx);
                if !ctl.accept(id, Role::Send(files)) {
                    self.on_inband_session_ended(cx);
                } else {
                    cx.emit(crate::view::ViewEvent::InbandTransferChanged);
                }
                cx.notify();
            }
            InbandPhase::ManualPicker(m) if m.direction == Direction::Upload => {
                let proto = m.protocol;
                let files = match build_out_files(&paths, proto) {
                    Ok(f) => f,
                    Err(e) => {
                        self.inband.state.set_offer_error(e);
                        cx.notify();
                        return;
                    }
                };
                self.inband.path_entry = None;
                self.inband.done_timer = None;
                self.inband.cancel_picker();
                if let Some(id) = ctl.start(proto, Role::Send(files)) {
                    self.inband
                        .state
                        .start_manual(id, Direction::Upload, proto, None);
                    self.begin_inband_ledger(proto, Direction::Upload, first_name, first_path, cx);
                    cx.emit(crate::view::ViewEvent::InbandTransferChanged);
                } else {
                    self.on_inband_session_ended(cx);
                }
                cx.notify();
            }
            _ => {}
        }
    }

    pub fn decline_inband(&mut self, cx: &mut Context<Self>) {
        self.inband.path_entry = None;
        self.inband.cancel_picker();
        if let Some(id) = self.inband.state.decline_offer()
            && let Some(ctl) = self.inband_control()
        {
            ctl.decline(id, true);
        }
        cx.notify();
    }

    pub fn cancel_inband(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = self.terminal() {
            t.shared.skip_pending_inband_asks();
        }
        let prev = match &self.inband.state.phase {
            InbandPhase::Starting(s) => Some((s.protocol, s.direction, 0, None)),
            InbandPhase::Transferring(t) => {
                Some((t.protocol, t.direction, t.file_bytes, t.file_total))
            }
            _ => None,
        };
        if let Some(id) = self.inband.state.begin_cancel() {
            let sent = self.inband_control().is_some_and(|ctl| ctl.cancel(id));
            if !sent {
                self.inband.state.finish_cancel_if_driver_gone();
                if let Some((proto, dir, bytes, total)) = prev {
                    self.persist_inband_ledger(
                        proto,
                        dir,
                        bytes,
                        total,
                        nekoterm_store::TransferStatus::Cancelled,
                        String::new(),
                        true,
                        cx,
                    );
                }
                if matches!(self.inband.state.phase, InbandPhase::Done(_)) {
                    self.schedule_inband_done_dismiss(cx);
                }
            }
            cx.emit(crate::view::ViewEvent::InbandTransferChanged);
        }
        cx.notify();
    }

    pub fn answer_inband_ask(&mut self, ans: AskAnswer, cx: &mut Context<Self>) {
        self.inband.state.answer_ask(ans);
        cx.notify();
    }

    /// Read the download folder for unfinished `.part` files, once per folder (the answer is
    /// kept only while it is still the folder asked about: `InbandPaneState::leftovers_probed`).
    fn refresh_inband_leftovers(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.inband.state.leftovers_to_probe() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let read = dir.clone();
            let files = cx
                .background_executor()
                .spawn(async move {
                    nekoterm_core::inband::list_removable_leftovers(&read).unwrap_or_default()
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                v.inband.state.leftovers_probed(&dir, files);
                cx.notify();
            });
        })
        .detach();
    }

    /// The Remove button of the leftovers line: remove the files that were listed, only ours (see
    /// `remove_leftover_temp_files`), and say how many went.
    fn remove_inband_leftovers(&mut self, cx: &mut Context<Self>) {
        let Some((dir, files)) = self.inband.state.take_leftovers_to_remove() else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_executor()
                .spawn(
                    async move { nekoterm_core::inband::remove_leftover_temp_files(&dir, &files) },
                )
                .await;
            let _ = this.update(cx, |_v, cx| {
                cx.emit(crate::view::ViewEvent::Notice(leftovers_removed_text(
                    done.removed,
                    done.gone,
                    done.kept,
                )));
            });
        })
        .detach();
    }

    pub fn dismiss_inband_done(&mut self, cx: &mut Context<Self>) {
        self.inband.done_timer = None;
        self.inband.state.dismiss_done();
        cx.emit(crate::view::ViewEvent::InbandTransferChanged);
        cx.notify();
    }

    fn open_inband_path_entry(
        &mut self,
        target: PathEntryTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let expected_dir = match target {
            PathEntryTarget::ReceiveFolder => Direction::Download,
            PathEntryTarget::SendFiles => Direction::Upload,
        };
        let phase_matches = match &self.inband.state.phase {
            InbandPhase::Offered(o) => o.direction == expected_dir,
            InbandPhase::ManualPicker(m) => m.direction == expected_dir,
            InbandPhase::Idle
            | InbandPhase::Starting(_)
            | InbandPhase::Transferring(_)
            | InbandPhase::Done(_) => false,
        };
        if !phase_matches {
            return;
        }
        let should_focus = crate::ui::focus::terminal_accepts_input(window, cx)
            && (self.focus.is_focused(window) || self.inband_field_has_focus(window, cx));
        let initial = match target {
            PathEntryTarget::ReceiveFolder => self
                .inband
                .state
                .default_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            PathEntryTarget::SendFiles => String::new(),
        };
        let placeholder = match target {
            PathEntryTarget::ReceiveFolder => "Destination folder path",
            PathEntryTarget::SendFiles => "File path to send",
        };
        let field = cx.new(|cx| {
            TextField::new("inband-path-field", cx)
                .with_text(&initial)
                .placeholder(placeholder)
        });
        if should_focus {
            field.update(cx, |f, _| f.focus(window));
        }
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Submit => this.submit_inband_path_entry(window, cx),
                FieldEvent::Cancel => {
                    this.inband.path_entry = None;
                    let h = gpui::Focusable::focus_handle(this, cx);
                    window.focus(&h);
                    cx.notify();
                }
                FieldEvent::Changed => {}
            },
        );
        self.inband.path_entry = Some(InbandPathField {
            target,
            field,
            _sub: sub,
        });
        cx.notify();
    }

    fn submit_inband_path_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.inband.path_entry.take() else {
            return;
        };
        let text = entry.field.read(cx).text().trim().to_string();
        let h = gpui::Focusable::focus_handle(self, cx);
        window.focus(&h);
        if text.is_empty() {
            cx.notify();
            return;
        }
        let path = nekoterm_core::platform::expand_tilde(&text);
        match entry.target {
            PathEntryTarget::ReceiveFolder => {
                if !path.is_dir() {
                    self.inband.state.set_offer_error(format!(
                        "folder does not exist: {}",
                        sanitize_path_display(&path)
                    ));
                } else {
                    self.inband.state.set_dest_dir(path);
                    self.refresh_inband_leftovers(cx);
                }
                cx.notify();
            }
            PathEntryTarget::SendFiles => {
                self.accept_inband_send_paths(vec![path], cx);
            }
        }
    }

    fn choose_inband_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose destination folder".into()),
        });
        self.choose_inband_folder_rx(rx, window, cx);
    }

    fn choose_inband_folder_rx(
        &mut self,
        rx: futures::channel::oneshot::Receiver<gpui::Result<Option<Vec<PathBuf>>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(expected_target) = picker_target(&self.inband.state.phase).filter(|t| {
            matches!(
                t,
                PickerTarget::Offered(_, Direction::Download)
                    | PickerTarget::Manual(Direction::Download)
            )
        }) else {
            return;
        };
        self.inband.cancel_picker();
        let picker_gen = self.inband.picker_gen;
        let session_token = self.session_token();
        self.inband.picker_task = Some(cx.spawn_in(window, async move |this, cx| {
            let answer = rx.await;
            let _ = this.update_in(cx, |v, window, cx| {
                if v.inband.picker_gen != picker_gen
                    || v.session_token() != session_token
                    || picker_target(&v.inband.state.phase) != Some(expected_target)
                {
                    return;
                }
                v.inband.picker_task = None;
                match answer {
                    Ok(Ok(Some(paths))) => {
                        if let Some(p) = paths.into_iter().next() {
                            v.inband.state.set_dest_dir(p);
                            v.refresh_inband_leftovers(cx);
                            cx.notify();
                        }
                    }
                    Ok(Ok(None)) => {}
                    _ => v.open_inband_path_entry(PathEntryTarget::ReceiveFolder, window, cx),
                }
            });
        }));
    }

    fn choose_inband_files(&mut self, multiple: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple,
            prompt: Some(if multiple {
                "Choose file(s) to send".into()
            } else {
                "Choose a file to send".into()
            }),
        });
        self.choose_inband_files_rx(rx, window, cx);
    }

    fn choose_inband_files_rx(
        &mut self,
        rx: futures::channel::oneshot::Receiver<gpui::Result<Option<Vec<PathBuf>>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(expected_target) = picker_target(&self.inband.state.phase).filter(|t| {
            matches!(
                t,
                PickerTarget::Offered(_, Direction::Upload)
                    | PickerTarget::Manual(Direction::Upload)
            )
        }) else {
            return;
        };
        self.inband.cancel_picker();
        let picker_gen = self.inband.picker_gen;
        let session_token = self.session_token();
        self.inband.picker_task = Some(cx.spawn_in(window, async move |this, cx| {
            let answer = rx.await;
            let _ = this.update_in(cx, |v, window, cx| {
                if v.inband.picker_gen != picker_gen
                    || v.session_token() != session_token
                    || picker_target(&v.inband.state.phase) != Some(expected_target)
                {
                    return;
                }
                v.inband.picker_task = None;
                match answer {
                    Ok(Ok(Some(paths))) if !paths.is_empty() => {
                        v.accept_inband_send_paths(paths, cx);
                    }
                    Ok(Ok(_)) => {}
                    _ => v.open_inband_path_entry(PathEntryTarget::SendFiles, window, cx),
                }
            });
        }));
    }

    pub(super) fn render_inband_banner(
        &mut self,
        pal: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = *pal;
        if let Some(entry) = &self.inband.path_entry {
            entry.field.update(cx, |f, _| f.set_palette(p));
        }

        let card =
            match &self.inband.state.phase {
                InbandPhase::Idle => return None,
                InbandPhase::Offered(offer) => {
                    let headline = offer_headline(offer.direction, offer.protocol);
                    let is_recv = offer.direction == Direction::Download;
                    let proto_badge = badge(offer.protocol.to_string(), p.accent, p.accent_text)
                        .flex_none()
                        .font_weight(gpui::FontWeight::SEMIBOLD);
                    let mut col = div().vbox().gap(px(6.0)).child(
                        div()
                            .hbox()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .hbox_center()
                                    .gap(px(8.0))
                                    .min_w_0()
                                    .child(proto_badge)
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(hsla(p.text))
                                            .child(headline),
                                    ),
                            )
                            .child(offer_actions_row(
                                is_recv,
                                offer.dest_dir.is_some(),
                                protocol_supports_batch(offer.protocol),
                                &p,
                                cx,
                            )),
                    );
                    if !offer.files.is_empty() {
                        let names: Vec<String> = offer
                            .files
                            .iter()
                            .take(4)
                            .map(|f| sanitize_filename(&f.name))
                            .collect();
                        let extra = offer.files.len().saturating_sub(names.len());
                        let summary = if extra > 0 {
                            format!("Files: {} (+{extra} more)", names.join(", "))
                        } else {
                            format!("Files: {}", names.join(", "))
                        };
                        col = col.child(
                            div()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.text_dim))
                                .child(summary),
                        );
                    }
                    if let Some(note) = self.inband_line_note() {
                        col = col.child(
                            div()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.warn))
                                .child(note),
                        );
                    }
                    if is_recv {
                        let folder = offer
                            .dest_dir
                            .as_deref()
                            .map(sanitize_path_display)
                            .unwrap_or_else(|| "No folder selected".to_string());
                        col = col.child(
                            div()
                                .hbox()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.text_dim))
                                .child(format!("Save to: {folder}"))
                                .child(
                                    Btn::secondary("inband-choose-folder", "Choose folder...", &p)
                                        .on(cx.listener(|this, _e, window, cx| {
                                            this.choose_inband_folder(window, cx)
                                        })),
                                ),
                        );
                    }
                    if let Some(line) = self.inband.state.leftovers_offer() {
                        col = col.child(leftovers_row(line, &p, cx));
                    }
                    if let Some(err) = &offer.error {
                        col = col.child(
                            div()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.danger))
                                .child(err.clone()),
                        );
                    }
                    if let Some(entry) = &self.inband.path_entry {
                        col = col.child(render_path_entry_row(entry, &p, cx));
                    }
                    banner_frame(p.accent, &p, col)
                }
                InbandPhase::ManualPicker(manual) => {
                    let is_recv = manual.direction == Direction::Download;
                    let title = if is_recv {
                        "Receive files (manual start)"
                    } else {
                        "Send file (manual start)"
                    };
                    let protos = if is_recv {
                        MANUAL_RECEIVE_PROTOCOLS
                    } else {
                        MANUAL_SEND_PROTOCOLS
                    };
                    let mut proto_row = div().hbox().flex_wrap().items_center().gap(px(4.0));
                    for (i, &proto) in protos.iter().enumerate() {
                        let selected = proto == manual.protocol;
                        proto_row = proto_row.child(
                            div()
                                .id(("inband-proto", i))
                                .px(px(8.0))
                                .py(px(2.0))
                                .rounded(px(R_CONTROL))
                                .border_1()
                                .border_color(hsla(if selected { p.accent } else { p.border }))
                                .bg(hsla(if selected { p.accent } else { p.input_bg }))
                                .text_color(hsla(if selected { p.accent_text } else { p.text }))
                                .text_size(px(T_SMALL))
                                .cursor_pointer()
                                .child(proto.to_string())
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _e, _w, cx| {
                                    this.inband.state.set_manual_protocol(proto);
                                    cx.notify();
                                })),
                        );
                    }
                    let mut col = div()
                        .vbox()
                        .gap(px(6.0))
                        .child(
                            div()
                                .hbox()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(hsla(p.text))
                                        .child(title),
                                )
                                .child(manual_actions_row(
                                    is_recv,
                                    manual.dest_dir.is_some(),
                                    protocol_supports_batch(manual.protocol),
                                    &p,
                                    cx,
                                )),
                        )
                        .child(proto_row);
                    if let Some(note) = self.inband_line_note() {
                        col = col.child(
                            div()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.warn))
                                .child(note),
                        );
                    }
                    if is_recv {
                        let folder = manual
                            .dest_dir
                            .as_deref()
                            .map(sanitize_path_display)
                            .unwrap_or_else(|| "No folder selected".to_string());
                        col = col.child(
                            div()
                                .hbox()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.0))
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.text_dim))
                                .child(format!("Save to: {folder}"))
                                .child(
                                    Btn::secondary("inband-choose-folder", "Choose folder...", &p)
                                        .on(cx.listener(|this, _e, window, cx| {
                                            this.choose_inband_folder(window, cx)
                                        })),
                                ),
                        );
                    }
                    if let Some(line) = self.inband.state.leftovers_offer() {
                        col = col.child(leftovers_row(line, &p, cx));
                    }
                    if let Some(err) = &manual.error {
                        col = col.child(
                            div()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.danger))
                                .child(err.clone()),
                        );
                    }
                    if let Some(entry) = &self.inband.path_entry {
                        col = col.child(render_path_entry_row(entry, &p, cx));
                    }
                    banner_frame(p.accent, &p, col)
                }
                InbandPhase::Starting(s) => {
                    let tmp = TransferState {
                        id: s.id,
                        direction: s.direction,
                        protocol: s.protocol,
                        dest_dir: s.dest_dir.clone(),
                        current_file: None,
                        file_index: 0,
                        file_bytes: 0,
                        file_total: None,
                        rate_bps: 0.0,
                        last_stored_as: None,
                        last_file_error: None,
                        cancelling: s.cancelling,
                        cancelled_for_dirs: s.cancelled_for_dirs,
                        ask: None,
                    };
                    self.render_transfer_banner(&tmp, &p, cx)
                }
                InbandPhase::Transferring(t) => self.render_transfer_banner(t, &p, cx),
                InbandPhase::Done(done) => {
                    let border = match done.tone {
                        DoneTone::Success => p.ok,
                        DoneTone::Warning => p.warn,
                        DoneTone::Info => p.border,
                        DoneTone::Error => p.danger,
                    };
                    let row = div()
                        .hbox_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.text))
                                .child(done.message.clone()),
                        )
                        .child(
                            Btn::ghost("inband-done-close", "Dismiss", &p)
                                .on(cx.listener(|this, _e, window, cx| {
                                    this.dismiss_inband_done(cx);
                                    this.focus_terminal_pane(window, cx);
                                }))
                                .debug_selector(|| "inband-done-close".to_string()),
                        );
                    banner_frame(border, &p, row)
                }
            };

        Some(
            div()
                .id("inband-banner")
                .debug_selector(|| "inband-banner".to_string())
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .p(px(6.0))
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .child(card)
                .into_any_element(),
        )
    }

    fn render_transfer_banner(
        &self,
        t: &TransferState,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let dir_label = match t.direction {
            Direction::Download => "Receiving",
            Direction::Upload => "Sending",
        };
        let name = t
            .current_file
            .as_deref()
            .unwrap_or("Waiting for remote\u{2026}");
        let (prog_text, pct) = format_progress(t.file_bytes, t.file_total, t.rate_bps);
        let fill_pct = pct.unwrap_or(0.35);
        let mut col = div()
            .vbox()
            .gap(px(6.0))
            .child(
                div()
                    .hbox()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .hbox_center()
                            .gap(px(8.0))
                            .min_w_0()
                            .child(
                                badge(t.protocol.to_string(), p.accent, p.accent_text)
                                    .flex_none()
                                    .font_weight(gpui::FontWeight::SEMIBOLD),
                            )
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(hsla(p.text))
                                    .child(format!("{dir_label}: {name}")),
                            ),
                    )
                    .child(
                        Btn::danger(
                            "inband-cancel",
                            if t.cancelling {
                                "Cancelling\u{2026}"
                            } else {
                                "Cancel"
                            },
                            p,
                        )
                        .enabled(!t.cancelling)
                        .on(cx.listener(|this, _e, window, cx| {
                            this.cancel_inband(cx);
                            this.focus_terminal_pane(window, cx);
                        }))
                        .debug_selector(|| "inband-cancel".to_string()),
                    ),
            )
            .child(
                progress_bar(fill_pct, 4.0, p.border, p.accent)
                    .debug_selector(|| "inband-progress-bar".to_string()),
            )
            .child(
                div()
                    .hbox()
                    .flex_wrap()
                    .justify_between()
                    .gap(px(8.0))
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(prog_text)
                    .child("Terminal input paused during transfer (Esc to cancel)"),
            );
        if let Some(ask) = &t.ask {
            let size_note = ask
                .size
                .map(|s| format!(" ({})", format_bytes(s)))
                .unwrap_or_default();
            col =
                col.child(
                    div()
                        .mt(px(2.0))
                        .p(px(6.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.warn))
                        .bg(hsla(p.input_bg))
                        .hbox()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(div().text_size(px(T_SMALL)).text_color(hsla(p.text)).child(
                            format!("File already exists: {}{size_note}", ask.display_name()),
                        ))
                        .child(
                            div()
                                .hbox()
                                .gap(px(6.0))
                                .child(
                                    Btn::primary("inband-ask-rename", "Keep both", p)
                                        .on(cx.listener(|this, _e, window, cx| {
                                            this.answer_inband_ask(AskAnswer::Rename, cx);
                                            this.focus_terminal_pane(window, cx);
                                        }))
                                        .debug_selector(|| "inband-ask-rename".to_string()),
                                )
                                .child(
                                    Btn::danger("inband-ask-overwrite", "Overwrite", p)
                                        .on(cx.listener(|this, _e, window, cx| {
                                            this.answer_inband_ask(AskAnswer::Overwrite, cx);
                                            this.focus_terminal_pane(window, cx);
                                        }))
                                        .debug_selector(|| "inband-ask-overwrite".to_string()),
                                )
                                .child(
                                    Btn::secondary("inband-ask-skip", "Skip", p)
                                        .on(cx.listener(|this, _e, window, cx| {
                                            this.answer_inband_ask(AskAnswer::Skip, cx);
                                            this.focus_terminal_pane(window, cx);
                                        }))
                                        .debug_selector(|| "inband-ask-skip".to_string()),
                                ),
                        ),
                );
        }
        banner_frame(p.accent, p, col)
    }
}

fn banner_frame(
    border: nekoterm_store::Color,
    pal: &Palette,
    child: impl IntoElement,
) -> gpui::Div {
    div()
        .w_full()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(R_CARD))
        .bg(hsla(pal.raised))
        .border_1()
        .border_color(hsla(border))
        .shadow_md()
        .text_size(px(T_BODY))
        .child(child)
}

/// The line that offers to remove unfinished download files, with its Remove button.
fn leftovers_row(line: String, pal: &Palette, cx: &mut Context<TerminalView>) -> gpui::Div {
    div()
        .hbox()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .text_size(px(T_SMALL))
        .text_color(hsla(pal.text_dim))
        .child(line)
        .child(
            Btn::secondary("inband-remove-leftovers", "Remove", pal)
                .on(cx.listener(|this, _e, _window, cx| this.remove_inband_leftovers(cx))),
        )
}

fn offer_actions_row(
    is_recv: bool,
    has_dir: bool,
    multiple: bool,
    pal: &Palette,
    cx: &mut Context<TerminalView>,
) -> gpui::Div {
    let mut row = div().hbox_center().gap(px(6.0));
    if is_recv {
        row = row.child(
            Btn::primary("inband-receive", "Receive", pal)
                .enabled(has_dir)
                .on(cx.listener(|this, _e, window, cx| {
                    this.accept_inband_receive(cx);
                    this.focus_terminal_pane(window, cx);
                }))
                .debug_selector(|| "inband-receive".to_string()),
        );
    } else {
        row = row.child(
            Btn::primary("inband-choose-files", "Choose files...", pal)
                .on(cx.listener(move |this, _e, window, cx| {
                    this.choose_inband_files(multiple, window, cx)
                }))
                .debug_selector(|| "inband-choose-files".to_string()),
        );
    }
    row.child(
        Btn::secondary("inband-decline", "Decline", pal)
            .on(cx.listener(|this, _e, window, cx| {
                this.decline_inband(cx);
                this.focus_terminal_pane(window, cx);
            }))
            .debug_selector(|| "inband-decline".to_string()),
    )
}

fn manual_actions_row(
    is_recv: bool,
    has_dir: bool,
    multiple: bool,
    pal: &Palette,
    cx: &mut Context<TerminalView>,
) -> gpui::Div {
    let mut row = div().hbox_center().gap(px(6.0));
    if is_recv {
        row = row.child(
            Btn::primary("inband-manual-receive", "Start receive", pal)
                .enabled(has_dir)
                .on(cx.listener(|this, _e, window, cx| {
                    this.start_manual_inband_receive(cx);
                    this.focus_terminal_pane(window, cx);
                })),
        );
    } else {
        row = row.child(
            Btn::primary("inband-choose-files", "Choose files...", pal).on(cx.listener(
                move |this, _e, window, cx| this.choose_inband_files(multiple, window, cx),
            )),
        );
    }
    row.child(
        Btn::secondary("inband-manual-cancel", "Cancel", pal)
            .on(cx.listener(|this, _e, window, cx| this.close_inband_picker(window, cx))),
    )
}

fn render_path_entry_row(
    entry: &InbandPathField,
    pal: &Palette,
    cx: &mut Context<TerminalView>,
) -> gpui::Div {
    div()
        .hbox_center()
        .gap(px(6.0))
        .capture_key_down(|ev: &gpui::KeyDownEvent, _w, cx| {
            let m = &ev.keystroke.modifiers;
            if ev.keystroke.key == "tab" && !m.control && !m.alt && !m.platform {
                cx.stop_propagation();
            }
        })
        .child(div().flex_1().min_w_0().child(entry.field.clone()))
        .child(
            Btn::primary("inband-path-ok", "OK", pal)
                .on(cx.listener(|this, _e, window, cx| this.submit_inband_path_entry(window, cx))),
        )
        .child(
            Btn::secondary("inband-path-cancel", "Cancel", pal).on(cx.listener(
                |this, _e, window, cx| {
                    this.inband.path_entry = None;
                    let h = gpui::Focusable::focus_handle(this, cx);
                    window.focus(&h);
                    cx.notify();
                },
            )),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::inband::{ControlIgnored, FailReason, IgnoreReason, Offer, OfferSource};
    use serde_json::json;

    #[test]
    fn setting_is_on_by_default_and_roundtrips() {
        let mut s = AppSettings::default();
        assert!(enabled(&s));
        set_enabled(&mut s, false);
        assert_eq!(s.extra.get(SETTING_KEY), Some(&json!(false)));
        assert!(!enabled(&s));
        set_enabled(&mut s, true);
        assert!(!s.extra.contains_key(SETTING_KEY));
        assert!(enabled(&s));
        s.extra.insert(SETTING_KEY.into(), json!("bad"));
        assert!(enabled(&s));
    }

    #[test]
    fn setting_is_registered_in_store_registry() {
        let info = nekoterm_store::settings_registry::find(SETTING_KEY)
            .expect("ui.inband_transfers registered");
        assert_eq!(
            info.page,
            Some(nekoterm_store::settings_registry::Page::Terminal)
        );
        assert!(info.check_value(&json!(true)));
        assert!(info.check_value(&json!(false)));
        assert!(!info.check_value(&json!("yes")));
    }

    #[test]
    fn filename_and_error_sanitization_strip_bidi_and_controls() {
        assert_eq!(
            sanitize_filename("evil\u{202E}gpj.exe\x1b[31m\n"),
            "evilgpj.exe[31m"
        );
        assert_eq!(sanitize_filename("\x00\x07\u{200B}"), "file");
        assert_eq!(
            sanitize_error("bad\u{202E}msg\r\nline2\x00"),
            "badmsg line2"
        );
        assert_eq!(sanitize_error("\x1b\x07"), "transfer failed");
    }

    #[test]
    fn progress_and_rate_formatting() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_rate(0.0), "0 B/s");
        assert_eq!(format_rate(f64::NAN), "0 B/s");
        assert_eq!(format_rate(2048.0), "2.0 KB/s");

        let (text, pct) = format_progress(512, Some(1024), 1024.0);
        assert_eq!(pct, Some(0.5));
        assert_eq!(text, "512 B / 1.0 KB (50%) \u{00b7} 1.0 KB/s");

        let (text_unknown, pct_unknown) = format_progress(2048, None, 0.0);
        assert_eq!(pct_unknown, None);
        assert_eq!(text_unknown, "2.0 KB");
    }

    #[test]
    fn state_machine_receive_lifecycle_and_close_guard() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = InbandPaneState::new(Some(dir.path().to_path_buf()));
        assert_eq!(st.phase, InbandPhase::Idle);
        assert!(!st.blocks_terminal_input());
        assert!(st.close_warning().is_none());

        // Offered (Receive)
        st.apply_msg(InbandMsg::Transfer {
            id: 7,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        assert!(matches!(st.phase, InbandPhase::Offered(_)));
        assert!(!st.blocks_terminal_input());

        // Accept -> Transferring
        let (id, chosen) = st.accept_receive().expect("accept");
        assert_eq!(id, 7);
        assert_eq!(chosen, dir.path());
        assert!(st.blocks_terminal_input());
        assert!(st.close_warning().is_some());

        // FileStarted + Progress + FileDone + Finished
        st.apply_msg(InbandMsg::Transfer {
            id: 7,
            event: TransferEvent::FileStarted {
                index: 0,
                name: "hello\u{202E}.txt".into(),
                size: Some(100),
                resumed_from: 0,
            },
        });
        st.apply_msg(InbandMsg::Transfer {
            id: 7,
            event: TransferEvent::Progress {
                index: 0,
                bytes: 50,
                total: Some(100),
                rate_bps: 2048.0,
            },
        });
        if let InbandPhase::Transferring(t) = &st.phase {
            assert_eq!(t.current_file.as_deref(), Some("hello.txt"));
            assert_eq!(t.file_bytes, 50);
        } else {
            panic!("expected Transferring");
        }
        st.apply_msg(InbandMsg::Transfer {
            id: 7,
            event: TransferEvent::Finished {
                files_ok: 1,
                files_skipped: 0,
                files_failed: 0,
                bytes: 100,
                confirmed: true,
            },
        });
        assert!(!st.blocks_terminal_input());
        assert!(st.close_warning().is_none());
        match &st.phase {
            InbandPhase::Done(d) => {
                assert_eq!(d.tone, DoneTone::Success);
                assert!(d.message.contains("Received 1 file to "));
            }
            other => panic!("unexpected phase: {other:?}"),
        }
    }

    #[test]
    fn decline_cancel_failure_timeout_and_disconnect_transitions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = InbandPaneState::new(Some(dir.path().to_path_buf()));

        // Decline offer -> Idle
        st.apply_msg(InbandMsg::Transfer {
            id: 1,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Upload,
                protocol: Protocol::Trzsz,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        assert_eq!(st.decline_offer(), Some(1));
        assert_eq!(st.phase, InbandPhase::Idle);

        // Offer expired -> Done(Info)
        st.apply_msg(InbandMsg::Transfer {
            id: 2,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        st.apply_msg(InbandMsg::Transfer {
            id: 2,
            event: TransferEvent::OfferExpired,
        });
        assert!(matches!(
            st.phase,
            InbandPhase::Done(DoneState {
                tone: DoneTone::Info,
                ..
            })
        ));

        // Stale offer dismissed on session end
        st.apply_msg(InbandMsg::Transfer {
            id: 3,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        st.on_session_ended();
        assert_eq!(st.phase, InbandPhase::Idle);

        // Cancel active transfer
        st.apply_msg(InbandMsg::Transfer {
            id: 4,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        st.accept_receive().expect("accept");
        assert_eq!(st.begin_cancel(), Some(4));
        st.apply_msg(InbandMsg::Transfer {
            id: 4,
            event: TransferEvent::Cancelled { by_user: true },
        });
        assert!(matches!(
            st.phase,
            InbandPhase::Done(DoneState {
                tone: DoneTone::Info,
                ..
            })
        ));

        // Failed active transfer
        st.start_manual(
            5,
            Direction::Upload,
            Protocol::Xmodem(XmodemKind::Crc),
            None,
        );
        st.apply_msg(InbandMsg::Transfer {
            id: 5,
            event: TransferEvent::Failed(FailReason::Stalled),
        });
        assert!(matches!(
            st.phase,
            InbandPhase::Done(DoneState {
                tone: DoneTone::Error,
                ..
            })
        ));

        // CarriesDirectories cancels automatically
        st.start_manual(
            6,
            Direction::Download,
            Protocol::Trzsz,
            Some(dir.path().to_path_buf()),
        );
        let eff = st.apply_msg(InbandMsg::Transfer {
            id: 6,
            event: TransferEvent::CarriesDirectories,
        });
        assert_eq!(eff, Some(InbandEffect::Cancel(6)));
        st.apply_msg(InbandMsg::Transfer {
            id: 6,
            event: TransferEvent::Cancelled { by_user: true },
        });
        assert!(matches!(
            st.phase,
            InbandPhase::Done(DoneState {
                tone: DoneTone::Warning,
                ..
            })
        ));

        // Unconfirmed XMODEM upload warns user
        st.start_manual(
            7,
            Direction::Upload,
            Protocol::Xmodem(XmodemKind::OneK),
            None,
        );
        st.apply_msg(InbandMsg::Transfer {
            id: 7,
            event: TransferEvent::Finished {
                files_ok: 1,
                files_skipped: 0,
                files_failed: 0,
                bytes: 128,
                confirmed: false,
            },
        });
        match &st.phase {
            InbandPhase::Done(d) => {
                assert_eq!(d.tone, DoneTone::Warning);
                assert!(d.message.contains("not confirmed"));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // ControlIgnored for Start resets back cleanly
        st.start_manual(8, Direction::Upload, Protocol::Ymodem { g: false }, None);
        st.apply_msg(InbandMsg::ControlIgnored(ControlIgnored {
            control: ControlKind::Start,
            id: Some(8),
            reason: IgnoreReason::Busy,
        }));
        assert!(matches!(
            st.phase,
            InbandPhase::Done(DoneState {
                tone: DoneTone::Warning,
                ..
            })
        ));
    }

    #[test]
    fn optimistic_accept_followed_by_offer_expired_or_control_ignored_transitions_to_done() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = InbandPaneState::new(Some(dir.path().to_path_buf()));

        // Offered -> optimistic accept_receive -> OfferExpired -> Done(Info) + Skip any Ask
        st.apply_msg(InbandMsg::Transfer {
            id: 10,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        st.accept_receive().expect("accept");
        assert!(st.blocks_terminal_input());
        st.apply_msg(InbandMsg::Transfer {
            id: 10,
            event: TransferEvent::OfferExpired,
        });
        match &st.phase {
            InbandPhase::Done(d) => {
                assert_eq!(d.tone, DoneTone::Info);
                assert_eq!(d.message, "Transfer offer timed out");
            }
            other => panic!("unexpected phase after OfferExpired: {other:?}"),
        }
        assert!(!st.blocks_terminal_input());

        // Offered -> optimistic accept_receive -> ControlIgnored(Accept) -> Done(Warning)
        st.apply_msg(InbandMsg::Transfer {
            id: 11,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        st.accept_receive().expect("accept");
        st.apply_msg(InbandMsg::ControlIgnored(ControlIgnored {
            control: ControlKind::Accept,
            id: Some(11),
            reason: IgnoreReason::UnknownId,
        }));
        match &st.phase {
            InbandPhase::Done(d) => {
                assert_eq!(d.tone, DoneTone::Warning);
                assert_eq!(d.message, "Transfer offer expired before it could start");
            }
            other => panic!("unexpected phase after ControlIgnored(Accept): {other:?}"),
        }

        // Transferring -> begin_cancel -> ControlIgnored(Cancel) -> Done(Info)
        st.apply_msg(InbandMsg::Transfer {
            id: 12,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        st.accept_receive().expect("accept");
        assert_eq!(st.begin_cancel(), Some(12));
        st.apply_msg(InbandMsg::ControlIgnored(ControlIgnored {
            control: ControlKind::Cancel,
            id: Some(12),
            reason: IgnoreReason::UnknownId,
        }));
        match &st.phase {
            InbandPhase::Done(d) => {
                assert_eq!(d.tone, DoneTone::Info);
                assert_eq!(d.message, "Transfer cancelled");
            }
            other => panic!("unexpected phase after ControlIgnored(Cancel): {other:?}"),
        }
    }

    #[test]
    fn blocks_terminal_and_batch_input_follow_phase() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = InbandPaneState::new(Some(dir.path().to_path_buf()));
        assert!(!st.blocks_terminal_input());
        assert!(!st.blocks_batch_input());

        st.apply_msg(InbandMsg::Transfer {
            id: 1,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        assert!(!st.blocks_terminal_input());
        assert!(st.blocks_batch_input());

        st.decline_offer();
        st.open_manual_picker(Direction::Download).expect("picker");
        assert!(st.blocks_terminal_input());
        assert!(st.blocks_batch_input());
        assert!(!st.is_transfer_active());

        st.start_manual(
            2,
            Direction::Download,
            Protocol::Ymodem { g: false },
            Some(dir.path().to_path_buf()),
        );
        assert!(st.blocks_terminal_input());
        assert!(st.blocks_batch_input());
        assert!(st.is_transfer_active());

        st.apply_msg(InbandMsg::Transfer {
            id: 2,
            event: TransferEvent::Cancelled { by_user: true },
        });
        assert!(!st.blocks_terminal_input());
        assert!(!st.blocks_batch_input());
    }

    #[test]
    fn dir_sink_refuses_hidden_and_directories_by_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut sink = build_dir_sink(dir.path(), None).expect("sink");
        let dot = nekoterm_core::inband::FileMeta::file(".bashrc", Some(5));
        assert!(sink.open(&dot).is_err());
        let mut sub = nekoterm_core::inband::FileMeta::file("x.txt", Some(5));
        sub.dir = vec!["subdir".into()];
        assert!(sink.open(&sub).is_err());
    }

    #[test]
    fn dir_sink_collision_ask_never_overwrites_silently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let existing = dir.path().join("report.txt");
        std::fs::write(&existing, b"original").expect("write");

        let (wake, _wake_rx) = futures::channel::mpsc::unbounded();
        let shared = Arc::new(Shared::new_for_test(wake));
        let mut sink = build_dir_sink(dir.path(), Some(shared.clone())).expect("sink");

        let shared_for_answer = shared.clone();
        let h = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                let req = {
                    let mut q = shared_for_answer
                        .inband_queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    q.pop_front()
                };
                if let Some(crate::terminal::SharedInband::Ask(req)) = req {
                    assert_eq!(req.name, "report.txt");
                    req.answer(AskAnswer::Rename);
                    return;
                }
                assert!(std::time::Instant::now() < deadline, "ask not received");
                std::thread::sleep(Duration::from_millis(1));
            }
        });

        let meta = nekoterm_core::inband::FileMeta::file("report.txt", Some(3));
        assert_eq!(
            sink.open(&meta).expect("open"),
            nekoterm_core::inband::SinkOpen::Fresh
        );
        sink.write(b"new").expect("write");
        let stored = sink.finish(true).expect("finish");
        h.join().expect("thread");

        assert_eq!(stored.as_deref(), Some("report (1).txt"));
        assert_eq!(std::fs::read(&existing).expect("read"), b"original");
        assert_eq!(
            std::fs::read(dir.path().join("report (1).txt")).expect("read renamed"),
            b"new"
        );
    }

    #[test]
    fn dropping_terminal_unblocks_dir_sink_collision_ask_promptly_with_skip() {
        struct DummySession;
        impl crate::session::Session for DummySession {
            fn write(&self, _: &[u8]) {}
            fn resize(&self, _: u16, _: u16) {}
            fn close(&self) {}
        }
        struct DummyEvents(std::sync::mpsc::Receiver<crate::session::SessionEvent>);
        impl crate::session::EventSource for DummyEvents {
            fn recv(&mut self) -> Option<crate::session::SessionEvent> {
                self.0.recv().ok()
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let existing = dir.path().join("dup.txt");
        std::fs::write(&existing, b"old").expect("write");

        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let connected = crate::session::Connected {
            session: Arc::new(DummySession),
            events: Box::new(DummyEvents(ev_rx)),
        };
        let (term, _wake) = crate::terminal::Terminal::start(
            connected,
            80,
            24,
            Arc::new(crate::theme::Theme::default()),
        )
        .expect("start terminal");

        let mut sink = build_dir_sink(dir.path(), Some(term.shared.clone())).expect("sink");
        let shared = term.shared.clone();
        let started = std::time::Instant::now();
        let jh = std::thread::spawn(move || {
            let meta = nekoterm_core::inband::FileMeta::file("dup.txt", Some(4));
            sink.open(&meta).expect("open")
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while shared
            .inband_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
        {
            assert!(std::time::Instant::now() < deadline, "ask was never queued");
            std::thread::sleep(Duration::from_millis(1));
        }

        drop(term);
        drop(ev_tx);
        let outcome = jh.join().expect("sink thread");
        assert_eq!(outcome, nekoterm_core::inband::SinkOpen::Skip);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "DirSink::open took {:?} after Terminal drop",
            started.elapsed()
        );
    }

    #[test]
    fn closing_terminal_with_active_inband_transfer_persists_cancelled() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let mut ui = InbandUi {
            private: false,
            host_key: "host:alice@box:22".into(),
            host_label: "box".into(),
            active_ledger_id: Some("inband:live-1".into()),
            active_created_at: 100,
            active_write_seq: 2,
            active_protocol: Some(Protocol::Zmodem),
            active_direction: Some(Direction::Download),
            active_bytes: 2048,
            active_total: Some(4096),
            ledger_store: Some(store.clone()),
            last_file_name: Some("dump.bin".into()),
            last_local_path: Some("/tmp/dump.bin".into()),
            ..InbandUi::default()
        };
        store
            .upsert_transfer(&nekoterm_store::TransferLedgerEntry {
                id: "inband:live-1".into(),
                protocol: nekoterm_store::TransferProtocol::Zmodem,
                direction: nekoterm_store::TransferDirection::Download,
                host_key: "host:alice@box:22".into(),
                host_label: "box".into(),
                name: "dump.bin".into(),
                local_path: "/tmp/dump.bin".into(),
                remote_path: String::new(),
                total_bytes: Some(4096),
                done_bytes: 2048,
                checkpoint_acked: 0,
                is_dir: false,
                status: nekoterm_store::TransferStatus::Active,
                error_text: String::new(),
                partial_name: String::new(),
                local_dev: None,
                local_ino: None,
                write_seq: 2,
                created_at: 100,
                updated_at: 150,
            })
            .unwrap();

        let (s, entry) = ui
            .take_cancelled_ledger_entry("Local")
            .expect("cancelled entry");
        assert_eq!(entry.status, nekoterm_store::TransferStatus::Cancelled);
        assert_eq!(entry.write_seq, 3);
        assert!(entry.partial_name.is_empty());
        // Calling again is a no-op (prevents double-write between close and Drop).
        assert!(ui.take_cancelled_ledger_entry("Local").is_none());

        s.upsert_transfer(&entry).unwrap();
        let rows = store.list_transfers(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, nekoterm_store::TransferStatus::Cancelled);
        assert_eq!(rows[0].write_seq, 3);
    }

    #[tokio::test]
    async fn cancel_inband_persistence_receiver_resolves_after_sqlite_cancelled_write() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let mut ui = InbandUi {
            private: false,
            host_key: "host:alice@box:22".into(),
            host_label: "box".into(),
            active_ledger_id: Some("inband:quit-1".into()),
            active_created_at: 100,
            active_write_seq: 4,
            active_protocol: Some(Protocol::Trzsz),
            active_direction: Some(Direction::Upload),
            active_bytes: 512,
            active_total: Some(1024),
            ledger_store: Some(store.clone()),
            last_file_name: Some("pkg.tgz".into()),
            last_local_path: Some("/tmp/pkg.tgz".into()),
            ..InbandUi::default()
        };
        store
            .upsert_transfer(&nekoterm_store::TransferLedgerEntry {
                id: "inband:quit-1".into(),
                protocol: nekoterm_store::TransferProtocol::Trzsz,
                direction: nekoterm_store::TransferDirection::Upload,
                host_key: "host:alice@box:22".into(),
                host_label: "box".into(),
                name: "pkg.tgz".into(),
                local_path: "/tmp/pkg.tgz".into(),
                remote_path: String::new(),
                total_bytes: Some(1024),
                done_bytes: 512,
                checkpoint_acked: 0,
                is_dir: false,
                status: nekoterm_store::TransferStatus::Active,
                error_text: String::new(),
                partial_name: String::new(),
                local_dev: None,
                local_ino: None,
                write_seq: 4,
                created_at: 100,
                updated_at: 150,
            })
            .unwrap();

        let (s, entry) = ui
            .take_cancelled_ledger_entry("Local")
            .expect("cancelled entry");
        let rx = persist_cancelled_inband_entry(s, entry);
        let ok = rx.await.expect("receiver resolves");
        assert!(ok);
        let rows = store.list_transfers(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, nekoterm_store::TransferStatus::Cancelled);
        assert_eq!(rows[0].write_seq, 5);
    }

    #[test]
    fn leftover_download_files_are_offered_for_the_folder_that_holds_them() {
        let a = PathBuf::from("a");
        let b = PathBuf::from("b");
        let files = vec![
            a.join(".nekoterm-recv-1.part"),
            a.join(".nekoterm-recv-2.part"),
        ];
        let mut st = InbandPaneState::new(Some(a.clone()));
        // No download folder yet: nothing to ask.
        assert_eq!(st.leftovers_to_probe(), None);
        st.open_manual_picker(Direction::Download).expect("picker");
        assert_eq!(st.leftovers_to_probe(), Some(a.clone()));
        assert_eq!(st.leftovers_to_probe(), None, "asked once for a folder");
        assert_eq!(
            st.leftovers_offer(),
            None,
            "nothing is offered before the answer"
        );
        st.leftovers_probed(&a, files.clone());
        let line = st.leftovers_offer().expect("offered");
        assert!(line.contains('2') && line.contains("unfinished"), "{line}");
        assert_eq!(leftovers_offer_text(0), None);
        assert!(
            leftovers_offer_text(1)
                .expect("one")
                .contains("1 unfinished download file")
        );
        // Another folder chosen: the offer is for the old folder and goes away; the old
        // answer arriving late is not taken for the new folder.
        st.set_dest_dir(b.clone());
        assert_eq!(st.leftovers_offer(), None);
        assert_eq!(st.leftovers_to_probe(), Some(b.clone()));
        st.leftovers_probed(&a, files.clone());
        assert_eq!(st.leftovers_offer(), None, "a stale answer is dropped");
        st.leftovers_probed(&b, vec![b.join(".nekoterm-recv-3.part")]);
        assert!(st.leftovers_offer().is_some());
        // Remove: the files of the folder asked, once.
        let (dir, got) = st.take_leftovers_to_remove().expect("remove");
        assert_eq!(
            (dir, got),
            (b.clone(), vec![b.join(".nekoterm-recv-3.part")])
        );
        assert_eq!(st.take_leftovers_to_remove(), None);
        assert_eq!(st.leftovers_offer(), None);
        // An empty folder offers nothing.
        st.set_dest_dir(a.clone());
        assert_eq!(st.leftovers_to_probe(), Some(a.clone()));
        st.leftovers_probed(&a, Vec::new());
        assert_eq!(st.leftovers_offer(), None);
        // What the notice says after Remove.
        assert_eq!(
            leftovers_removed_text(2, 0, 0),
            "Removed 2 unfinished download files."
        );
        assert_eq!(
            leftovers_removed_text(1, 0, 2),
            "Removed 1 unfinished download file; 2 could not be removed."
        );
        assert_eq!(
            leftovers_removed_text(0, 3, 0),
            "The unfinished download files were already gone.",
            "already gone is not an error"
        );
        assert_eq!(
            leftovers_removed_text(1, 1, 0),
            "Removed 1 unfinished download file."
        );
    }

    #[test]
    fn leftovers_are_read_again_for_each_new_offer_or_picker() {
        let a = PathBuf::from("a");
        let files = vec![a.join(".nekoterm-recv-1.part")];
        let mut st = InbandPaneState::new(Some(a.clone()));
        st.open_manual_picker(Direction::Download).expect("picker");
        assert_eq!(st.leftovers_to_probe(), Some(a.clone()));
        st.leftovers_probed(&a, files.clone());
        assert!(st.leftovers_offer().is_some());
        // The picker closes and opens again for the same folder: nothing known carries over, the
        // folder is read again (the files may be gone, or new ones may be there).
        st.close_manual_picker();
        assert_eq!(st.leftovers_offer(), None);
        st.open_manual_picker(Direction::Download).expect("picker");
        assert_eq!(st.leftovers_offer(), None, "no answer from before");
        assert_eq!(st.leftovers_to_probe(), Some(a.clone()), "read again");
        // Same after an offer is declined or a transfer starts and the next offer comes.
        st.leftovers_probed(&a, files);
        assert!(st.leftovers_offer().is_some());
        st.close_manual_picker();
        st.open_manual_picker(Direction::Upload).expect("picker");
        assert_eq!(
            st.leftovers_to_probe(),
            None,
            "an upload has no download folder"
        );
        st.close_manual_picker();
        st.open_manual_picker(Direction::Download).expect("picker");
        assert_eq!(st.leftovers_to_probe(), Some(a));
    }

    #[test]
    fn starting_stashes_raced_offer_and_promotes_on_control_ignored_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = InbandPaneState::new(Some(dir.path().to_path_buf()));
        st.open_manual_picker(Direction::Download).expect("picker");
        st.start_manual(
            99,
            Direction::Download,
            Protocol::Ymodem { g: false },
            Some(dir.path().to_path_buf()),
        );
        assert!(matches!(st.phase, InbandPhase::Starting(_)));

        // Concurrent incoming Offered from driver arrives while Start is in flight: must be stashed.
        st.apply_msg(InbandMsg::Transfer {
            id: 42,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        assert!(matches!(
            &st.phase,
            InbandPhase::Starting(s) if s.stashed_offer.as_ref().is_some_and(|o| o.id == 42)
        ));

        // Driver rejects Start with Busy -> stashed offer promotes to Offered immediately.
        st.apply_msg(InbandMsg::ControlIgnored(ControlIgnored {
            control: ControlKind::Start,
            id: Some(99),
            reason: IgnoreReason::Busy,
        }));
        match &st.phase {
            InbandPhase::Offered(o) => {
                assert_eq!(o.id, 42);
                assert_eq!(o.protocol, Protocol::Zmodem);
            }
            other => panic!("expected Offered after ControlIgnored(Start), got {other:?}"),
        }
    }

    #[test]
    fn starting_promotes_to_transferring_on_file_started_and_progress() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = InbandPaneState::new(Some(dir.path().to_path_buf()));
        st.start_manual(77, Direction::Upload, Protocol::Zmodem, None);
        st.apply_msg(InbandMsg::Transfer {
            id: 77,
            event: TransferEvent::FileStarted {
                index: 0,
                name: "send.bin".into(),
                size: Some(1024),
                resumed_from: 0,
            },
        });
        match &st.phase {
            InbandPhase::Transferring(t) => {
                assert_eq!(t.id, 77);
                assert_eq!(t.current_file.as_deref(), Some("send.bin"));
                assert_eq!(t.file_total, Some(1024));
            }
            other => panic!("expected Transferring, got {other:?}"),
        }
    }

    #[test]
    fn set_ask_while_cancelling_immediately_skips_instead_of_stalling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut st = InbandPaneState::new(Some(dir.path().to_path_buf()));
        st.apply_msg(InbandMsg::Transfer {
            id: 5,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        });
        st.accept_receive().expect("accept");
        assert_eq!(st.begin_cancel(), Some(5));

        let (ask_tx, ask_rx) = std::sync::mpsc::channel();
        let existing = dir.path().join("dup.txt");
        std::fs::write(&existing, b"old").expect("write");
        let mut sink = DirSink::new(dir.path(), nekoterm_core::inband::Collision::Ask).on_ask(
            move |req| {
                let _ = ask_tx.send(req);
            },
            DEFAULT_ASK_TIMEOUT,
        );
        let jh = std::thread::spawn(move || {
            let meta = nekoterm_core::inband::FileMeta::file("dup.txt", Some(10));
            sink.open(&meta).expect("open")
        });
        let req = ask_rx.recv().expect("ask request");
        st.set_ask(req);
        assert_eq!(
            jh.join().expect("sink thread"),
            nekoterm_core::inband::SinkOpen::Skip
        );
        match &st.phase {
            InbandPhase::Transferring(t) => {
                assert!(t.cancelling);
                assert!(t.ask.is_none(), "ask must not be stored while cancelling");
            }
            other => panic!("unexpected phase: {other:?}"),
        }
    }

    #[test]
    fn set_ask_during_manual_receive_starting_promotes_and_prompts_instead_of_skipping() {
        let dir = tempfile::tempdir().expect("tempdir");
        let existing = dir.path().join("dup.txt");
        std::fs::write(&existing, b"old").expect("write");

        let mut st = InbandPaneState::new(Some(dir.path().to_path_buf()));
        st.start_manual(
            42,
            Direction::Download,
            Protocol::Ymodem { g: false },
            Some(dir.path().to_path_buf()),
        );
        assert!(matches!(st.phase, InbandPhase::Starting(_)));

        // Ask arrives BEFORE FileStarted while still in Starting(Download).
        let (ask_tx, ask_rx) = std::sync::mpsc::channel();
        let mut sink = DirSink::new(dir.path(), nekoterm_core::inband::Collision::Ask).on_ask(
            move |req| {
                let _ = ask_tx.send(req);
            },
            DEFAULT_ASK_TIMEOUT,
        );
        let jh = std::thread::spawn(move || {
            let meta = nekoterm_core::inband::FileMeta::file("dup.txt", Some(10));
            sink.open(&meta).expect("open")
        });
        let req = ask_rx.recv().expect("ask request");
        st.set_ask(req);

        match &st.phase {
            InbandPhase::Transferring(t) => {
                assert_eq!(t.id, 42);
                assert_eq!(t.direction, Direction::Download);
                assert_eq!(t.protocol, Protocol::Ymodem { g: false });
                assert_eq!(t.dest_dir.as_deref(), Some(dir.path()));
                assert!(
                    t.ask.is_some(),
                    "ask prompt must be stored on promoted state"
                );
            }
            other => panic!("expected promoted Transferring phase, got {other:?}"),
        }

        // Answering Overwrite unblocks the sink with Fresh (not auto-Skip).
        st.answer_ask(AskAnswer::Overwrite);
        assert_eq!(
            jh.join().expect("sink thread"),
            nekoterm_core::inband::SinkOpen::Fresh
        );

        // Cancelling Starting(Download) or Starting(Upload) must still auto-skip.
        let mut st_cancel = InbandPaneState::new(Some(dir.path().to_path_buf()));
        st_cancel.start_manual(
            43,
            Direction::Download,
            Protocol::Ymodem { g: false },
            Some(dir.path().to_path_buf()),
        );
        assert_eq!(st_cancel.begin_cancel(), Some(43));

        let (ask_tx2, ask_rx2) = std::sync::mpsc::channel();
        let mut sink2 = DirSink::new(dir.path(), nekoterm_core::inband::Collision::Ask).on_ask(
            move |req| {
                let _ = ask_tx2.send(req);
            },
            DEFAULT_ASK_TIMEOUT,
        );
        let jh2 = std::thread::spawn(move || {
            let meta = nekoterm_core::inband::FileMeta::file("dup.txt", Some(10));
            sink2.open(&meta).expect("open")
        });
        st_cancel.set_ask(ask_rx2.recv().expect("ask2"));
        assert_eq!(
            jh2.join().expect("sink2 thread"),
            nekoterm_core::inband::SinkOpen::Skip
        );
        assert!(matches!(st_cancel.phase, InbandPhase::Starting(_)));

        let mut st_up = InbandPaneState::new(Some(dir.path().to_path_buf()));
        st_up.start_manual(44, Direction::Upload, Protocol::Ymodem { g: false }, None);
        let (ask_tx3, ask_rx3) = std::sync::mpsc::channel();
        let mut sink3 = DirSink::new(dir.path(), nekoterm_core::inband::Collision::Ask).on_ask(
            move |req| {
                let _ = ask_tx3.send(req);
            },
            DEFAULT_ASK_TIMEOUT,
        );
        let jh3 = std::thread::spawn(move || {
            let meta = nekoterm_core::inband::FileMeta::file("dup.txt", Some(10));
            sink3.open(&meta).expect("open")
        });
        st_up.set_ask(ask_rx3.recv().expect("ask3"));
        assert_eq!(
            jh3.join().expect("sink3 thread"),
            nekoterm_core::inband::SinkOpen::Skip
        );
        assert!(matches!(st_up.phase, InbandPhase::Starting(_)));
    }

    #[test]
    fn take_cancelled_ledger_entry_handles_starting_phase() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let mut ui = InbandUi {
            private: false,
            host_key: "host:alice@box:22".into(),
            host_label: "box".into(),
            active_ledger_id: Some("inband:start-1".into()),
            active_created_at: 200,
            active_write_seq: 1,
            ledger_store: Some(store.clone()),
            ..InbandUi::default()
        };
        ui.state
            .start_manual(88, Direction::Download, Protocol::Ymodem { g: false }, None);
        let (_, entry) = ui
            .take_cancelled_ledger_entry("Local")
            .expect("cancelled entry from Starting");
        assert_eq!(entry.protocol, nekoterm_store::TransferProtocol::Ymodem);
        assert_eq!(entry.direction, nekoterm_store::TransferDirection::Download);
        assert_eq!(entry.status, nekoterm_store::TransferStatus::Cancelled);
        assert_eq!(entry.done_bytes, 0);
        assert_eq!(entry.total_bytes, None);
    }

    /// Audit 5 F4: the strip and the ledger read one outcome and one note from the Done state, so
    /// a warning-toned partial failure is Failed for both (it used to be Completed on the strip
    /// and Failed in the ledger), and success/info results are not.
    #[test]
    fn done_state_carries_one_outcome_and_note_for_strip_and_ledger() {
        use nekoterm_store::TransferStatus::{Cancelled, Completed, Failed};
        // (direction, files ok, skipped, failed, confirmed) -> (tone, outcome, sticks)
        let table = [
            (
                Direction::Download,
                2,
                0,
                0,
                true,
                DoneTone::Success,
                Completed,
                false,
            ),
            (
                Direction::Download,
                2,
                1,
                1,
                true,
                DoneTone::Warning,
                Failed,
                true,
            ),
            (
                Direction::Download,
                2,
                1,
                0,
                true,
                DoneTone::Success,
                Completed,
                false,
            ),
            (
                Direction::Download,
                0,
                0,
                3,
                true,
                DoneTone::Error,
                Failed,
                true,
            ),
            (
                Direction::Download,
                0,
                2,
                0,
                true,
                DoneTone::Info,
                Completed,
                false,
            ),
            (
                Direction::Download,
                0,
                0,
                0,
                true,
                DoneTone::Info,
                Completed,
                false,
            ),
            (
                Direction::Upload,
                2,
                0,
                0,
                false,
                DoneTone::Warning,
                Completed,
                true,
            ),
            (
                Direction::Upload,
                2,
                0,
                1,
                true,
                DoneTone::Warning,
                Failed,
                true,
            ),
            (
                Direction::Upload,
                0,
                0,
                1,
                true,
                DoneTone::Error,
                Failed,
                true,
            ),
        ];
        for (dir, ok, skipped, failed, confirmed, tone, outcome, sticks) in table {
            let d = summarize_finished(dir, None, None, ok, skipped, failed, confirmed);
            let case =
                format!("{dir:?} ok={ok} skipped={skipped} failed={failed} confirmed={confirmed}");
            assert_eq!(d.tone, tone, "{case}");
            assert_eq!(d.outcome, outcome, "{case}");
            assert_eq!(d.stays_until_dismissed(), sticks, "{case}");
            // A completed transfer has no error text; any other outcome says why.
            assert_eq!(d.note.is_empty(), outcome == Completed, "{case}");
            if outcome != Completed {
                assert!(d.message.contains(&d.note), "{case}: {:?}", d.note);
            }
        }
        // The last file error reaches the note of a partial failure, for History.
        let d = summarize_finished(Direction::Download, None, Some("disk full"), 2, 0, 1, true);
        assert_eq!(d.outcome, Failed);
        assert!(d.note.ends_with(": disk full"), "{:?}", d.note);
        // History shows the status next to the note: the note must not repeat it.
        assert_eq!(ledger_note(Cancelled, "Transfer cancelled"), "");
        assert_eq!(ledger_note(Cancelled, "Transfer cancelled by remote"), "");
        assert_eq!(
            ledger_note(
                Cancelled,
                "Transfer cancelled: remote batch contains folders (not enabled)"
            ),
            "remote batch contains folders (not enabled)"
        );
        assert_eq!(ledger_note(Failed, "Transfer failed: stalled"), "stalled");
        assert_eq!(ledger_note(Completed, "Received 1 file"), "");
        // Cancelled by the user or the remote: Cancelled; a start that was refused: Failed.
        let c = DoneState::new(DoneTone::Warning, "Transfer cancelled: folders".into())
            .with_outcome(Cancelled);
        assert_eq!((c.outcome, c.stays_until_dismissed()), (Cancelled, true));
        assert_eq!(
            DoneState::new(DoneTone::Info, "x".into()).outcome,
            Cancelled
        );
        assert!(!DoneState::new(DoneTone::Success, "x".into()).stays_until_dismissed());
        assert!(!DoneState::new(DoneTone::Info, "x".into()).stays_until_dismissed());
    }

    /// A refused start while transferring is a failure, and a cancel because the batch carries
    /// folders is a cancel: through the state machine, in both phases that can see it.
    #[test]
    fn a_refused_start_and_a_folder_cancel_end_with_the_outcome_the_ledger_records() {
        use nekoterm_store::TransferStatus::{Cancelled, Failed};
        let dir = tempfile::tempdir().expect("tempdir");
        let offer = |id| InbandMsg::Transfer {
            id,
            event: TransferEvent::Offered(Offer {
                direction: Direction::Download,
                protocol: Protocol::Zmodem,
                files: vec![],
                source: OfferSource::Detected,
            }),
        };
        let mut st = InbandPaneState::new(Some(dir.path().to_path_buf()));
        // Transferring, then the driver says the start was refused.
        st.apply_msg(offer(21));
        st.accept_receive().expect("accept");
        st.apply_msg(InbandMsg::ControlIgnored(ControlIgnored {
            control: ControlKind::Start,
            id: Some(21),
            reason: IgnoreReason::Busy,
        }));
        match &st.phase {
            InbandPhase::Done(d) => {
                assert_eq!((d.tone, d.outcome), (DoneTone::Warning, Failed));
                assert!(
                    d.note.starts_with("Transfer could not start"),
                    "{:?}",
                    d.note
                );
            }
            other => panic!("unexpected phase: {other:?}"),
        }
        // A batch with folders, seen while transferring.
        st.dismiss_done();
        st.apply_msg(offer(22));
        st.accept_receive().expect("accept");
        let eff = st.apply_msg(InbandMsg::Transfer {
            id: 22,
            event: TransferEvent::CarriesDirectories,
        });
        assert_eq!(eff, Some(InbandEffect::Cancel(22)));
        st.apply_msg(InbandMsg::Transfer {
            id: 22,
            event: TransferEvent::Cancelled { by_user: true },
        });
        match &st.phase {
            InbandPhase::Done(d) => {
                assert_eq!((d.tone, d.outcome), (DoneTone::Warning, Cancelled));
                assert_eq!(d.note, "remote batch contains folders (not enabled)");
            }
            other => panic!("unexpected phase: {other:?}"),
        }
        // The same while starting (manual start).
        st.dismiss_done();
        st.start_manual(
            23,
            Direction::Download,
            Protocol::Trzsz,
            Some(dir.path().to_path_buf()),
        );
        st.apply_msg(InbandMsg::Transfer {
            id: 23,
            event: TransferEvent::CarriesDirectories,
        });
        st.apply_msg(InbandMsg::Transfer {
            id: 23,
            event: TransferEvent::Cancelled { by_user: true },
        });
        assert!(matches!(&st.phase, InbandPhase::Done(d) if d.outcome == Cancelled));
        // A plain cancel keeps no note: History's "Cancelled" says it.
        st.dismiss_done();
        st.apply_msg(offer(24));
        st.accept_receive().expect("accept");
        st.apply_msg(InbandMsg::Transfer {
            id: 24,
            event: TransferEvent::Cancelled { by_user: true },
        });
        assert!(
            matches!(&st.phase, InbandPhase::Done(d) if d.outcome == Cancelled && d.note.is_empty())
        );
    }

    #[test]
    fn the_offer_names_a_line_that_is_not_eight_bit_clean() {
        use nekoterm_core::inband::PipeProps;
        assert_eq!(eight_bit_note(PipeProps::CLEAN), None);
        let note = eight_bit_note(PipeProps::CAUTIOUS).expect("a note");
        assert!(note.contains("7-bit") && note.contains("ZMODEM"));
        let seven = PipeProps::for_serial(nekoterm_core::serial::DataBits::Seven);
        assert!(eight_bit_note(seven).is_some());
        let eight = PipeProps::for_serial(nekoterm_core::serial::DataBits::Eight);
        assert!(eight.escape_ctl && eight_bit_note(eight).is_none());
    }

    /// The same, through the state machine: each way a transfer can end sets outcome and tone once.
    #[test]
    fn every_ending_of_a_transfer_sets_the_outcome_with_the_tone() {
        use nekoterm_store::TransferStatus::Failed;
        let mut st = InbandPaneState::new(None);
        st.on_session_ended();
        assert!(matches!(st.phase, InbandPhase::Idle));
        st.phase = InbandPhase::Done(DoneState::new(DoneTone::Error, "boom".into()));
        assert!(
            matches!(&st.phase, InbandPhase::Done(d) if d.outcome == Failed && d.note == "boom")
        );
        st.dismiss_done();
        assert!(matches!(st.phase, InbandPhase::Idle));
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use crate::theme::Theme;
    use crate::view::TermSettings;
    use bytes::Bytes;
    use gpui::{
        Bounds, Focusable as _, Keystroke, Modifiers, MouseButton, Pixels, Render, TestAppContext,
        VisualTestContext, point, px, size,
    };
    use nekoterm_core::stream::{
        BoxFuture, ByteSession, SessionEvent as CoreEvent, SessionKind, SessionState,
    };
    use std::any::Any;
    use std::sync::Mutex;

    struct MockByte {
        written: Mutex<Vec<u8>>,
        state: Mutex<SessionState>,
    }

    impl MockByte {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                written: Mutex::new(Vec::new()),
                state: Mutex::new(SessionState::Running),
            })
        }
        fn take_written(&self) -> Vec<u8> {
            std::mem::take(
                &mut *self
                    .written
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        }
        fn written_snapshot(&self) -> Vec<u8> {
            self.written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    struct WrapByte(Arc<MockByte>);

    impl ByteSession for WrapByte {
        fn kind(&self) -> SessionKind {
            SessionKind::Pty
        }
        fn state(&self) -> SessionState {
            self.0
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
        fn try_write(&self, data: Bytes) -> bool {
            self.0
                .written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(&data);
            true
        }
        fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
            self.try_write(data);
            Box::pin(async { true })
        }
        fn write_blocking(&self, data: Bytes) -> bool {
            self.try_write(data)
        }
        fn resize(&self, _c: u16, _r: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn close(&self) {
            *self
                .0
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                SessionState::Ended(nekoterm_core::stream::SessionEnd::ClosedLocally);
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    struct Host {
        term: Entity<TerminalView>,
    }

    impl Render for Host {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.term.clone())
        }
    }

    fn rig(
        cx: &mut TestAppContext,
    ) -> (
        Entity<TerminalView>,
        Arc<MockByte>,
        tokio::sync::mpsc::Sender<CoreEvent>,
        &mut VisualTestContext,
    ) {
        rig_with(TermSettings::default(), true, cx)
    }

    fn rig_with(
        settings: TermSettings,
        detect_on: bool,
        cx: &mut TestAppContext,
    ) -> (
        Entity<TerminalView>,
        Arc<MockByte>,
        tokio::sync::mpsc::Sender<CoreEvent>,
        &mut VisualTestContext,
    ) {
        let byte = MockByte::new();
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        let connected = crate::streams::adapter::connected_with_detect(
            Box::new(WrapByte(byte.clone())),
            rx,
            crate::streams::adapter::Flavour::Local,
            detect_on,
        )
        .expect("connected");
        let term = cx.update(|cx| {
            cx.new(|cx| {
                TerminalView::from_connected_with(
                    settings,
                    Arc::new(Theme::default()),
                    "inband-test".into(),
                    connected,
                    None,
                    80,
                    24,
                    cx,
                )
            })
        });
        let t2 = term.clone();
        let (_, cx) = cx.add_window_view(move |_, _| Host { term: t2 });
        cx.update(|window, app| {
            crate::ui::focus::KeyboardGate::set(window, app, crate::ui::focus::Layer::Terminal);
        });
        cx.simulate_resize(size(px(900.0), px(500.0)));
        cx.run_until_parked();
        (term, byte, tx, cx)
    }

    fn redraw(cx: &mut VisualTestContext) {
        // Advance the simulated executor clock so TerminalView's repaint pacer timer
        // (`cx.background_executor().timer(wait)`) cannot stall between rapid wake-ups.
        cx.background_executor
            .advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }

    fn wait_until(
        cx: &mut VisualTestContext,
        mut pred: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            redraw(cx);
            if pred(cx) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "condition not met within 5 s"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The protocol's abort: five CAN bytes in a row (a ZDLE alone, as in a header, is one).
    fn has_abort_run(written: &[u8]) -> bool {
        written.windows(5).any(|w| w.iter().all(|b| *b == 0x18))
    }

    fn click_bounds(cx: &mut VisualTestContext, b: Bounds<Pixels>) {
        let center = point(
            b.origin.x + b.size.width * 0.5,
            b.origin.y + b.size.height * 0.5,
        );
        cx.simulate_mouse_down(center, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(center, MouseButton::Left, Modifiers::none());
        redraw(cx);
    }

    #[gpui::test]
    fn receive_offer_banner_renders_and_decline_aborts(cx: &mut TestAppContext) {
        let (term, byte, tx, cx) = rig(cx);
        tx.try_send(CoreEvent::Data(Bytes::from_static(
            b"**\x18B00000000000000\r\n",
        )))
        .expect("send zrqinit");

        wait_until(cx, |cx| cx.debug_bounds("inband-receive").is_some());
        assert!(cx.debug_bounds("inband-banner").is_some());
        let decline_bounds = cx.debug_bounds("inband-decline").expect("decline button");

        click_bounds(cx, decline_bounds);

        wait_until(cx, |cx| {
            cx.update(|_, app| matches!(term.read(app).inband_phase(), InbandPhase::Idle))
                && byte.written_snapshot().contains(&0x18)
        });
        assert!(cx.update(|_, app| !term.update(app, |v, cx| v.inband_banner_visible(cx))));
        let written = byte.written_snapshot();
        assert!(
            written.contains(&0x18),
            "decline should send protocol abort CAN bytes: {written:?}"
        );
    }

    #[gpui::test]
    fn send_offer_banner_renders_choose_files_and_decline(cx: &mut TestAppContext) {
        let (term, _byte, tx, cx) = rig(cx);
        tx.try_send(CoreEvent::Data(Bytes::from_static(
            b"**\x18B0100000023be50\r\n",
        )))
        .expect("send zrinit");

        wait_until(cx, |cx| cx.debug_bounds("inband-choose-files").is_some());
        let decline_bounds = cx.debug_bounds("inband-decline").expect("decline button");

        click_bounds(cx, decline_bounds);
        wait_until(cx, |cx| {
            cx.update(|_, app| matches!(term.read(app).inband_phase(), InbandPhase::Idle))
        });
    }

    #[gpui::test]
    fn active_transfer_shows_progress_gates_keyboard_and_cancel_aborts(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (term, byte, tx, cx) = rig(cx);

        tx.try_send(CoreEvent::Data(Bytes::from_static(
            b"**\x18B00000000000000\r\n",
        )))
        .expect("send zrqinit");
        wait_until(cx, |cx| cx.debug_bounds("inband-receive").is_some());

        // Point offer destination to our temporary directory.
        cx.update(|_, app| {
            term.update(app, |v, cx| {
                v.inband.state.set_dest_dir(dir.path().to_path_buf());
                cx.notify();
            });
        });
        redraw(cx);
        let recv_bounds = cx.debug_bounds("inband-receive").expect("receive button");
        click_bounds(cx, recv_bounds);

        wait_until(cx, |cx| cx.debug_bounds("inband-cancel").is_some());
        assert!(cx.debug_bounds("inband-progress-bar").is_some());
        assert!(cx.update(|_, app| term.read(app).has_active_inband_transfer()));

        // Clear protocol ZRINIT bytes written so far, focus terminal, and try typing/pasting.
        let _ = byte.take_written();
        cx.update(|window, app| {
            let h = term.read(app).focus_handle(app);
            window.focus(&h);
        });
        redraw(cx);

        cx.simulate_keystrokes("leak_typing");
        let pasted = cx.update(|_, app| term.update(app, |v, cx| v.paste_text("leak_paste", cx)));
        assert!(!pasted, "paste must be refused during active transfer");
        redraw(cx);

        let leaked = byte.written_snapshot();
        assert!(
            !String::from_utf8_lossy(&leaked).contains("leak"),
            "keystrokes or paste leaked into protocol stream: {leaked:?}"
        );

        // Cancel via button; protocol abort is sent and normal typing works again.
        let cancel_bounds = cx.debug_bounds("inband-cancel").expect("cancel button");
        click_bounds(cx, cancel_bounds);

        wait_until(cx, |cx| {
            cx.update(|_, app| !term.read(app).has_active_inband_transfer())
        });
        // The view leaves the transfer when the driver reports its end; the abort bytes go out
        // through the driver's writer, which can be a moment behind that report.
        wait_until(cx, |_| has_abort_run(&byte.written_snapshot()));
        let after_cancel = byte.take_written();
        assert!(
            has_abort_run(&after_cancel),
            "cancel should send protocol abort CAN bytes: {after_cancel:?}"
        );

        cx.simulate_keystrokes("ok");
        redraw(cx);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if String::from_utf8_lossy(&byte.written_snapshot()).contains("ok") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "normal typing did not resume after cancel"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[gpui::test]
    fn escape_cancels_active_transfer_without_leaking(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (term, byte, tx, cx) = rig(cx);

        tx.try_send(CoreEvent::Data(Bytes::from_static(
            b"**\x18B00000000000000\r\n",
        )))
        .expect("send zrqinit");
        wait_until(cx, |cx| cx.debug_bounds("inband-receive").is_some());

        cx.update(|_, app| {
            term.update(app, |v, cx| {
                v.inband.state.set_dest_dir(dir.path().to_path_buf());
                cx.notify();
            });
        });
        redraw(cx);
        let recv_bounds = cx.debug_bounds("inband-receive").expect("receive button");
        click_bounds(cx, recv_bounds);
        wait_until(cx, |cx| cx.debug_bounds("inband-cancel").is_some());

        let _ = byte.take_written();
        cx.update(|window, app| {
            crate::ui::focus::KeyboardGate::set(window, app, crate::ui::focus::Layer::Terminal);
            let h = term.read(app).focus_handle(app);
            window.focus(&h);
        });
        redraw(cx);
        cx.update(|window, app| {
            window.dispatch_keystroke(Keystroke::parse("escape").expect("escape keystroke"), app);
        });
        redraw(cx);

        wait_until(cx, |cx| {
            cx.update(|_, app| !term.read(app).has_active_inband_transfer())
        });
        // The abort bytes go out through the driver's writer, which can be a moment behind the
        // report that ends the transfer: wait for them, not for the order.
        wait_until(cx, |_| has_abort_run(&byte.written_snapshot()));
        let written = byte.written_snapshot();
        assert!(
            !written.contains(&0x1b),
            "Esc should cancel protocol, not send raw ESC byte: {written:?}"
        );
    }

    #[gpui::test]
    fn collision_ask_renders_buttons_and_answers_request(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (term, _byte, tx, cx) = rig(cx);

        tx.try_send(CoreEvent::Data(Bytes::from_static(
            b"**\x18B00000000000000\r\n",
        )))
        .expect("send zrqinit");
        wait_until(cx, |cx| cx.debug_bounds("inband-receive").is_some());

        cx.update(|_, app| {
            term.update(app, |v, cx| {
                v.inband.state.set_dest_dir(dir.path().to_path_buf());
                cx.notify();
            });
        });
        redraw(cx);
        let recv_bounds = cx.debug_bounds("inband-receive").expect("receive button");
        click_bounds(cx, recv_bounds);
        wait_until(cx, |cx| cx.debug_bounds("inband-cancel").is_some());

        // Inject a Collision::Ask request via Shared::push_inband_ask.
        let (ask_tx, ask_rx) = std::sync::mpsc::channel();
        // Construct AskRequest via DirSink on a colliding file.
        let existing = dir.path().join("dup.txt");
        std::fs::write(&existing, b"old").expect("write");
        let mut sink = DirSink::new(dir.path(), nekoterm_core::inband::Collision::Ask).on_ask(
            move |req| {
                let _ = ask_tx.send(req);
            },
            DEFAULT_ASK_TIMEOUT,
        );
        let jh = std::thread::spawn(move || {
            let meta = nekoterm_core::inband::FileMeta::file("dup.txt", Some(4));
            sink.open(&meta).expect("open")
        });
        let req = ask_rx.recv().expect("ask request");
        cx.update(|_, app| {
            if let Some(t) = term.read(app).terminal() {
                t.shared.push_inband_ask(req);
            }
        });
        wait_until(cx, |cx| cx.debug_bounds("inband-ask-rename").is_some());
        assert!(cx.debug_bounds("inband-ask-overwrite").is_some());
        assert!(cx.debug_bounds("inband-ask-skip").is_some());

        let rename_bounds = cx.debug_bounds("inband-ask-rename").expect("rename button");
        click_bounds(cx, rename_bounds);
        assert_eq!(
            jh.join().expect("sink thread"),
            nekoterm_core::inband::SinkOpen::Fresh
        );
    }

    #[gpui::test]
    fn stale_picker_result_does_not_accept_replacement_offer(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let send_file = dir.path().join("payload.bin");
        std::fs::write(&send_file, b"abc").expect("write");

        let (term, _byte, _tx, cx) = rig(cx);
        let (pick_tx, pick_rx) = futures::channel::oneshot::channel();

        cx.update(|window, app| {
            term.update(app, |v, cx| {
                v.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 1,
                        event: TransferEvent::Offered(nekoterm_core::inband::Offer {
                            direction: Direction::Upload,
                            protocol: Protocol::Zmodem,
                            files: vec![],
                            source: nekoterm_core::inband::OfferSource::Detected,
                        }),
                    },
                    cx,
                );
                v.choose_inband_files_rx(pick_rx, window, cx);
                assert!(v.inband.picker_task.is_some());

                // Replace offer #1 with offer #2 before the picker responds.
                v.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 2,
                        event: TransferEvent::Offered(nekoterm_core::inband::Offer {
                            direction: Direction::Upload,
                            protocol: Protocol::Zmodem,
                            files: vec![],
                            source: nekoterm_core::inband::OfferSource::Detected,
                        }),
                    },
                    cx,
                );
                assert!(v.inband.picker_task.is_none());
            });
        });

        let _ = pick_tx.send(Ok(Some(vec![send_file])));
        redraw(cx);

        cx.update(|_, app| {
            let v = term.read(app);
            assert!(!v.has_active_inband_transfer());
            match v.inband_phase() {
                InbandPhase::Offered(o) => assert_eq!(o.id, 2),
                other => panic!("expected Offered(2), got {other:?}"),
            }
        });
    }

    #[gpui::test]
    fn open_inband_path_entry_rejected_in_idle_transferring_and_done(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (term, _byte, _tx, cx) = rig(cx);

        cx.update(|window, app| {
            term.update(app, |v, cx| {
                v.open_inband_path_entry(PathEntryTarget::ReceiveFolder, window, cx);
                assert!(v.inband.path_entry.is_none(), "rejected in Idle");

                v.inband.state.start_manual(
                    9,
                    Direction::Download,
                    Protocol::Ymodem { g: false },
                    Some(dir.path().to_path_buf()),
                );
                v.open_inband_path_entry(PathEntryTarget::ReceiveFolder, window, cx);
                assert!(v.inband.path_entry.is_none(), "rejected in Transferring");

                v.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 9,
                        event: TransferEvent::Failed(nekoterm_core::inband::FailReason::Stalled),
                    },
                    cx,
                );
                v.open_inband_path_entry(PathEntryTarget::SendFiles, window, cx);
                assert!(v.inband.path_entry.is_none(), "rejected in Done");
            });
        });
    }

    #[gpui::test]
    fn inband_transfers_false_declines_early_offer_without_showing_banner(cx: &mut TestAppContext) {
        let settings = TermSettings {
            inband_transfers: false,
            ..TermSettings::default()
        };
        let (term, byte, _tx, cx) = rig_with(settings, true, cx);

        cx.update(|_, app| {
            term.update(app, |v, cx| {
                v.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 42,
                        event: TransferEvent::Offered(nekoterm_core::inband::Offer {
                            direction: Direction::Download,
                            protocol: Protocol::Zmodem,
                            files: vec![],
                            source: nekoterm_core::inband::OfferSource::Detected,
                        }),
                    },
                    cx,
                );
                assert_eq!(v.inband_phase(), &InbandPhase::Idle);
                assert!(!v.inband_banner_visible(cx));
            });
        });
        redraw(cx);
        assert!(
            !byte.written_snapshot().contains(&0x18),
            "early decline should not abort remote"
        );
    }

    #[gpui::test]
    fn queued_ask_then_file_done_skipped_in_single_wake_leaves_ask_none(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let existing = dir.path().join("dup.txt");
        std::fs::write(&existing, b"old").expect("write");

        let (term, _byte, _tx, cx) = rig(cx);
        let (ask_tx, ask_rx) = std::sync::mpsc::channel();
        let mut sink = DirSink::new(dir.path(), nekoterm_core::inband::Collision::Ask).on_ask(
            move |req| {
                let _ = ask_tx.send(req);
            },
            DEFAULT_ASK_TIMEOUT,
        );
        let jh = std::thread::spawn(move || {
            let meta = nekoterm_core::inband::FileMeta::file("dup.txt", Some(4));
            sink.open(&meta).expect("open")
        });
        let req = ask_rx.recv().expect("ask request");

        cx.update(|_, app| {
            term.update(app, |v, cx| {
                v.inband.state.start_manual(
                    77,
                    Direction::Download,
                    Protocol::Zmodem,
                    Some(dir.path().to_path_buf()),
                );
                let t = v.terminal().expect("terminal");
                {
                    let mut q = t
                        .shared
                        .inband_queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    q.push_back(crate::terminal::SharedInband::Ask(req));
                    q.push_back(crate::terminal::SharedInband::Msg(InbandMsg::Transfer {
                        id: 77,
                        event: TransferEvent::FileDone {
                            index: 0,
                            name: "dup.txt".into(),
                            result: nekoterm_core::inband::FileResult::Skipped,
                        },
                    }));
                }
                t.shared.notify.mark();
                cx.notify();
            });
        });

        wait_until(cx, |cx| {
            cx.update(|_, app| {
                term.read(app).terminal().is_some_and(|t| {
                    t.shared
                        .inband_queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .is_empty()
                })
            })
        });

        cx.update(|_, app| match term.read(app).inband_phase() {
            InbandPhase::Transferring(t) => assert!(t.ask.is_none(), "FileDone must clear Ask"),
            other => panic!("expected Transferring, got {other:?}"),
        });
        assert_eq!(
            jh.join().expect("sink thread"),
            nekoterm_core::inband::SinkOpen::Skip
        );
    }

    #[gpui::test]
    fn manual_picker_to_offered_clears_path_entry(cx: &mut TestAppContext) {
        let (term, _byte, _tx, cx) = rig(cx);

        cx.update(|window, app| {
            term.update(app, |v, cx| {
                v.open_inband_picker(Direction::Upload, cx).expect("picker");
                v.open_inband_path_entry(PathEntryTarget::SendFiles, window, cx);
                assert!(v.inband.path_entry.is_some());

                v.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 50,
                        event: TransferEvent::Offered(nekoterm_core::inband::Offer {
                            direction: Direction::Download,
                            protocol: Protocol::Zmodem,
                            files: vec![],
                            source: nekoterm_core::inband::OfferSource::Detected,
                        }),
                    },
                    cx,
                );
                assert!(v.inband.path_entry.is_none());
                assert!(matches!(v.inband_phase(), InbandPhase::Offered(o) if o.id == 50));
            });
        });
    }

    #[gpui::test]
    fn apply_disabling_inband_declines_offer_clears_path_entry_and_restores_focus(
        cx: &mut TestAppContext,
    ) {
        let (term, _byte, _tx, cx) = rig(cx);

        cx.update(|window, app| {
            let term_focus = term.read(app).focus_handle(app);
            window.focus(&term_focus);
        });
        redraw(cx);

        cx.update(|window, app| {
            term.update(app, |v, cx| {
                v.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 61,
                        event: TransferEvent::Offered(nekoterm_core::inband::Offer {
                            direction: Direction::Download,
                            protocol: Protocol::Zmodem,
                            files: vec![],
                            source: nekoterm_core::inband::OfferSource::Detected,
                        }),
                    },
                    cx,
                );
                v.open_inband_path_entry(PathEntryTarget::ReceiveFolder, window, cx);
                assert!(v.inband.path_entry.is_some());
                assert!(v.inband_field_has_focus(window, cx));

                let disabled = TermSettings {
                    inband_transfers: false,
                    ..TermSettings::default()
                };
                v.apply(&disabled, Arc::new(Theme::default()), window, cx);

                assert_eq!(v.inband_phase(), &InbandPhase::Idle);
                assert!(v.inband.path_entry.is_none());
                assert!(v.focus_handle(cx).is_focused(window));
            });
        });
    }

    #[gpui::test]
    fn restart_cancels_active_transfer_and_preserves_default_dir(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let custom_dir = dir.path().to_path_buf();
        let launch = crate::view::LocalLaunch {
            spec: Arc::new(|cols, rows| nekoterm_core::SpawnSpec {
                exec: "/bin/sh".into(),
                args: vec!["-c".into(), "read x".into()],
                cwd: None,
                env: vec![("PATH".into(), "/usr/bin:/bin".into())],
                cols,
                rows,
            }),
            post_input: None,
            shell_kind: None,
        };
        let term = cx.update(|cx| {
            cx.new(|cx| {
                TerminalView::new_launch(
                    TermSettings::default(),
                    Arc::new(Theme::default()),
                    "restart-test".into(),
                    launch,
                    None,
                    80,
                    24,
                    cx,
                )
            })
        });
        let t2 = term.clone();
        let (_, cx) = cx.add_window_view(move |_, _| Host { term: t2 });
        redraw(cx);

        let existing = dir.path().join("dup.txt");
        std::fs::write(&existing, b"old").expect("write");
        let (ask_tx, ask_rx) = std::sync::mpsc::channel();
        let mut sink = DirSink::new(dir.path(), nekoterm_core::inband::Collision::Ask).on_ask(
            move |req| {
                let _ = ask_tx.send(req);
            },
            DEFAULT_ASK_TIMEOUT,
        );
        let jh = std::thread::spawn(move || {
            let meta = nekoterm_core::inband::FileMeta::file("dup.txt", Some(4));
            sink.open(&meta).expect("open")
        });
        let req = ask_rx.recv().expect("ask request");

        let gen_before = cx.update(|_, app| {
            term.update(app, |v, cx| {
                v.inband.state.set_dest_dir(custom_dir.clone());
                let ctl = v.inband_control().expect("control");
                let id = ctl
                    .start(
                        Protocol::Ymodem { g: false },
                        Role::Receive(Box::new(nekoterm_core::inband::MemSink::new())),
                    )
                    .expect("start");
                v.inband.state.start_manual(
                    id,
                    Direction::Download,
                    Protocol::Ymodem { g: false },
                    Some(custom_dir.clone()),
                );
                v.terminal().expect("terminal").shared.push_inband_ask(req);
                let g = v.inband.picker_gen;
                v.restart(cx);
                g
            })
        });

        assert_eq!(
            jh.join().expect("sink thread"),
            nekoterm_core::inband::SinkOpen::Skip
        );
        cx.update(|_, app| {
            let v = term.read(app);
            assert_eq!(v.inband_phase(), &InbandPhase::Idle);
            assert_eq!(v.inband.state.default_dir.as_ref(), Some(&custom_dir));
            assert!(v.inband.path_entry.is_none());
            assert!(v.inband.done_timer.is_none());
            assert!(v.inband.picker_task.is_none());
            assert!(v.inband.picker_gen > gen_before);
        });
    }

    /// Esc puts a transfer result away while one is showing; with none showing it reaches the
    /// shell as it always did.
    #[gpui::test]
    fn escape_dismisses_a_result_banner_and_otherwise_reaches_the_shell(cx: &mut TestAppContext) {
        let (term, byte, _tx, cx) = rig(cx);
        cx.update(|window, app| {
            crate::ui::focus::KeyboardGate::set(window, app, crate::ui::focus::Layer::Terminal);
            let h = term.read(app).focus_handle(app);
            window.focus(&h);
        });
        redraw(cx);

        cx.update(|window, app| {
            window.dispatch_keystroke(Keystroke::parse("escape").expect("esc"), app);
        });
        wait_until(cx, |_| byte.written_snapshot().contains(&0x1b));
        let _ = byte.take_written();

        cx.update(|_, app| {
            term.update(app, |v, cx| {
                v.inband.state.phase =
                    InbandPhase::Done(DoneState::new(DoneTone::Error, "Transfer failed: x".into()));
                cx.notify();
            });
        });
        redraw(cx);
        cx.update(|window, app| {
            window.dispatch_keystroke(Keystroke::parse("escape").expect("esc"), app);
        });
        redraw(cx);
        cx.update(|_, app| {
            let v = term.read(app);
            assert_eq!(v.inband_phase(), &InbandPhase::Idle);
            assert!(!v.inband_needs_you());
        });
        assert!(
            !byte.written_snapshot().contains(&0x1b),
            "the Esc that dismissed the banner must not reach the shell"
        );
    }

    /// Audit 5 F5: a failed result is not put away by the 8 s timer; it marks the pane until the
    /// user dismisses it. A cancelled one still goes by itself.
    #[gpui::test]
    fn a_failed_result_stays_until_dismissed(cx: &mut TestAppContext) {
        let (term, _byte, _tx, cx) = rig(cx);

        cx.update(|_, app| {
            term.update(app, |v, cx| {
                v.inband.state.start_manual(
                    1,
                    Direction::Upload,
                    Protocol::Ymodem { g: false },
                    None,
                );
                v.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 1,
                        event: TransferEvent::Failed(nekoterm_core::inband::FailReason::Stalled),
                    },
                    cx,
                );
                assert!(matches!(v.inband_phase(), InbandPhase::Done(_)));
                assert!(
                    v.inband.done_timer.is_none(),
                    "no auto-dismiss for a failure"
                );
                assert!(v.inband_needs_you());
                assert_eq!(
                    v.inband_outcome(),
                    Some(nekoterm_store::TransferStatus::Failed)
                );
                v.dismiss_inband_done(cx);
                assert!(!v.inband_needs_you());
                assert_eq!(v.inband_outcome(), None);
            });
        });
    }

    #[gpui::test]
    fn done_to_offered_clears_done_timer(cx: &mut TestAppContext) {
        let (term, _byte, _tx, cx) = rig(cx);

        cx.update(|_, app| {
            term.update(app, |v, cx| {
                v.inband.state.start_manual(
                    1,
                    Direction::Upload,
                    Protocol::Ymodem { g: false },
                    None,
                );
                v.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 1,
                        event: TransferEvent::Cancelled { by_user: false },
                    },
                    cx,
                );
                assert!(matches!(v.inband_phase(), InbandPhase::Done(_)));
                assert!(v.inband.done_timer.is_some());

                v.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 2,
                        event: TransferEvent::Offered(nekoterm_core::inband::Offer {
                            direction: Direction::Download,
                            protocol: Protocol::Zmodem,
                            files: vec![],
                            source: nekoterm_core::inband::OfferSource::Detected,
                        }),
                    },
                    cx,
                );
                assert!(matches!(v.inband_phase(), InbandPhase::Offered(o) if o.id == 2));
                assert!(v.inband.done_timer.is_none());
            });
        });
    }

    #[gpui::test]
    fn tab_inside_inband_path_field_keeps_focus_and_banner_swallows_middle_click_and_scroll(
        cx: &mut TestAppContext,
    ) {
        struct TwoFocusHost {
            term: Entity<TerminalView>,
            other: gpui::FocusHandle,
        }
        impl Render for TwoFocusHost {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(div().flex_1().child(self.term.clone()))
                    .child(
                        div()
                            .id("other-focus")
                            .h(px(20.0))
                            .track_focus(&self.other.clone().tab_stop(true)),
                    )
            }
        }

        let byte = MockByte::new();
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        let connected = crate::streams::adapter::connected(
            Box::new(WrapByte(byte.clone())),
            rx,
            crate::streams::adapter::Flavour::Local,
        )
        .expect("connected");
        let term = cx.update(|cx| {
            cx.new(|cx| {
                TerminalView::from_connected_with(
                    TermSettings::default(),
                    Arc::new(Theme::default()),
                    "tab-focus-test".into(),
                    connected,
                    None,
                    80,
                    24,
                    cx,
                )
            })
        });
        let t2 = term.clone();
        let (_, cx) = cx.add_window_view(move |_, cx| TwoFocusHost {
            term: t2,
            other: cx.focus_handle().tab_stop(true),
        });
        cx.simulate_resize(size(px(900.0), px(500.0)));
        redraw(cx);

        // Enable X10/normal mouse reporting + application cursor so any un-swallowed click/scroll
        // would write bytes to `byte`.
        tx.try_send(CoreEvent::Data(Bytes::from_static(
            b"\x1b[?1000h\x1b[?1h**\x18B00000000000000\r\n",
        )))
        .expect("send offer");
        wait_until(cx, |cx| cx.debug_bounds("inband-receive").is_some());

        cx.update(|window, app| {
            let h = term.read(app).focus_handle(app);
            window.focus(&h);
            term.update(app, |v, cx| {
                v.open_inband_path_entry(PathEntryTarget::ReceiveFolder, window, cx);
                assert!(v.inband_field_has_focus(window, cx));
            });
        });
        redraw(cx);

        cx.update(|window, app| {
            window.dispatch_keystroke(Keystroke::parse("tab").expect("tab"), app);
            assert!(
                term.read(app).inband_field_has_focus(window, app),
                "Tab must keep focus inside InbandPathField"
            );
            window.dispatch_keystroke(Keystroke::parse("shift-tab").expect("shift-tab"), app);
            assert!(
                term.read(app).inband_field_has_focus(window, app),
                "Shift+Tab must keep focus inside InbandPathField"
            );
        });

        let _ = byte.take_written();
        let banner_bounds = cx.debug_bounds("inband-banner").expect("inband-banner");
        let center = point(
            banner_bounds.origin.x + banner_bounds.size.width * 0.5,
            banner_bounds.origin.y + px(8.0),
        );
        cx.simulate_mouse_down(center, MouseButton::Middle, Modifiers::none());
        cx.simulate_mouse_up(center, MouseButton::Middle, Modifiers::none());
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: center,
            delta: gpui::ScrollDelta::Lines(point(0.0, 3.0)),
            modifiers: Modifiers::none(),
            touch_phase: gpui::TouchPhase::Moved,
        });
        redraw(cx);
        assert!(
            byte.written_snapshot().is_empty(),
            "middle-click/scroll on inband-banner leaked to session: {:?}",
            byte.written_snapshot()
        );
    }

    #[gpui::test]
    fn manual_picker_gates_typing_and_escape_closes_picker(cx: &mut TestAppContext) {
        let (term, byte, _tx, cx) = rig(cx);

        cx.update(|window, app| {
            let h = term.read(app).focus_handle(app);
            window.focus(&h);
            term.update(app, |v, cx| {
                v.open_inband_picker(Direction::Download, cx)
                    .expect("open picker");
            });
        });
        redraw(cx);
        let _ = byte.take_written();

        cx.simulate_keystrokes("abc");
        redraw(cx);
        assert!(
            byte.written_snapshot().is_empty(),
            "typing during ManualPicker must be gated: {:?}",
            byte.written_snapshot()
        );

        cx.update(|window, app| {
            window.dispatch_keystroke(Keystroke::parse("escape").expect("esc"), app);
        });
        redraw(cx);

        cx.update(|_, app| {
            assert_eq!(term.read(app).inband_phase(), &InbandPhase::Idle);
        });
        assert!(byte.written_snapshot().is_empty());

        cx.simulate_keystrokes("ok");
        redraw(cx);
        assert!(
            String::from_utf8_lossy(&byte.written_snapshot()).contains("ok"),
            "typing should work after Esc closes picker"
        );
    }

    #[gpui::test]
    fn tmux_control_mode_blocks_user_input_and_manual_inband_but_allows_gateway_send(
        cx: &mut TestAppContext,
    ) {
        let (term, byte, tx, cx) = rig(cx);

        cx.update(|window, app| {
            let h = term.read(app).focus_handle(app);
            window.focus(&h);
        });
        redraw(cx);
        let _ = byte.take_written();

        // Enter tmux control mode (Ask mode by default) via `\x1bP1000p`.
        tx.try_send(CoreEvent::Data(Bytes::from_static(
            b"\x1bP1000p%begin 1 1 0\n%end 1 1 0\n",
        )))
        .expect("send dcs");
        wait_until(cx, |cx| {
            cx.update(|_, app| term.read(app).tmux_blocks_input())
        });

        // User typing, paste, broadcast receive_typed, quick-command run_text, and manual in-band
        // must all be blocked so raw input never corrupts tmux control-mode stdin.
        cx.simulate_keystrokes("abc");
        cx.update(|window, app| {
            window.dispatch_keystroke(Keystroke::parse("enter").expect("enter"), app);
        });
        redraw(cx);
        cx.update(|_, app| {
            term.update(app, |v, cx| {
                assert!(!v.paste_text("pasted", cx));
                v.receive_typed(
                    &crate::view::Typed::Text {
                        text: "broadcast".into(),
                        hidden: false,
                    },
                    cx,
                );
                v.run_text("quick", true, cx);
                assert!(
                    v.open_inband_picker(Direction::Download, cx).is_err(),
                    "manual in-band picker must be rejected while tmux owns the gateway"
                );
            });
        });
        redraw(cx);
        assert!(
            byte.written_snapshot().is_empty(),
            "no user input or manual in-band bytes may leak into tmux gateway stdin: {:?}",
            byte.written_snapshot()
        );

        // `TerminalView::send` must stay open so `Root::write_tmux_gateway` can write commands.
        cx.update(|_, app| {
            term.read(app).send(b"detach-client\n");
        });
        assert_eq!(byte.written_snapshot(), b"detach-client\n");
    }
}
