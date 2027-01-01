//! The flight recorder's model: one bounded, in-memory timeline per pane of what happened there
//! (commands, file operations, connections, notes).
//!
//! Nothing here is written anywhere: there is no `Serialize`, and the only text that leaves is
//! what [`SessionFlightLog::markdown`] and [`SessionFlightLog::runbook`] give to an export the
//! user asked for. All text is cleaned ([`clean`]: control and hidden characters removed, secrets
//! scrubbed) when it is stored. The one exception is what an undo needs to run (paths and the
//! earlier bytes of a file): it is never shown, and its `Debug` prints no content.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use nekoterm_core::ssh::sftp::{FileType, RemotePath};
use zeroize::Zeroizing;

use crate::route_identity::RouteIdentity;
use crate::ui::panes::PaneId;

/// Events kept per pane; the oldest goes first.
pub const MAX_EVENTS: usize = 500;
/// Bytes of one command's output that are kept.
pub const MAX_EXCERPT_BYTES: usize = 4096;
/// Lines of one command's output that are kept.
pub const MAX_EXCERPT_LINES: usize = 64;
/// Bytes and lines read from the screen before scrubbing (more than is kept, so a cut cannot
/// split a secret into a part the scrubber does not know).
pub const CAPTURE_BYTES: usize = 16 * 1024;
pub const CAPTURE_LINES: usize = 128;
/// Characters of a command.
pub const MAX_COMMAND_CHARS: usize = 512;
/// Characters of a note, a path or a summary.
pub const MAX_NOTE_CHARS: usize = 512;
/// Undo snapshots kept per pane.
pub const MAX_UNDO_SNAPSHOTS: usize = 16;
/// Largest earlier file content kept for one undo.
pub const MAX_UNDO_FILE_BYTES: usize = 256 * 1024;
/// File operations kept per pane, so that file work never pushes out the rest of the timeline.
pub const MAX_FILE_EVENTS: usize = 200;
/// Server addresses remembered per pane for a Private tab's export.
const MAX_PEERS: usize = 16;
/// Shortest first DNS label a Private tab's export replaces on its own.
const MIN_LABEL: usize = 3;
/// All earlier file contents kept per pane.
pub const MAX_UNDO_TOTAL_BYTES: usize = 2 * 1024 * 1024;

/// What a hidden command is stored and exported as.
pub const HIDDEN_COMMAND: &str = "[hidden input]";

/// The log of one pane. The pane owns it (it moves with the pane between windows and is dropped
/// with it); the panel holds only a `Weak`.
pub type FlightHandle = Rc<RefCell<SessionFlightLog>>;

/// Clean text before it is stored: no escape sequences, control or direction characters, secrets
/// replaced, at most `max_chars` characters.
pub fn clean(text: &str, max_chars: usize) -> String {
    let plain = nekoterm_core::stream::text::strip_ansi_and_sanitize(text);
    let scrubbed = nekoterm_core::ai::scrub_secrets(&plain, None);
    match scrubbed.char_indices().nth(max_chars) {
        Some((cut, _)) => scrubbed[..cut].to_string(),
        None => scrubbed,
    }
}

/// Clean an output excerpt; `true` when part of it was left out.
fn excerpt(text: &str) -> (String, bool) {
    let mut out = clean(text, usize::MAX);
    let mut cut = false;
    if let Some((at, _)) = out.match_indices('\n').nth(MAX_EXCERPT_LINES - 1) {
        out.truncate(at);
        cut = true;
    }
    if out.len() > MAX_EXCERPT_BYTES {
        let mut at = MAX_EXCERPT_BYTES;
        while !out.is_char_boundary(at) {
            at -= 1;
        }
        out.truncate(at);
        cut = true;
    }
    (out, cut)
}

/// A shell-integration mark as the terminal captured it. `command` and `output` are `None` when
/// input is hidden: the screen is not read then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlightMark {
    Started {
        seq: u64,
        command: Option<String>,
        hidden: bool,
    },
    Finished {
        seq: u64,
        exit: Option<i32>,
        duration_ms: Option<u64>,
        output: Option<String>,
        truncated: bool,
        hidden: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandEvent {
    /// The terminal session and the command's number in it (for "Jump to scrollback").
    pub token: u64,
    pub seq: u64,
    pub command: String,
    /// The stored command is exactly what was typed: nothing removed, replaced or cut.
    pub exact: bool,
    pub exit: Option<i32>,
    pub duration_ms: Option<u64>,
    pub output: Option<String>,
    pub truncated: bool,
    pub hidden: bool,
    pub running: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileOp {
    Upload,
    Download,
    InlineEdit,
    ExternalEdit,
    Rename,
    Delete,
    Undo,
}

impl FileOp {
    pub fn label(self) -> &'static str {
        match self {
            FileOp::Upload => "Upload",
            FileOp::Download => "Download",
            FileOp::InlineEdit => "Edit",
            FileOp::ExternalEdit => "External edit",
            FileOp::Rename => "Rename",
            FileOp::Delete => "Delete",
            FileOp::Undo => "Undo",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEvent {
    pub op: FileOp,
    pub path: String,
    pub target: Option<String>,
    pub bytes: Option<u64>,
    pub error: Option<String>,
    /// Why nothing (or not everything) was transferred; not a failure.
    pub skipped: Option<String>,
    /// How many were skipped when others were not; 0 when all were, or none.
    pub skipped_some: u64,
    /// The transfer batch this entry sums up: a later record of it replaces this one.
    pub batch: Option<(u64, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEventKind {
    Connected,
    Disconnected,
    Reconnected,
    ForwardAdded,
    ForwardRemoved,
    AiCommand,
    McpAction,
    McpFailed,
}

impl SessionEventKind {
    pub fn label(self) -> &'static str {
        match self {
            SessionEventKind::Connected => "Connected",
            SessionEventKind::Disconnected => "Disconnected",
            SessionEventKind::Reconnected => "Reconnected",
            SessionEventKind::ForwardAdded => "Port forward added",
            SessionEventKind::ForwardRemoved => "Port forward removed",
            SessionEventKind::AiCommand => "AI command",
            SessionEventKind::McpAction => "MCP action",
            SessionEventKind::McpFailed => "MCP action failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventKind {
    Command(CommandEvent),
    File(FileEvent),
    Session {
        what: SessionEventKind,
        detail: String,
    },
    Note {
        text: String,
        /// The last command before the note (token, number), to jump to.
        after: Option<(u64, u64)>,
    },
}

/// Which connection an operation was made on. An undo runs only over the same one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionStamp {
    pub route: RouteIdentity,
    /// `user@host:port` as the server accepted it.
    pub connection: String,
}

impl ConnectionStamp {
    pub fn same_as(&self, other: &ConnectionStamp) -> bool {
        self.connection == other.connection && self.route.same_machine(&other.route)
    }
}

/// What a renamed item looked like right after the rename; an undo moves only that item back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ItemStamp {
    pub kind: FileType,
    pub size: Option<u64>,
    pub mtime: Option<u32>,
}

/// The earlier content of an edited file.
#[derive(Clone)]
pub struct UndoBytes(pub Arc<Zeroizing<Vec<u8>>>);

impl PartialEq for UndoBytes {
    fn eq(&self, other: &UndoBytes) -> bool {
        self.0.as_slice() == other.0.as_slice()
    }
}
impl Eq for UndoBytes {}

impl std::fmt::Debug for UndoBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UndoBytes({} bytes)", self.0.len())
    }
}

#[derive(Clone)]
pub enum UndoHook {
    Rename {
        from: RemotePath,
        to: RemotePath,
        /// Filled in by the rename itself; empty means there is nothing safe to undo.
        item: Arc<OnceLock<ItemStamp>>,
    },
    Edit {
        path: RemotePath,
        prior: UndoBytes,
        post_sha256: [u8; 32],
        post_size: u64,
    },
}

#[derive(Clone)]
pub struct UndoRecord {
    pub stamp: ConnectionStamp,
    pub hook: UndoHook,
}

impl UndoRecord {
    fn bytes(&self) -> usize {
        match &self.hook {
            UndoHook::Rename { .. } => 0,
            UndoHook::Edit { prior, .. } => prior.0.len(),
        }
    }
}

impl std::fmt::Debug for UndoRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.hook {
            UndoHook::Rename { .. } => f.write_str("UndoRecord(rename)"),
            UndoHook::Edit { prior, .. } => write!(f, "UndoRecord(edit, {prior:?})"),
        }
    }
}

/// A file operation as the Files view reports it (raw names; cleaned when stored).
#[derive(Clone, Debug)]
pub struct FileRecord {
    pub op: FileOp,
    pub path: String,
    pub target: Option<String>,
    pub bytes: Option<u64>,
    pub error: Option<String>,
    pub skipped: Option<String>,
    pub skipped_some: u64,
    pub batch: Option<(u64, u64)>,
    /// The terminal a docked browser showed when the operation started.
    pub owner: Option<PaneId>,
    pub undo: Option<UndoRecord>,
}

impl FileRecord {
    pub fn new(op: FileOp, path: impl Into<String>) -> FileRecord {
        FileRecord {
            op,
            path: path.into(),
            target: None,
            bytes: None,
            error: None,
            skipped: None,
            skipped_some: 0,
            batch: None,
            owner: None,
            undo: None,
        }
    }
}

/// Whether an event can be undone.
#[derive(Debug)]
enum Undo {
    None,
    Ready(Box<UndoRecord>),
    Running(Box<UndoRecord>),
    Done,
    /// The snapshot was let go to stay within the limits.
    Dropped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UndoStatus {
    None,
    Ready,
    Running,
    Done,
    Dropped,
}

#[derive(Debug)]
pub struct Event {
    pub id: u64,
    /// Wall clock, milliseconds since 1970, UTC.
    pub at_ms: u64,
    pub kind: EventKind,
    undo: Undo,
}

impl Event {
    pub fn failed(&self) -> bool {
        match &self.kind {
            EventKind::Command(c) => c.exit.is_some_and(|e| e != 0),
            EventKind::File(f) => f.error.is_some(),
            EventKind::Session { what, .. } => matches!(
                what,
                SessionEventKind::Disconnected | SessionEventKind::McpFailed
            ),
            EventKind::Note { .. } => false,
        }
    }

    pub fn undo_status(&self) -> UndoStatus {
        match self.undo {
            Undo::None => UndoStatus::None,
            Undo::Ready(_) => UndoStatus::Ready,
            Undo::Running(_) => UndoStatus::Running,
            Undo::Done => UndoStatus::Done,
            Undo::Dropped => UndoStatus::Dropped,
        }
    }

    /// May be saved as (part of) a Quick Command: a finished, successful command that was typed
    /// in the open and is stored exactly.
    pub fn runbook_eligible(&self) -> bool {
        matches!(&self.kind, EventKind::Command(c)
            if !c.hidden && c.exact && !c.running && c.exit == Some(0) && !c.command.trim().is_empty())
    }

    /// One line for the list.
    pub fn summary(&self) -> String {
        match &self.kind {
            EventKind::Command(c) => {
                if c.command.is_empty() {
                    "(command not captured)".into()
                } else {
                    c.command.replace('\n', " ")
                }
            }
            EventKind::File(f) => {
                let mut line = match &f.target {
                    Some(t) => format!("{} {} \u{2192} {t}", f.op.label(), f.path),
                    None => format!("{} {}", f.op.label(), f.path),
                };
                if f.skipped_some > 0 {
                    line.push_str(&format!(" ({} skipped)", f.skipped_some));
                } else if f.skipped.is_some() {
                    line.push_str(" (skipped)");
                }
                line
            }
            EventKind::Session { what, detail } => {
                if detail.is_empty() {
                    what.label().into()
                } else {
                    format!("{}: {}", what.label(), detail.replace('\n', " "))
                }
            }
            EventKind::Note { text, .. } => text.replace('\n', " "),
        }
    }

    /// The detail pane's text.
    pub fn detail(&self) -> String {
        let mut out = String::new();
        match &self.kind {
            EventKind::Command(c) => {
                out.push_str(&c.command);
                out.push('\n');
                if c.running {
                    out.push_str("Running\n");
                }
                if let Some(e) = c.exit {
                    out.push_str(&format!("Exit status {e}\n"));
                }
                if let Some(d) = c.duration_ms {
                    out.push_str(&format!("Took {}\n", duration_text(d)));
                }
                if let Some(o) = &c.output {
                    out.push('\n');
                    out.push_str(o);
                    if c.truncated {
                        out.push_str("\n(output cut)");
                    }
                }
            }
            EventKind::File(f) => {
                out.push_str(f.op.label());
                out.push('\n');
                out.push_str(&f.path);
                if let Some(t) = &f.target {
                    out.push_str("\nto ");
                    out.push_str(t);
                }
                if let Some(b) = f.bytes {
                    out.push_str(&format!("\n{b} bytes"));
                }
                if let Some(s) = &f.skipped {
                    out.push_str("\nSkipped: ");
                    out.push_str(s);
                }
                if let Some(e) = &f.error {
                    out.push_str("\nFailed: ");
                    out.push_str(e);
                }
            }
            EventKind::Session { what, detail } => {
                out.push_str(what.label());
                if !detail.is_empty() {
                    out.push('\n');
                    out.push_str(detail);
                }
            }
            EventKind::Note { text, .. } => out.push_str(text),
        }
        out
    }

    /// The command to jump to in the scrollback, if this event has one.
    pub fn jump_target(&self) -> Option<(u64, u64)> {
        match &self.kind {
            EventKind::Command(c) => Some((c.token, c.seq)),
            EventKind::Note { after, .. } => *after,
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KindFilter {
    #[default]
    All,
    Commands,
    Files,
    Events,
    Notes,
}

impl KindFilter {
    pub const ALL: [KindFilter; 5] = [
        KindFilter::All,
        KindFilter::Commands,
        KindFilter::Files,
        KindFilter::Events,
        KindFilter::Notes,
    ];

    pub fn label(self) -> &'static str {
        match self {
            KindFilter::All => "All",
            KindFilter::Commands => "Commands",
            KindFilter::Files => "Files",
            KindFilter::Events => "Events",
            KindFilter::Notes => "Notes",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub kind: KindFilter,
    pub failed_only: bool,
    pub query: String,
}

impl Filter {
    pub fn matches(&self, e: &Event) -> bool {
        let kind = match self.kind {
            KindFilter::All => true,
            KindFilter::Commands => matches!(e.kind, EventKind::Command(_)),
            KindFilter::Files => matches!(e.kind, EventKind::File(_)),
            KindFilter::Events => matches!(e.kind, EventKind::Session { .. }),
            KindFilter::Notes => matches!(e.kind, EventKind::Note { .. }),
        };
        let query = self.query.trim().to_lowercase();
        kind && (!self.failed_only || e.failed())
            && (query.is_empty() || e.detail().to_lowercase().contains(&query))
    }
}

/// What an export leaves out and how it names the session.
#[derive(Clone, Debug, Default)]
pub struct ExportContext {
    pub label: String,
    pub private: bool,
    /// Host names and addresses a Private tab's export leaves out.
    pub hosts: Vec<String>,
}

impl ExportContext {
    /// `text` as this export may show it.
    pub fn redact(&self, text: &str) -> String {
        if !self.private {
            return text.to_string();
        }
        let mut hosts: Vec<&String> = self.hosts.iter().filter(|h| !h.is_empty()).collect();
        hosts.sort_by_key(|h| std::cmp::Reverse(h.len()));
        let mut out = text.to_string();
        for h in &hosts {
            replace_host(&mut out, h, false);
        }
        // "db7.corp.example" is also written "db7": the first label of a name, as a whole word.
        for h in &hosts {
            if h.parse::<std::net::IpAddr>().is_ok() || h.contains(['@', ':', ' ']) {
                continue;
            }
            if let Some((label, _)) = h.split_once('.')
                && label.len() >= MIN_LABEL
            {
                replace_host(&mut out, label, true);
            }
        }
        out
    }
}

/// Replace `needle` in `out`, ignoring ASCII case. `word`: only where it is not part of a longer
/// name.
fn replace_host(out: &mut String, needle: &str, word: bool) {
    let needle = needle.to_ascii_lowercase();
    let part = |c: char| c.is_alphanumeric() || c == '-';
    // ASCII lower case keeps byte positions.
    let mut at = 0;
    while let Some(found) = out.to_ascii_lowercase()[at..].find(&needle) {
        let start = at + found;
        let end = start + needle.len();
        if word && (out[..start].ends_with(part) || out[end..].starts_with(part)) {
            at = end;
            continue;
        }
        out.replace_range(start..end, "[host]");
        at = start + "[host]".len();
    }
}

#[derive(Default)]
pub struct SessionFlightLog {
    events: VecDeque<Event>,
    next_id: u64,
    /// Whether the session is up, as last reported; `None` before the first report.
    link: Option<bool>,
    /// Undos under way and what they undo: their outcome is recorded even if the event goes.
    running: Vec<(u64, String)>,
    /// Whether the shell ever sent a shell integration mark.
    marked: bool,
    /// Addresses the server answered on, for a Private tab's export to leave out.
    peers: Vec<String>,
}

impl std::fmt::Debug for SessionFlightLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionFlightLog")
            .field("events", &self.events.len())
            .finish()
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `HH:MM:SS.mmm` in UTC.
pub fn time_text(at_ms: u64) -> String {
    let s = at_ms / 1000;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        (s / 3600) % 24,
        (s / 60) % 60,
        s % 60,
        at_ms % 1000
    )
}

fn date_time_text(at_ms: u64) -> String {
    let secs = i64::try_from(at_ms / 1000).unwrap_or(0);
    let (y, m, d) = crate::import_export::civil_from_unix(secs);
    format!("{y:04}-{m:02}-{d:02} {} UTC", time_text(at_ms))
}

pub fn duration_text(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m {:02}s", ms / 60_000, (ms / 1000) % 60)
    }
}

/// A fenced block no content can close early.
fn fenced(out: &mut String, text: &str) {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    out.push_str(&fence);
    out.push_str("text\n");
    out.push_str(text);
    out.push('\n');
    out.push_str(&fence);
    out.push_str("\n\n");
}

impl SessionFlightLog {
    pub fn events(&self) -> impl DoubleEndedIterator<Item = &Event> + ExactSizeIterator {
        self.events.iter()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn event(&self, id: u64) -> Option<&Event> {
        self.events.iter().find(|e| e.id == id)
    }

    fn event_mut(&mut self, id: u64) -> Option<&mut Event> {
        self.events.iter_mut().find(|e| e.id == id)
    }

    /// Forget everything, the undo snapshots with it. Numbers are not used again.
    pub fn clear(&mut self) {
        self.events.clear();
    }

    pub fn has_marks(&self) -> bool {
        self.marked
    }

    pub fn peers(&self) -> &[String] {
        &self.peers
    }

    pub fn note_peer(&mut self, address: String) {
        if !self.peers.contains(&address) {
            if self.peers.len() >= MAX_PEERS {
                self.peers.remove(0);
            }
            self.peers.push(address);
        }
    }

    /// Let the oldest file operation go, one without a waiting undo if there is one.
    fn evict_file(&mut self) -> bool {
        let file = |e: &Event| matches!(e.kind, EventKind::File(_));
        let at = self
            .events
            .iter()
            .position(|e| file(e) && !matches!(e.undo, Undo::Ready(_) | Undo::Running(_)))
            .or_else(|| self.events.iter().position(file));
        at.and_then(|i| self.events.remove(i)).is_some()
    }

    fn push(&mut self, at_ms: u64, kind: EventKind) -> u64 {
        let file = matches!(kind, EventKind::File(_));
        if file
            && self
                .events
                .iter()
                .filter(|e| matches!(e.kind, EventKind::File(_)))
                .count()
                >= MAX_FILE_EVENTS
        {
            self.evict_file();
        }
        while self.events.len() >= MAX_EVENTS {
            // A file operation makes room among its own kind first.
            if !(file && self.evict_file()) {
                self.events.pop_front();
            }
        }
        self.next_id += 1;
        self.events.push_back(Event {
            id: self.next_id,
            at_ms,
            kind,
            undo: Undo::None,
        });
        self.next_id
    }

    /// Bytes held for undo now (counted from the events, so an evicted event holds none).
    pub fn undo_bytes(&self) -> usize {
        self.events
            .iter()
            .map(|e| match &e.undo {
                Undo::Ready(r) | Undo::Running(r) => r.bytes(),
                _ => 0,
            })
            .sum()
    }

    fn undo_count(&self) -> usize {
        self.events
            .iter()
            .filter(|e| matches!(e.undo, Undo::Ready(_) | Undo::Running(_)))
            .count()
    }

    /// Give event `id` an undo, letting the oldest waiting ones go to stay within the limits.
    fn attach_undo(&mut self, id: u64, record: UndoRecord) {
        let size = record.bytes();
        let fits = size <= MAX_UNDO_FILE_BYTES;
        while fits
            && (self.undo_count() >= MAX_UNDO_SNAPSHOTS
                || self.undo_bytes() + size > MAX_UNDO_TOTAL_BYTES)
        {
            let Some(oldest) = self
                .events
                .iter_mut()
                .find(|e| matches!(e.undo, Undo::Ready(_)))
            else {
                break;
            };
            oldest.undo = Undo::Dropped;
        }
        let room = fits
            && self.undo_count() < MAX_UNDO_SNAPSHOTS
            && self.undo_bytes() + size <= MAX_UNDO_TOTAL_BYTES;
        if let Some(e) = self.event_mut(id) {
            e.undo = if room {
                Undo::Ready(Box::new(record))
            } else {
                Undo::Dropped
            };
        }
    }

    /// Start the undo of event `id`: its record, once. `None` while one runs or after it worked.
    pub fn begin_undo(&mut self, id: u64) -> Option<UndoRecord> {
        let e = self.event_mut(id)?;
        match std::mem::replace(&mut e.undo, Undo::None) {
            Undo::Ready(r) => {
                let record = (*r).clone();
                e.undo = Undo::Running(r);
                let described = e.summary();
                self.running.push((id, described));
                Some(record)
            }
            other => {
                e.undo = other;
                None
            }
        }
    }

    /// The record of an undo that could start, without starting it.
    pub fn undo_record(&self, id: u64) -> Option<&UndoRecord> {
        match &self.event(id)?.undo {
            Undo::Ready(r) => Some(r),
            _ => None,
        }
    }

    /// The undo of `id` ended. A failed one keeps its snapshot; a done one frees it. Either way
    /// it is added to the timeline, even when the event it undid is gone by now.
    pub fn finish_undo(&mut self, id: u64, result: Result<(), String>, at_ms: u64) {
        let Some(at) = self.running.iter().position(|(i, _)| *i == id) else {
            return;
        };
        let (_, described) = self.running.remove(at);
        let mut entry = FileEvent {
            op: FileOp::Undo,
            path: clean(&described, MAX_NOTE_CHARS),
            target: None,
            bytes: None,
            error: result.as_ref().err().map(|why| clean(why, MAX_NOTE_CHARS)),
            skipped: None,
            skipped_some: 0,
            batch: None,
        };
        if let Some(e) = self.event_mut(id) {
            match std::mem::replace(&mut e.undo, Undo::None) {
                Undo::Running(r) => {
                    e.undo = if result.is_ok() {
                        Undo::Done
                    } else {
                        Undo::Ready(r)
                    };
                }
                other => e.undo = other,
            }
        }
        entry.error = entry.error.filter(|e| !e.is_empty());
        self.push(at_ms, EventKind::File(entry));
    }

    pub fn apply_mark(&mut self, token: u64, mark: FlightMark, at_ms: u64) {
        self.marked = true;
        match mark {
            FlightMark::Started {
                seq,
                command,
                hidden,
            } => {
                // A finish that never arrived: that command is not running any more.
                self.end_running(token);
                let raw = command.filter(|_| !hidden).unwrap_or_default();
                let command = if hidden {
                    HIDDEN_COMMAND.to_string()
                } else {
                    clean(&raw, MAX_COMMAND_CHARS)
                };
                let exact = !hidden && command == raw;
                self.push(
                    at_ms,
                    EventKind::Command(CommandEvent {
                        token,
                        seq,
                        command,
                        exact,
                        exit: None,
                        duration_ms: None,
                        output: None,
                        truncated: false,
                        hidden,
                        running: true,
                    }),
                );
            }
            FlightMark::Finished {
                seq,
                exit,
                duration_ms,
                output,
                truncated,
                hidden,
            } => {
                let (output, cut) = match output.filter(|_| !hidden) {
                    Some(o) => {
                        let (o, cut) = excerpt(&o);
                        (Some(o).filter(|o| !o.is_empty()), cut || truncated)
                    }
                    None => (None, false),
                };
                let found = self
                    .events
                    .iter_mut()
                    .rev()
                    .find_map(|e| match &mut e.kind {
                        EventKind::Command(c) if c.token == token && c.seq == seq && c.running => {
                            Some(c)
                        }
                        _ => None,
                    });
                if let Some(c) = found {
                    c.running = false;
                    c.exit = exit;
                    c.duration_ms = duration_ms;
                    if hidden || c.hidden {
                        c.hidden = true;
                        c.command = HIDDEN_COMMAND.into();
                        c.exact = false;
                        c.output = None;
                        c.truncated = false;
                    } else {
                        c.output = output;
                        c.truncated = cut;
                    }
                } else {
                    self.push(
                        at_ms,
                        EventKind::Command(CommandEvent {
                            token,
                            seq,
                            command: if hidden {
                                HIDDEN_COMMAND.into()
                            } else {
                                String::new()
                            },
                            exact: false,
                            exit,
                            duration_ms,
                            output,
                            truncated: cut,
                            hidden,
                            running: false,
                        }),
                    );
                }
            }
        }
    }

    /// No command of session `token` is running any more (it ended, or a newer one started).
    pub fn end_running(&mut self, token: u64) {
        for e in &mut self.events {
            if let EventKind::Command(c) = &mut e.kind
                && c.token == token
                && c.running
            {
                c.running = false;
            }
        }
    }

    pub fn record_file(&mut self, r: FileRecord, at_ms: u64) -> u64 {
        let entry = FileEvent {
            op: r.op,
            path: clean(&r.path, MAX_NOTE_CHARS),
            target: r.target.map(|t| clean(&t, MAX_NOTE_CHARS)),
            bytes: r.bytes,
            error: r.error.map(|e| clean(&e, MAX_NOTE_CHARS)),
            skipped: r.skipped.map(|s| clean(&s, MAX_NOTE_CHARS)),
            skipped_some: r.skipped_some,
            batch: r.batch,
        };
        // A batch's entry is brought up to date: it moves to the time it last changed.
        if entry.batch.is_some()
            && let Some(mut e) = self
                .events
                .iter()
                .rposition(|e| {
                    matches!(&e.kind, EventKind::File(f) if f.batch == entry.batch && f.op == entry.op)
                })
                .and_then(|at| self.events.remove(at))
        {
            let id = e.id;
            e.at_ms = at_ms;
            e.kind = EventKind::File(entry);
            self.events.push_back(e);
            return id;
        }
        let id = self.push(at_ms, EventKind::File(entry));
        if let Some(undo) = r.undo {
            self.attach_undo(id, undo);
        }
        id
    }

    pub fn record_session(&mut self, what: SessionEventKind, detail: &str, at_ms: u64) {
        self.push(
            at_ms,
            EventKind::Session {
                what,
                detail: clean(detail, MAX_NOTE_CHARS),
            },
        );
    }

    /// The session is up: "Connected" the first time, "Reconnected" after a loss.
    pub fn connected(&mut self, at_ms: u64) {
        match self.link.replace(true) {
            None => self.record_session(SessionEventKind::Connected, "", at_ms),
            Some(false) => self.record_session(SessionEventKind::Reconnected, "", at_ms),
            Some(true) => {}
        }
    }

    pub fn disconnected(&mut self, at_ms: u64) {
        if self.link.replace(false) != Some(false) {
            for e in &mut self.events {
                if let EventKind::Command(c) = &mut e.kind {
                    c.running = false;
                }
            }
            self.record_session(SessionEventKind::Disconnected, "", at_ms);
        }
    }

    /// Add a note; `false` when there is nothing in it.
    pub fn record_note(&mut self, text: &str, at_ms: u64) -> bool {
        let text = clean(text.trim(), MAX_NOTE_CHARS);
        if text.is_empty() {
            return false;
        }
        let after = self.events.iter().rev().find_map(|e| match &e.kind {
            EventKind::Command(c) => Some((c.token, c.seq)),
            _ => None,
        });
        self.push(at_ms, EventKind::Note { text, after });
        true
    }

    /// The postmortem: every event, oldest first. All untrusted text is inside fenced blocks.
    pub fn markdown(&self, ctx: &ExportContext, at_ms: u64) -> String {
        let mut out = String::from("# Flight recorder\n\n");
        let label = if ctx.private {
            "Private tab".to_string()
        } else {
            clean(&ctx.label, MAX_NOTE_CHARS).replace('\n', " ")
        };
        let count = |f: fn(&EventKind) -> bool| self.events.iter().filter(|e| f(&e.kind)).count();
        out.push_str(&format!("Session: {label}\n\n"));
        if let Some(first) = self.events.front() {
            out.push_str(&format!("First event: {}\n\n", date_time_text(first.at_ms)));
        }
        out.push_str(&format!("Exported: {}\n\n", date_time_text(at_ms)));
        out.push_str(&format!(
            "Commands: {}. Failed commands: {}. File operations: {}. Events: {}. Notes: {}.\n\n",
            count(|k| matches!(k, EventKind::Command(_))),
            count(|k| matches!(k, EventKind::Command(c) if c.exit.is_some_and(|e| e != 0))),
            count(|k| matches!(k, EventKind::File(_))),
            count(|k| matches!(k, EventKind::Session { .. })),
            count(|k| matches!(k, EventKind::Note { .. })),
        ));
        for e in &self.events {
            let title = match &e.kind {
                EventKind::Command(c) => {
                    let mut t = "Command".to_string();
                    if let Some(x) = c.exit {
                        t.push_str(&format!(", exit {x}"));
                    }
                    if let Some(d) = c.duration_ms {
                        t.push_str(&format!(", {}", duration_text(d)));
                    }
                    t
                }
                EventKind::File(f) => {
                    let failed = if f.error.is_some() { ", failed" } else { "" };
                    format!("{}{failed}", f.op.label())
                }
                EventKind::Session { what, .. } => what.label().into(),
                EventKind::Note { .. } => "Note".into(),
            };
            out.push_str(&format!("## {} UTC: {title}\n\n", time_text(e.at_ms)));
            match &e.kind {
                EventKind::Command(c) => {
                    let command = if c.hidden {
                        HIDDEN_COMMAND.to_string()
                    } else {
                        ctx.redact(&c.command)
                    };
                    fenced(&mut out, &command);
                    if let Some(o) = c.output.as_ref().filter(|_| !c.hidden) {
                        out.push_str(if c.truncated {
                            "Output (cut):\n\n"
                        } else {
                            "Output:\n\n"
                        });
                        fenced(&mut out, &ctx.redact(o));
                    }
                }
                EventKind::Session { detail, .. } if detail.is_empty() => {}
                _ => fenced(&mut out, &ctx.redact(&e.detail())),
            }
        }
        out
    }

    /// The text of a Quick Command made of the chosen events, in the order they ran.
    pub fn runbook(&self, ids: &[u64], private: bool) -> Result<String, &'static str> {
        if private {
            return Err("A Private tab's commands cannot be saved.");
        }
        let mut lines = Vec::new();
        for e in self.events.iter().filter(|e| ids.contains(&e.id)) {
            if !e.runbook_eligible() {
                return Err("Only successful commands that are stored exactly can be saved.");
            }
            if let EventKind::Command(c) = &e.kind {
                lines.push(c.command.as_str());
            }
        }
        if lines.is_empty() {
            return Err("Choose one or more successful commands first.");
        }
        let text = lines.join("\n");
        nekoterm_store::quick_commands::check_text(&text)
            .map_err(|_| "These commands are too long for one quick command.")?;
        Ok(text)
    }
}

#[cfg(test)]
#[path = "flight_recorder_tests.rs"]
mod tests;
