//! The emulator side of a tab: an `alacritty_terminal::Term` fed from a
//! session on a dedicated parser thread. The UI thread only ever takes the
//! term lock briefly (to snapshot the visible grid, resize, scroll or change
//! the selection); all byte parsing happens on the parser thread.

use crate::session::{Connected, InbandMsg, Session, SessionEnd, SessionEvent};
use crate::theme::Theme;
use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{ClipboardType, Config, Osc52, Term, TermMode};
use alacritty_terminal::vte::ansi::{CursorShape, CursorStyle, Processor, Rgb};
use bytes::Bytes;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use nekoterm_core::shell_integration::ShellEvent;
use nekoterm_core::terminal::asciinema::AsciinemaRecorder;
use nekoterm_core::terminal::graphics::{
    GraphicsEvent, GraphicsStore, KittyAssembly, Placement, PlacementCursor, PreparedGraphics,
    decode_prepared_graphics, decode_prepared_kitty,
};
use nekoterm_core::terminal::{StreamEvent, StreamScanner};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SCROLLBACK_LINES: usize = 10_000;

/// Most bytes the parser thread takes off the session before it parses them.
const BATCH_BYTES: usize = 512 * 1024;
/// Slice size handed to the VT parser between lock-hold checks.
const PARSE_SLICE: usize = 32 * 1024;
/// The parser never keeps the terminal lock longer than this at a time (the UI needs it to draw).
const MAX_LOCK_HOLD: Duration = Duration::from_millis(3);

/// The "something changed" signal from the parser thread to the UI.
///
/// `mark` sets the flag and sends one wake-up when it was clear; the UI calls
/// `clear` *before* it looks at the state, so a change that races with the
/// look sets the flag again and sends a fresh wake-up. All accesses are
/// `SeqCst`: the flag and the state the UI reads afterwards (title, exit) must
/// be ordered against each other.
pub struct Notifier {
    dirty: AtomicBool,
    wake: UnboundedSender<()>,
}

impl Notifier {
    pub fn new(wake: UnboundedSender<()>) -> Notifier {
        Notifier {
            dirty: AtomicBool::new(false),
            wake,
        }
    }

    pub fn mark(&self) {
        if !self.dirty.swap(true, Ordering::SeqCst) {
            let _ = self.wake.unbounded_send(());
        }
    }

    pub fn clear(&self) {
        self.dirty.store(false, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }
}

/// An in-band transfer event or collision question queued for the UI thread, in causal order.
pub enum SharedInband {
    Msg(InbandMsg),
    Ask(nekoterm_core::inband::AskRequest),
}

/// Maximum number of per-line arrival timestamps retained per terminal.
pub const MAX_LINE_TIMESTAMPS: usize = 10_000;

/// Display mode for the non-destructive per-line timestamp gutter (Serial tabs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimestampMode {
    #[default]
    Off,
    WallClock,
    Delta,
}

impl TimestampMode {
    pub fn cycle(self) -> Self {
        match self {
            TimestampMode::Off => TimestampMode::WallClock,
            TimestampMode::WallClock => TimestampMode::Delta,
            TimestampMode::Delta => TimestampMode::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TimestampMode::Off => "Timestamps",
            TimestampMode::WallClock => "Time: Wall",
            TimestampMode::Delta => "Time: Delta",
        }
    }
}

/// Arrival time recorded for a primary-grid logical line (first output chunk that touched it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineStamp {
    /// Local milliseconds since midnight (`0..86_400_000`) for `HH:MM:SS.mmm`.
    pub wall_ms_of_day: u32,
    /// Monotonic nanoseconds for exact inter-line delta computation.
    pub mono_ns: u64,
}

impl LineStamp {
    pub fn now() -> Self {
        let (h, m, s, ms) = crate::clock::local_hms_ms();
        LineStamp {
            wall_ms_of_day: ((h * 3600 + m * 60 + s) * 1000 + ms) % 86_400_000,
            mono_ns: crate::tab_activity::mono_ns(),
        }
    }
}

/// Bounded, epoch-synced map of stable primary-grid row numbers to arrival timestamps.
#[derive(Debug, Default)]
pub struct LineTimestamps {
    epoch: u64,
    stamps: std::collections::BTreeMap<i64, LineStamp>,
}

impl LineTimestamps {
    /// Bring stored stamps in step with the grid: clear on epoch change (RIS reset) and prune
    /// lines that scrolled out of history (`< oldest`).
    pub fn sync(&mut self, epoch: u64, oldest: i64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.stamps.clear();
            return;
        }
        while let Some(&first) = self.stamps.keys().next() {
            if first < oldest {
                self.stamps.pop_first();
            } else {
                break;
            }
        }
    }

    /// Record `stamp` for each line in `first..=last` that does not already have one, preserving
    /// first-arrival time on multi-chunk partial lines.
    pub fn record_range(
        &mut self,
        epoch: u64,
        first: i64,
        last: i64,
        oldest: i64,
        stamp: LineStamp,
    ) {
        self.sync(epoch, oldest);
        if last < oldest || last < first {
            return;
        }
        let bounded_first = first
            .max(oldest)
            .max(last.saturating_sub(MAX_LINE_TIMESTAMPS as i64 - 1));
        for line in bounded_first..=last {
            self.stamps.entry(line).or_insert(stamp);
        }
        while self.stamps.len() > MAX_LINE_TIMESTAMPS {
            self.stamps.pop_first();
        }
    }

    /// Snapshot visible rows' timestamps for `grid`, plus the preceding line's `mono_ns` so row 0
    /// shows an accurate delta even when scrolled.
    pub fn snapshot_for(
        &self,
        grid: crate::shell_state::GridMeta,
    ) -> (Vec<Option<LineStamp>>, Option<u64>) {
        if grid.alt_screen || self.epoch != grid.epoch || self.stamps.is_empty() {
            return (vec![None; grid.screen_lines], None);
        }
        let first_row = grid.scrolled.saturating_sub(grid.display_offset as i64);
        let prev_mono = self
            .stamps
            .range(..first_row)
            .next_back()
            .map(|(_, s)| s.mono_ns);
        let mut out = Vec::with_capacity(grid.screen_lines);
        for r in 0..grid.screen_lines {
            let id = first_row.saturating_add(r as i64);
            out.push(self.stamps.get(&id).copied());
        }
        (out, prev_mono)
    }

    pub fn lines_vec(&self) -> Vec<i64> {
        self.stamps.keys().copied().collect()
    }

    pub fn clear(&mut self) {
        self.stamps.clear();
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.stamps.is_empty()
    }

    /// Remap stored stable row numbers across a primary-grid reflow resize, preserving the
    /// earliest arrival stamp when multiple old rows collapse onto one new row.
    pub fn remap(&mut self, mut map: impl FnMut(i64) -> Option<i64>) {
        let old = std::mem::take(&mut self.stamps);
        let mut next = std::collections::BTreeMap::new();
        for (old_line, stamp) in old {
            if let Some(new_line) = map(old_line) {
                next.entry(new_line).or_insert(stamp);
            }
        }
        while next.len() > MAX_LINE_TIMESTAMPS {
            next.pop_first();
        }
        self.stamps = next;
    }
}

/// Maximum number of stable trigger-alert row numbers kept per terminal for the scrollbar overview.
pub const MAX_ALERT_LINES: usize = 256;

/// Bounded, epoch-synced list of stable row numbers where trigger alerts fired on the primary grid.
#[derive(Debug, Default)]
pub struct AlertLines {
    epoch: u64,
    lines: std::collections::VecDeque<i64>,
}

impl AlertLines {
    /// Bring stored rows in step with the grid: clear on epoch change (RIS reset) and drop rows
    /// that scrolled out of history (`< oldest`).
    pub fn sync(&mut self, epoch: u64, oldest: i64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.lines.clear();
            return;
        }
        while self.lines.front().is_some_and(|&l| l < oldest) {
            self.lines.pop_front();
        }
        self.lines.retain(|&l| l >= oldest);
    }

    /// Record an alert at stable row `line`, maintaining epoch sync, deduplication, and the
    /// [`MAX_ALERT_LINES`] cap.
    pub fn push(&mut self, epoch: u64, line: i64, oldest: i64) {
        self.sync(epoch, oldest);
        if line < oldest || self.lines.contains(&line) {
            return;
        }
        if self.lines.len() >= MAX_ALERT_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    /// Snapshot alert lines within `oldest..=newest` for `epoch`.
    pub fn snapshot_for(&self, epoch: u64, oldest: i64, newest: i64) -> Vec<i64> {
        if self.epoch != epoch || self.lines.is_empty() {
            return Vec::new();
        }
        self.lines
            .iter()
            .copied()
            .filter(|&l| l >= oldest && l <= newest)
            .collect()
    }

    /// Copy all currently recorded stable row numbers (for [`crate::shell_state::LineAnchors::capture`]).
    pub fn lines_vec(&self) -> Vec<i64> {
        self.lines.iter().copied().collect()
    }

    /// Drop all stored alert lines (e.g. when resizing while the alternate screen is active).
    pub fn clear(&mut self) {
        self.lines.clear();
    }

    /// Remap stored stable row numbers across a primary-grid reflow resize, preserving order and
    /// deduplicating entries that collapse onto the same row.
    pub fn remap(&mut self, mut map: impl FnMut(i64) -> Option<i64>) {
        let mut next = std::collections::VecDeque::with_capacity(self.lines.len());
        for old in self.lines.drain(..) {
            if let Some(new_line) = map(old)
                && !next.contains(&new_line)
            {
                if next.len() >= MAX_ALERT_LINES {
                    next.pop_front();
                }
                next.push_back(new_line);
            }
        }
        self.lines = next;
    }
}

/// State the parser thread shares with the UI.
pub struct Shared {
    /// Change signal to the UI (see [`Notifier`]).
    pub notify: Notifier,
    pub exited: AtomicBool,
    /// Why the session ended, once it has.
    pub end: Mutex<Option<SessionEnd>>,
    /// Title set by the shell (OSC 0/2); `None` after a reset.
    pub title: Mutex<Option<String>>,
    pub title_dirty: AtomicBool,
    /// The working directory and command marks the program reported (shell integration). The
    /// terminal lock is always taken before this one, never the other way round.
    pub shell: Mutex<crate::shell_state::ShellState>,
    /// The reported working directory changed since the UI last looked.
    pub shell_dirty: AtomicBool,
    /// Bytes fed to the parser, nanoseconds spent inside it, and nanoseconds
    /// the parser thread waited for the terminal lock (the UI holds it while drawing).
    pub bytes: AtomicU64,
    pub parse_ns: AtomicU64,
    pub lock_wait_ns: AtomicU64,
    /// When the parser last finished a batch (`stats::now_ns` time).
    pub last_parse_ns: AtomicU64,
    /// How many output batches the parser has finished (`prod_shield::TypedLine::pending`).
    output_batches: AtomicU64,
    /// What the user typed on the current line, for the Prod Shield check when the screen has not
    /// shown it yet (`prod_shield::TypedLine`).
    typed_line: Mutex<crate::prod_shield::TypedLine>,
    /// Connection state of a telnet / serial session (link, negotiated options, login progress).
    pub stream: Mutex<crate::streams::status::StreamStatus>,
    /// `stream` changed since the UI last looked.
    pub stream_dirty: AtomicBool,
    /// The session shows screens only ([`Terminal::screen_only`]).
    screen_only: AtomicBool,
    /// Messages from NekoTerm itself, waiting for the tab to show them in its notice bar (never in
    /// the grid). Bounded; the oldest are dropped.
    pub notices: Mutex<Vec<String>>,
    /// In-band transfer events and collision questions waiting for the UI thread, in causal order.
    pub inband_queue: Mutex<std::collections::VecDeque<SharedInband>>,
    /// `tmux -CC` adapter events waiting for the UI thread, in causal order.
    pub tmux_queue: Mutex<std::collections::VecDeque<crate::tmux_ui::TmuxAdapterMsg>>,
    /// True once `Terminal` has dropped so late `on_ask` callbacks answer `Skip`.
    inband_closed: AtomicBool,
    /// The active session log and which trouble notices have already been shown for it. Kept
    /// together under one mutex so `attach_log`/`detach_log` and `tell_log_trouble` are atomic.
    log: Mutex<Option<ActiveLog>>,
    /// `log` holds a log (a cheap check for the parser thread, so a tab that does not log pays one atomic load).
    pub logging: AtomicBool,
    /// The log in `log` records typed input.
    log_input: AtomicBool,
    /// When typed input may be recorded (`streams::gate`).
    gate: crate::streams::gate::InputGate,
    /// True once the current log has stopped on an error and its notice was recorded.
    log_stopped: AtomicBool,
    /// Monotonic counter bumped whenever the emulator emits `TermEvent::Bell`.
    pub bell_seq: AtomicU64,
    cols: AtomicU16,
    rows: AtomicU16,
    cell_w_px: AtomicU16,
    cell_h_px: AtomicU16,
    /// Inline graphics (Kitty, iTerm2, Sixel) anchored to scrollback lines.
    /// The terminal lock is always taken before this one, never the other way round.
    pub graphics: Mutex<GraphicsStore>,
    /// Whether inline terminal graphics are enabled (`ui.terminal_graphics`).
    pub terminal_graphics: AtomicBool,
    /// Active asciinema `.cast` v2 recorder (`None` when stopped).
    asciinema: Mutex<Option<AsciinemaRecorder>>,
    /// Atomic mirror of `asciinema.is_some()` for cheap checks in the parser thread & UI.
    pub casting: AtomicBool,
    /// Output that changed the screen content arrived since the UI last looked (`tab_activity`;
    /// output within the quiet time after a resize is not counted).
    pub activity: AtomicBool,
    /// The program rang the bell since the UI last looked.
    pub bell: AtomicBool,
    /// When the terminal's size last changed (`tab_activity::mono_ns`; 0: never).
    resized_ns: AtomicU64,
    /// How long output after a resize is not activity (`tab_activity::resize_quiet_ns`: longer
    /// for a remote session, whose redraw comes after a round trip).
    resize_quiet_ns: AtomicU64,
    /// A prompt mark (OSC 133;A or B) was parsed since the parser thread last looked: the
    /// session's start-up quiet time ends (`tab_activity::StartQuiet`).
    prompt_mark: AtomicBool,
    /// Bumped on every grid/scroll change (`parse_batch`, `resize`, `set_options`, `scroll_display`).
    pub content_gen: AtomicU64,
    /// Bumped only on grid mutations (`parse_batch`, the history marker, `resize`, `set_options`),
    /// not `scroll_display`. Raised while the terminal lock is held, before the parser releases it
    /// after changing the grid: read under the lock, it names the grid you are looking at, and a
    /// different value later means the grid changed since. (The scrollback compaction takes the
    /// lock without a raise: it does not change what any cell shows.)
    pub grid_gen: AtomicU64,
    /// Bumped whenever `term.selection` is changed from the UI thread.
    pub selection_gen: AtomicU64,
    /// Mirror of `term.mode().bits()` for lock-free reads from the UI thread.
    pub mode_bits: AtomicU32,
    /// Mirror of `term.grid().display_offset() != 0` for zero-lock keystroke fast path.
    pub scrolled_back: AtomicBool,
    /// Mirror of `term.selection.is_some()` for zero-lock keystroke fast path.
    pub has_selection: AtomicBool,
    /// Active keyword highlight & alert trigger matcher.
    pub triggers: Mutex<Arc<nekoterm_store::triggers::TriggerMatcher>>,
    /// Cheap atomic gate for `parse_loop` when no notify/bell trigger rules are active.
    pub has_alert_triggers: AtomicBool,
    /// Newly matched `notify` alerts waiting for `TerminalView::on_wake` to drain.
    pub trigger_alerts: Mutex<Vec<nekoterm_store::triggers::AlertMatch>>,
    /// Bounded, epoch-synced stable rows where trigger alerts matched (scrollbar overview ticks).
    pub alert_lines: Mutex<AlertLines>,
    /// Cheap atomic gate enabling per-line arrival timestamp tracking (enabled on Serial tabs so
    /// Off -> WallClock -> Delta works retroactively with zero overhead on non-serial tabs).
    pub track_line_timestamps: AtomicBool,
    /// Bounded, epoch-synced arrival timestamps per primary-grid logical line.
    pub line_timestamps: Mutex<LineTimestamps>,
    /// Pending OSC 52 clipboard write (at most one bounded value; latest wins).
    clipboard: Mutex<crate::osc52::ClipboardQueue>,
    /// Bounded, rate-limited terminal notifications (OSC 9, 777, 99) waiting for the UI.
    notifications: Mutex<crate::notifications::NotificationQueue>,
    /// Deduplicates background tab-switch scrollback compaction tasks.
    pub compacting: AtomicBool,
    /// When true, `shell_event` immediately captures bounded OSC 133 command marks/outputs into
    /// `fleet_marks` and wakes the UI (zero polling when off).
    pub fleet_capture_armed: AtomicBool,
    /// Strictly monotonic mirror of `ShellState::last_started_seq()`.
    pub command_started_seq: AtomicU64,
    /// Strictly monotonic mirror of `ShellState::last_orphan_end_seq()`.
    pub orphan_end_seq: AtomicU64,
    /// Atomic mirror of `ShellState::integration_seen()`.
    pub integration_seen: AtomicBool,
    /// Atomic mirror of `ShellState::command_seen()`.
    pub command_seen: AtomicBool,
    /// Set whenever an OSC 133 command finishes (`CommandFinished` / `OrphanCommandEnd`) so
    /// `TerminalView::on_wake` refreshes the status bar without notifying all of `Root`.
    pub shell_status_dirty: AtomicBool,
    /// Bounded queue (cap 8) of captured Fleet Diff mark events waiting for `TerminalView::on_wake`.
    fleet_marks: Mutex<std::collections::VecDeque<crate::ui::fleet_diff::FleetMarkEvent>>,
    /// Command marks waiting for the flight recorder (cap [`MAX_FLIGHT_MARKS`]). Filled only by
    /// shell integration, so a terminal without it does no work here.
    flight_marks: Mutex<std::collections::VecDeque<crate::flight_recorder::FlightMark>>,
    /// Simulated clock advance for resize-quiet tests so they do not sleep for wall time.
    #[cfg(test)]
    test_clock_advance_ns: AtomicU64,
}

/// Command marks held for the flight recorder until the UI takes them; the oldest goes first.
const MAX_FLIGHT_MARKS: usize = 64;

struct ActiveLog {
    log: nekoterm_core::log::SessionLog,
    told: LogTold,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    fn new(cols: u16, rows: u16, wake: UnboundedSender<()>) -> Shared {
        Shared {
            notify: Notifier::new(wake),
            exited: AtomicBool::new(false),
            end: Mutex::new(None),
            title: Mutex::new(None),
            title_dirty: AtomicBool::new(false),
            shell: Mutex::new(Default::default()),
            shell_dirty: AtomicBool::new(false),
            shell_status_dirty: AtomicBool::new(false),
            bytes: AtomicU64::new(0),
            parse_ns: AtomicU64::new(0),
            lock_wait_ns: AtomicU64::new(0),
            last_parse_ns: AtomicU64::new(0),
            output_batches: AtomicU64::new(0),
            typed_line: Mutex::new(crate::prod_shield::TypedLine::default()),
            stream: Mutex::new(Default::default()),
            stream_dirty: AtomicBool::new(false),
            screen_only: AtomicBool::new(false),
            notices: Mutex::new(Vec::new()),
            inband_queue: Mutex::new(std::collections::VecDeque::new()),
            tmux_queue: Mutex::new(std::collections::VecDeque::new()),
            inband_closed: AtomicBool::new(false),
            log: Mutex::new(None),
            logging: AtomicBool::new(false),
            log_input: AtomicBool::new(false),
            gate: Default::default(),
            log_stopped: AtomicBool::new(false),
            bell_seq: AtomicU64::new(0),
            cols: AtomicU16::new(cols),
            rows: AtomicU16::new(rows),
            cell_w_px: AtomicU16::new(8),
            cell_h_px: AtomicU16::new(16),
            graphics: Mutex::new(GraphicsStore::new()),
            terminal_graphics: AtomicBool::new(true),
            asciinema: Mutex::new(None),
            casting: AtomicBool::new(false),
            activity: AtomicBool::new(false),
            bell: AtomicBool::new(false),
            resized_ns: AtomicU64::new(0),
            resize_quiet_ns: AtomicU64::new(crate::tab_activity::RESIZE_QUIET_NS),
            prompt_mark: AtomicBool::new(false),
            content_gen: AtomicU64::new(1),
            grid_gen: AtomicU64::new(1),
            selection_gen: AtomicU64::new(1),
            mode_bits: AtomicU32::new(0),
            scrolled_back: AtomicBool::new(false),
            has_selection: AtomicBool::new(false),
            triggers: Mutex::new(Arc::new(nekoterm_store::triggers::TriggerMatcher::default())),
            has_alert_triggers: AtomicBool::new(false),
            trigger_alerts: Mutex::new(Vec::new()),
            alert_lines: Mutex::new(AlertLines::default()),
            track_line_timestamps: AtomicBool::new(false),
            line_timestamps: Mutex::new(LineTimestamps::default()),
            clipboard: Mutex::new(Default::default()),
            notifications: Mutex::new(Default::default()),
            compacting: AtomicBool::new(false),
            fleet_capture_armed: AtomicBool::new(false),
            command_started_seq: AtomicU64::new(0),
            orphan_end_seq: AtomicU64::new(0),
            integration_seen: AtomicBool::new(false),
            command_seen: AtomicBool::new(false),
            fleet_marks: Mutex::new(std::collections::VecDeque::new()),
            flight_marks: Mutex::new(std::collections::VecDeque::new()),
            #[cfg(test)]
            test_clock_advance_ns: AtomicU64::new(0),
        }
    }

    /// Arm or disarm zero-polling Fleet Diff capture. Disarming immediately drops any queued marks.
    pub fn set_fleet_capture_armed(&self, armed: bool) {
        self.fleet_capture_armed.store(armed, Ordering::SeqCst);
        if !armed {
            lock(&self.fleet_marks).clear();
        }
    }

    /// Drain any Fleet Diff mark events captured on the parser thread.
    pub fn take_fleet_marks(&self) -> Vec<crate::ui::fleet_diff::FleetMarkEvent> {
        lock(&self.fleet_marks).drain(..).collect()
    }

    /// Drain the command marks captured for the flight recorder.
    pub fn take_flight_marks(&self) -> Vec<crate::flight_recorder::FlightMark> {
        lock(&self.flight_marks).drain(..).collect()
    }

    fn push_flight_mark(&self, mark: crate::flight_recorder::FlightMark) {
        let mut q = lock(&self.flight_marks);
        while q.len() >= MAX_FLIGHT_MARKS {
            q.pop_front();
        }
        q.push_back(mark);
    }

    /// Lock-free snapshot of `(command_started_seq, orphan_end_seq, integration_seen, command_seen)`.
    pub fn fleet_snapshot_meta(&self) -> (u64, u64, bool, bool) {
        (
            self.command_started_seq.load(Ordering::Acquire),
            self.orphan_end_seq.load(Ordering::Acquire),
            self.integration_seen.load(Ordering::Acquire),
            self.command_seen.load(Ordering::Acquire),
        )
    }

    fn push_fleet_mark(&self, ev: crate::ui::fleet_diff::FleetMarkEvent) -> bool {
        const MAX_FLEET_MARKS: usize = 8;
        let mut q = lock(&self.fleet_marks);
        // Re-check under the queue mutex so a concurrent `set_fleet_capture_armed(false)`
        // (which stores `false` before locking and clearing `fleet_marks`) can never have a
        // racing mark enqueued after it returns.
        if !self.fleet_capture_armed.load(Ordering::SeqCst) {
            return false;
        }
        while q.len() >= MAX_FLEET_MARKS {
            q.pop_front();
        }
        q.push_back(ev);
        true
    }

    pub fn push_clipboard(&self, text: String) {
        let pushed = lock(&self.clipboard).push_at(Instant::now(), text);
        // A dropped write wakes the UI too, so it can say so (rate-limited there).
        if pushed.is_new() || pushed.is_dropped() {
            self.notify.mark();
        }
    }

    pub fn take_clipboard(&self) -> Option<String> {
        lock(&self.clipboard).take()
    }

    /// Clipboard writes dropped since the last report (too large, or too fast), at most one
    /// report per interval.
    pub fn take_clipboard_dropped(&self) -> Option<crate::osc52::Dropped> {
        lock(&self.clipboard).take_dropped_at(Instant::now())
    }

    pub fn push_notification(&self, title: String, body: String) {
        if lock(&self.notifications).push_at(Instant::now(), title, body) {
            self.notify.mark();
        }
    }

    pub fn take_notifications(&self) -> Vec<nekoterm_core::shell_integration::TermNotification> {
        lock(&self.notifications).take_all()
    }

    /// Mirror `Term` mode/scroll/selection state and bump generation counters while holding `term`.
    pub fn sync_term_state(&self, term: &Term<Listener>, grid_mutated: bool) {
        self.mode_bits.store(term.mode().bits(), Ordering::Relaxed);
        self.scrolled_back
            .store(term.grid().display_offset() != 0, Ordering::Relaxed);
        self.has_selection
            .store(term.selection.is_some(), Ordering::Relaxed);
        if grid_mutated {
            self.grid_gen.fetch_add(1, Ordering::Release);
        }
        self.content_gen.fetch_add(1, Ordering::Release);
    }

    /// Update scroll state and bump `content_gen` (without bumping `grid_gen`) after `scroll_display`.
    pub fn bump_scroll(&self, term: &Term<Listener>) {
        self.scrolled_back
            .store(term.grid().display_offset() != 0, Ordering::Relaxed);
        self.content_gen.fetch_add(1, Ordering::Release);
    }

    /// Current grid dimensions mirrored atomically for lock-free snapshot checks.
    pub fn size(&self) -> (usize, usize) {
        (
            usize::from(self.cols.load(Ordering::Relaxed)),
            usize::from(self.rows.load(Ordering::Relaxed)),
        )
    }

    /// Update selection state and bump `selection_gen` after changing `term.selection`.
    pub fn bump_selection(&self, term: &Term<Listener>) {
        self.has_selection
            .store(term.selection.is_some(), Ordering::Relaxed);
        self.selection_gen.fetch_add(1, Ordering::Release);
    }

    /// Update measured cell pixel size for inline graphics placement calculations.
    pub fn set_cell_px(&self, w: u16, h: u16) {
        self.cell_w_px.store(w.max(1), Ordering::Relaxed);
        self.cell_h_px.store(h.max(1), Ordering::Relaxed);
    }

    /// Update whether inline terminal graphics are enabled (`ui.terminal_graphics`), clearing any
    /// stored graphics and placements when toggled from `true` to `false`.
    pub fn set_terminal_graphics(&self, enabled: bool) {
        let prev = self.terminal_graphics.swap(enabled, Ordering::AcqRel);
        if prev && !enabled {
            lock(&self.graphics).clear();
        }
    }

    /// Start an asciinema `.cast` recording for this terminal. Returns `false` if already active.
    pub fn start_asciinema(&self, title: Option<&str>) -> bool {
        let mut g = lock(&self.asciinema);
        if g.is_some() {
            return false;
        }
        let cols = self.cols.load(Ordering::Relaxed);
        let rows = self.rows.load(Ordering::Relaxed);
        *g = Some(AsciinemaRecorder::start(cols, rows, title));
        self.casting.store(true, Ordering::Release);
        true
    }

    /// Stop an active asciinema recording and return its serialized `.cast` v2 bytes.
    pub fn stop_asciinema(&self) -> Option<Vec<u8>> {
        self.casting.store(false, Ordering::Release);
        lock(&self.asciinema).take().map(AsciinemaRecorder::finish)
    }

    /// Stop and discard an active asciinema recording without returning or saving its bytes.
    pub fn discard_asciinema(&self) -> bool {
        self.casting.store(false, Ordering::Release);
        lock(&self.asciinema).take().is_some()
    }

    pub fn is_casting(&self) -> bool {
        self.casting.load(Ordering::Acquire)
    }

    /// Export a static snapshot of the terminal buffer (scrollback + visible screen) as `.cast` v2.
    pub fn export_asciinema_snapshot(&self, term: &Term<Listener>, title: Option<&str>) -> Vec<u8> {
        use alacritty_terminal::index::{Column, Line, Point};
        let top = term.topmost_line().0;
        let bottom = term.bottommost_line().0;
        let last_col = term.last_column();
        let mut effective_bottom = None;
        for l in (top..=bottom).rev() {
            let line = term.bounds_to_string(
                Point::new(Line(l), Column(0)),
                Point::new(Line(l), last_col),
            );
            if !line.trim_end().is_empty() {
                effective_bottom = Some(l);
                break;
            }
        }
        let cols = self.cols.load(Ordering::Relaxed);
        let rows = self.rows.load(Ordering::Relaxed);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let est_bytes = effective_bottom.map_or(0, |end_l| {
            usize::try_from(end_l.saturating_sub(top).saturating_add(1)).unwrap_or(0)
                * usize::from(cols.max(1))
        });
        let mut writer = nekoterm_core::terminal::asciinema::SnapshotWriter::new(
            cols, rows, ts, title, est_bytes,
        );
        if let Some(end_l) = effective_bottom {
            for l in top..=end_l {
                let line = term.bounds_to_string(
                    Point::new(Line(l), Column(0)),
                    Point::new(Line(l), last_col),
                );
                if !writer.push_line(line.trim_end(), l < end_l) {
                    break;
                }
            }
        }
        writer.finish()
    }

    /// Return visible inline placements for `grid` without mutating `GraphicsStore` (read-only).
    pub fn graphics_visible(
        &self,
        grid: crate::shell_state::GridMeta,
    ) -> (u64, Vec<(Placement, u32, u32)>) {
        let g = lock(&self.graphics);
        if grid.epoch != g.epoch()
            || (grid.alt_screen && grid.alt_screen_epoch != g.alt_screen_epoch())
        {
            return (g.generation(), Vec::new());
        }
        let oldest = grid.scrolled.saturating_sub(grid.history as i64);
        let first_id = grid.scrolled.saturating_sub(grid.display_offset as i64);
        let mut vis = g.visible_placements(first_id, grid.screen_lines, grid.alt_screen);
        if !grid.alt_screen {
            vis.retain(|(p, _, _)| p.bottom_line() >= oldest);
        }
        (g.generation(), vis)
    }

    /// Synchronize `shell`, `graphics`, `alert_lines`, and `line_timestamps` while holding `term.lock()`.
    pub fn sync_stores(&self, term: &Term<Listener>) {
        let meta = crate::shell_state::GridMeta::from_term(term);
        lock(&self.shell).sync(term);
        let oldest = meta.scrolled.saturating_sub(meta.history as i64);
        lock(&self.graphics).sync(meta.epoch, meta.alt_screen, meta.alt_screen_epoch, oldest);
        lock(&self.alert_lines).sync(meta.epoch, oldest);
        if self.track_line_timestamps.load(Ordering::Relaxed) {
            lock(&self.line_timestamps).sync(meta.epoch, oldest);
        }
    }

    /// Snapshot visible per-line arrival timestamps for `grid` (empty on alt-screen).
    pub fn line_timestamps_for(
        &self,
        grid: crate::shell_state::GridMeta,
    ) -> (Vec<Option<LineStamp>>, Option<u64>) {
        if grid.alt_screen || !self.track_line_timestamps.load(Ordering::Relaxed) {
            return (Vec::new(), None);
        }
        lock(&self.line_timestamps).snapshot_for(grid)
    }

    /// Snapshot stable row numbers where trigger alerts fired within the current primary grid
    /// (empty on alternate screen or epoch mismatch).
    pub fn scrollbar_alerts_for(&self, grid: crate::shell_state::GridMeta) -> Vec<i64> {
        if grid.alt_screen {
            return Vec::new();
        }
        let oldest = grid.scrolled.saturating_sub(grid.history as i64);
        let newest = grid
            .scrolled
            .saturating_add(grid.screen_lines.saturating_sub(1) as i64);
        lock(&self.alert_lines).snapshot_for(grid.epoch, oldest, newest)
    }

    /// Drop the history of `term` and bring everything keyed to its lines in step, while the
    /// terminal lock is held: the marks and the inline graphics (`sync_stores`: the oldest line
    /// kept is now the first screen row), the selection and the mirrors the UI reads without the
    /// lock. Search matches are the view's (`Finder::clear_matches`).
    pub fn clear_scrollback(
        &self,
        term: &mut Term<Listener>,
    ) -> nekoterm_term_core::output::Cleared {
        let out = nekoterm_term_core::output::clear_scrollback(term);
        if matches!(out, nekoterm_term_core::output::Cleared::Lines(_)) {
            self.sync_stores(term);
            self.bump_selection(term);
            self.sync_term_state(term, true);
        }
        out
    }

    #[cfg(test)]
    pub fn new_for_test(wake: UnboundedSender<()>) -> Shared {
        Shared::new(80, 24, wake)
    }

    /// Start recording to `log` (replacing none: the caller stops the previous one first). Whatever
    /// the last log's notices and input state were, this one starts clean.
    pub fn attach_log(self: &Arc<Self>, log: nekoterm_core::log::SessionLog) {
        let weak = Arc::downgrade(self);
        log.on_change(Arc::new(move || {
            if let Some(s) = weak.upgrade() {
                s.notify.mark();
            }
        }));
        self.gate.reset();
        if self.screen_only.load(Ordering::Relaxed) {
            log.note(MOSH_LOG_FIRST);
        }
        let logs_input = log.logs_input();
        *lock(&self.log) = Some(ActiveLog {
            log,
            told: LogTold::default(),
        });
        self.log_stopped.store(false, Ordering::Release);
        // `log_input` is stored before `logging` (Release); readers load `logging` (Acquire) first.
        self.log_input.store(logs_input, Ordering::Release);
        self.logging.store(true, Ordering::Release);
    }

    /// Stop recording; the finished log is handed back to be flushed off the UI thread.
    pub fn detach_log(&self) -> Option<nekoterm_core::log::SessionLog> {
        self.logging.store(false, Ordering::Release);
        self.log_input.store(false, Ordering::Release);
        lock(&self.log).take().map(|a| a.log)
    }

    /// The live log handle's file and state (`None`: not logging).
    pub fn log_snapshot(&self) -> Option<(std::path::PathBuf, nekoterm_core::log::LogState)> {
        lock(&self.log)
            .as_ref()
            .map(|a| (a.log.path(), a.log.state()))
    }

    /// Read-only check, before the input is sent (the terminal settings and the prompt are read as
    /// they are now), of whether typed input would be hidden if recorded (`streams::gate`).
    fn peek_typed_hidden(&self, session: &dyn Session) -> Option<bool> {
        if !lock(&self.log).as_ref().is_some_and(|a| a.log.logs_input()) {
            return None;
        }
        Some(self.gate.is_hidden(&self.facts(session)))
    }

    /// What is known about the session right now (the terminal settings and the telnet state).
    fn facts(&self, session: &dyn Session) -> crate::streams::gate::Facts {
        use crate::streams::gate::Facts;
        let kind = session.kind();
        let mut facts = Facts {
            kind,
            pty_hidden: session.input_hidden(),
            ..Default::default()
        };
        if kind == Some(nekoterm_core::stream::SessionKind::Telnet) {
            let st = lock(&self.stream);
            facts.remote_echo = st.negotiated.is_some_and(|n| n.remote_echo);
            facts.login_active = matches!(
                st.login,
                Some(
                    nekoterm_core::telnet::LoginState::Waiting
                        | nekoterm_core::telnet::LoginState::WaitingForEcho
                        | nekoterm_core::telnet::LoginState::Sending
                )
            );
        }
        facts
    }

    /// Record the decision made for input that was accepted for sending.
    fn log_typed(&self, decision: crate::streams::gate::Decision, data: &[u8]) {
        use crate::streams::gate::{Decision, MARKER};
        let guard = lock(&self.log);
        let Some(l) = guard.as_ref().map(|a| &a.log).filter(|l| l.logs_input()) else {
            return;
        };
        match decision {
            Decision::Log => l.input(data),
            Decision::Hidden { first: true } => l.note(MARKER),
            Decision::Hidden { first: false } => {}
        }
    }

    pub fn title(&self) -> Option<String> {
        lock(&self.title).clone()
    }

    /// Apply a pre-scanned, pre-decoded event at the current cursor position under `term`.
    fn graphics_event_prepared(
        &self,
        processor: &mut Processor,
        term: &mut Term<Listener>,
        ev: PreparedGraphics,
        session: &dyn Session,
    ) {
        if !self.terminal_graphics.load(Ordering::Acquire) {
            return;
        }
        let meta = crate::shell_state::GridMeta::from_term(term);
        let cursor = term.grid().cursor.point;
        let line_id = meta.scrolled.saturating_add(i64::from(cursor.line.0));
        let col = u32::try_from(cursor.column.0).unwrap_or(u32::MAX);
        let pcur = PlacementCursor {
            line_id,
            screen_top_line: meta.scrolled,
            col,
            screen_cols: self.cols.load(Ordering::Relaxed).max(1),
            screen_rows: self.rows.load(Ordering::Relaxed).max(1),
            cell_w_px: self.cell_w_px.load(Ordering::Relaxed).max(1),
            cell_h_px: self.cell_h_px.load(Ordering::Relaxed).max(1),
            alt_screen: meta.alt_screen,
        };
        let outcome = {
            let mut g = lock(&self.graphics);
            let oldest = meta.scrolled.saturating_sub(meta.history as i64);
            g.sync(meta.epoch, meta.alt_screen, meta.alt_screen_epoch, oldest);
            g.apply_prepared(ev, pcur)
        };
        if outcome.move_cursor_down_rows > 0 {
            let ind = b"\x1bD".repeat(outcome.move_cursor_down_rows as usize);
            processor.advance(term, &ind);
        }
        if let Some(ack) = outcome.ack {
            session.write(&ack);
        }
    }

    /// An event of shell integration found in the output: apply it to what the emulator has
    /// parsed so far (the caller holds the terminal lock and has fed everything up to it).
    fn shell_event(&self, term: &Term<Listener>, ev: ShellEvent, session: &dyn Session) {
        match ev {
            ShellEvent::Cwd(w) => {
                // Which program is in the foreground now: the report is shown only while it is.
                let group = session
                    .local_pid()
                    .and_then(nekoterm_core::platform::foreground_group);
                let new = crate::shell_state::Reported { dir: w, group };
                let mut st = lock(&self.shell);
                // The same directory again (a prompt hook sends it every time) is not a change.
                if st.cwd.as_ref() != Some(&new) {
                    st.cwd = Some(new);
                    self.shell_dirty.store(true, Ordering::SeqCst);
                }
            }
            ShellEvent::Mark { kind, exit } => {
                use nekoterm_core::shell_integration::marks::{MarkKind, MarkTransition};
                if matches!(kind, MarkKind::PromptStart | MarkKind::CommandStart) {
                    self.prompt_mark.store(true, Ordering::SeqCst);
                }
                self.integration_seen.store(true, Ordering::Release);
                if kind == MarkKind::OutputStart {
                    self.command_seen.store(true, Ordering::Release);
                }
                let armed = self.fleet_capture_armed.load(Ordering::Acquire);
                let mut st = lock(&self.shell);
                let transition = st.mark_with_transition(term, kind, exit);
                self.command_started_seq
                    .store(st.last_started_seq(), Ordering::Release);
                self.orphan_end_seq
                    .store(st.last_orphan_end_seq(), Ordering::Release);
                let finished_status = matches!(
                    transition,
                    MarkTransition::CommandFinished { .. }
                        | MarkTransition::OrphanCommandEnd { .. }
                );
                if finished_status {
                    self.shell_status_dirty.store(true, Ordering::Release);
                }
                // The hidden decision is taken once, for both captures.
                let command_mark = matches!(
                    transition,
                    MarkTransition::CommandStarted { .. } | MarkTransition::CommandFinished { .. }
                );
                let hidden = (armed || command_mark) && self.gate.is_hidden(&self.facts(session));
                let flight = match transition {
                    MarkTransition::CommandStarted { command_seq } => {
                        Some(crate::flight_recorder::FlightMark::Started {
                            seq: command_seq,
                            command: (!hidden).then(|| st.command_for_seq(command_seq)).flatten(),
                            hidden,
                        })
                    }
                    MarkTransition::CommandFinished {
                        command_seq,
                        exit,
                        duration,
                    } => {
                        // The grid is never read while input is hidden.
                        let output = (!hidden)
                            .then(|| {
                                st.output_text_for_seq(
                                    term,
                                    command_seq,
                                    crate::flight_recorder::CAPTURE_BYTES,
                                    crate::flight_recorder::CAPTURE_LINES,
                                )
                            })
                            .flatten();
                        let truncated = output.as_ref().is_some_and(|o| o.1);
                        Some(crate::flight_recorder::FlightMark::Finished {
                            seq: command_seq,
                            exit,
                            duration_ms: duration.map(|d| d.as_millis() as u64),
                            output: output.map(|o| o.0),
                            truncated,
                            hidden,
                        })
                    }
                    _ => None,
                };
                if let Some(mark) = flight {
                    self.push_flight_mark(mark);
                    self.notify.mark();
                }
                if armed {
                    let fleet_ev = match transition {
                        MarkTransition::CommandStarted { command_seq } => {
                            let command = if hidden {
                                None
                            } else {
                                st.command_for_seq(command_seq)
                            };
                            Some(crate::ui::fleet_diff::FleetMarkEvent::CommandStarted {
                                command_seq,
                                command,
                                hidden,
                                timestamp_ms: crate::stats::now_ns() / 1_000_000,
                            })
                        }
                        MarkTransition::CommandFinished {
                            command_seq,
                            exit,
                            duration,
                        } => {
                            let duration_ms = duration.map(|d| d.as_millis() as u64);
                            if hidden {
                                // Defense in depth: NEVER read grid cells when input is hidden.
                                Some(crate::ui::fleet_diff::FleetMarkEvent::CommandFinished {
                                    command_seq,
                                    exit_code: exit,
                                    duration_ms,
                                    output: None,
                                    truncated: false,
                                    hidden: true,
                                })
                            } else {
                                let (output, truncated) = match st.output_text_for_seq(
                                    term,
                                    command_seq,
                                    crate::ui::fleet_diff::MAX_OUTPUT_BYTES,
                                    crate::ui::fleet_diff::MAX_OUTPUT_LINES,
                                ) {
                                    Some((text, trunc)) => (Some(text), trunc),
                                    None => (None, false),
                                };
                                Some(crate::ui::fleet_diff::FleetMarkEvent::CommandFinished {
                                    command_seq,
                                    exit_code: exit,
                                    duration_ms,
                                    output,
                                    truncated,
                                    hidden: false,
                                })
                            }
                        }
                        MarkTransition::OrphanCommandEnd { orphan_seq, exit } => {
                            Some(crate::ui::fleet_diff::FleetMarkEvent::OrphanCommandEnd {
                                orphan_seq,
                                exit_code: exit,
                                hidden,
                            })
                        }
                        MarkTransition::None | MarkTransition::PromptStarted => None,
                    };
                    drop(st);
                    if (fleet_ev.is_some_and(|ev| self.push_fleet_mark(ev))) || finished_status {
                        self.notify.mark();
                    }
                } else {
                    drop(st);
                    if finished_status {
                        self.notify.mark();
                    }
                }
            }
            ShellEvent::Notification { title, body } => {
                self.push_notification(title, body);
            }
        }
    }

    /// Record a bell event (from emulator `BEL` or alert trigger) and wake the UI.
    pub fn ring_bell(&self) {
        self.bell.store(true, Ordering::SeqCst);
        self.bell_seq.fetch_add(1, Ordering::SeqCst);
        self.notify.mark();
    }

    /// Queue a message from NekoTerm for the tab's notice bar and wake the UI.
    pub fn push_notice(&self, text: String) {
        if text.is_empty() {
            return;
        }
        {
            let mut n = lock(&self.notices);
            if n.len() >= 50 {
                n.remove(0);
            }
            n.push(text);
        }
        self.notify.mark();
    }

    /// Mark in-band asks closed and immediately answer any pending asks with `Skip`.
    pub fn close_inband(&self) {
        self.inband_closed.store(true, Ordering::SeqCst);
        self.skip_pending_inband_asks();
    }

    /// Queue a file-collision question from `DirSink::on_ask` and wake the UI.
    pub fn push_inband_ask(&self, req: nekoterm_core::inband::AskRequest) {
        if self.inband_closed.load(Ordering::SeqCst) {
            req.answer(nekoterm_core::inband::AskAnswer::Skip);
            return;
        }
        lock(&self.inband_queue).push_back(SharedInband::Ask(req));
        if self.inband_closed.load(Ordering::SeqCst) {
            self.skip_pending_inband_asks();
            return;
        }
        self.notify.mark();
    }

    /// Answer any queued collision questions with `Skip` while preserving queued transfer events.
    pub fn skip_pending_inband_asks(&self) {
        let mut asks = Vec::new();
        {
            let mut q = lock(&self.inband_queue);
            let mut kept = std::collections::VecDeque::with_capacity(q.len());
            for item in q.drain(..) {
                match item {
                    SharedInband::Ask(req) => asks.push(req),
                    msg @ SharedInband::Msg(_) => kept.push_back(msg),
                }
            }
            *q = kept;
        }
        for req in asks {
            req.answer(nekoterm_core::inband::AskAnswer::Skip);
        }
    }
}

/// Receives events from the emulator (called on the parser thread).
#[derive(Clone)]
pub struct Listener {
    session: Arc<dyn Session>,
    shared: Arc<Shared>,
    /// Swappable so a live theme change reaches OSC colour queries too.
    theme: Arc<Mutex<Arc<Theme>>>,
}

impl Listener {
    fn mark_dirty(&self) {
        self.shared.notify.mark();
    }

    #[cfg(test)]
    pub(crate) fn dummy_for_test(cols: u16, rows: u16) -> Self {
        struct NoopSession;
        impl Session for NoopSession {
            fn write(&self, _data: &[u8]) {}
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
        }
        let (tx, _rx) = futures::channel::mpsc::unbounded();
        Listener {
            session: Arc::new(NoopSession),
            shared: Arc::new(Shared::new(cols, rows, tx)),
            theme: Arc::new(Mutex::new(Arc::new(Theme::default()))),
        }
    }
}

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::PtyWrite(s) => self.session.write(s.as_bytes()),
            TermEvent::Title(t) => {
                *lock(&self.shared.title) = Some(t);
                self.shared.title_dirty.store(true, Ordering::SeqCst);
                self.mark_dirty();
            }
            TermEvent::ResetTitle => {
                *lock(&self.shared.title) = None;
                self.shared.title_dirty.store(true, Ordering::SeqCst);
                self.mark_dirty();
            }
            TermEvent::ColorRequest(idx, format) => {
                let theme = lock(&self.theme).clone();
                let rgb = color_for_request(&theme, idx);
                self.session.write(format(rgb).as_bytes());
            }
            TermEvent::TextAreaSizeRequest(format) => {
                let size = WindowSize {
                    num_cols: self.shared.cols.load(Ordering::Relaxed),
                    num_lines: self.shared.rows.load(Ordering::Relaxed),
                    cell_width: 0,
                    cell_height: 0,
                };
                self.session.write(format(size).as_bytes());
            }
            TermEvent::Bell => {
                self.shared.ring_bell();
            }
            TermEvent::ClipboardStore(ClipboardType::Clipboard, text) => {
                self.shared.push_clipboard(text);
            }
            // ClipboardLoad is ALWAYS refused: never leak local clipboard contents to remote servers.
            TermEvent::ClipboardLoad(_, _) => {}
            TermEvent::CursorBlinkingChange => {
                self.mark_dirty();
            }
            // Primary selection writes and mouse-cursor hints are not acted on.
            _ => {}
        }
    }
}

fn color_for_request(theme: &Theme, idx: usize) -> Rgb {
    match idx {
        0..=255 => theme.indexed(idx as u8),
        257 => theme.background,
        258 => theme.cursor,
        _ => theme.foreground,
    }
}

struct Dims {
    cols: usize,
    lines: usize,
}

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// The emulator of a session that ended, handed to its successor (see `history`).
pub type Carried = Arc<FairMutex<Term<Listener>>>;

/// Minimum scrollback advancement between automatic flood-time compactions.
const COMPACT_SCROLL_INTERVAL: u64 = 2_000;
/// Only ask the system allocator to return pages when compaction freed at least 1 MiB.
pub(crate) const COMPACT_TRIM_THRESHOLD_BYTES: usize = 1024 * 1024;

/// Compact scrollback history rows in `term` (including primary scrollback when `ALT_SCREEN` is
/// active) and trim excess unused storage cache rows. Returns approximate heap bytes freed.
pub fn compact_scrollback_term(term: &FairMutex<Term<Listener>>) -> usize {
    let mut guard = term.lock();
    guard.compact_scrollback()
}

/// One emulated terminal plus the session behind it.
pub struct Terminal {
    pub term: Arc<FairMutex<Term<Listener>>>,
    pub session: Arc<dyn Session>,
    pub shared: Arc<Shared>,
    size: (u16, u16),
    theme: Arc<Mutex<Arc<Theme>>>,
    /// The grid started with the text of an earlier session (see `history`).
    carried: bool,
    /// A Mosh session: the server sends screens, not a stream, so there is nothing to scroll back to and it does
    /// not speak the kitty keyboard protocol.
    screen_only: bool,
}

/// Emulator options that can change while the terminal runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmuOptions {
    pub scrollback_lines: usize,
    pub cursor_shape: CursorShape,
    pub cursor_blink: bool,
    pub osc52: crate::osc52::Osc52Mode,
}

impl Default for EmuOptions {
    fn default() -> Self {
        EmuOptions {
            scrollback_lines: SCROLLBACK_LINES,
            cursor_shape: CursorShape::Block,
            cursor_blink: false,
            osc52: crate::osc52::Osc52Mode::Write,
        }
    }
}

/// The first line of a session log of a Mosh session.
pub const MOSH_LOG_FIRST: &str = "Mosh: lines that scrolled by may be missing";

/// What the Mosh client sets first: its screens carry no cursor key mode of their own.
const SCREEN_ONLY_FIRST: &[u8] = b"\x1b[?1h";

impl EmuOptions {
    /// [`EmuOptions::config`] for a session that shows screens only ([`Terminal::screen_only`]).
    fn config_for(self, screen_only: bool) -> Config {
        let mut c = self.config();
        if screen_only {
            c.scrolling_history = 0;
            c.kitty_keyboard = false;
        }
        c
    }

    /// Cap so a typo in the settings cannot allocate gigabytes.
    pub fn config(self) -> Config {
        Config {
            scrolling_history: self.scrollback_lines.min(1_000_000),
            default_cursor_style: CursorStyle {
                shape: self.cursor_shape,
                blinking: self.cursor_blink,
            },
            kitty_keyboard: true,
            osc52: match self.osc52 {
                crate::osc52::Osc52Mode::Off => Osc52::Disabled,
                crate::osc52::Osc52Mode::Write => Osc52::OnlyCopy,
            },
            ..Config::default()
        }
    }
}

impl Terminal {
    /// Wire a connected session to a new emulator and start the parser thread.
    /// The returned receiver yields one `()` whenever the screen went from
    /// "seen by the UI" to "changed".
    #[cfg(test)]
    pub fn start(
        connected: Connected,
        cols: u16,
        rows: u16,
        theme: Arc<Theme>,
    ) -> Result<(Terminal, UnboundedReceiver<()>), String> {
        Terminal::start_logged(connected, cols, rows, theme, EmuOptions::default(), None)
    }

    /// Start the emulator on a connected session with scrollback and cursor shape from `opts`, and a
    /// session log that is attached before the first byte is read (so the log holds everything the
    /// tab shows).
    #[cfg(test)]
    pub fn start_logged(
        connected: Connected,
        cols: u16,
        rows: u16,
        theme: Arc<Theme>,
        opts: EmuOptions,
        log: Option<nekoterm_core::log::SessionLog>,
    ) -> Result<(Terminal, UnboundedReceiver<()>), String> {
        Terminal::start_carrying(connected, cols, rows, theme, opts, log, None)
    }

    /// [`Terminal::start_logged`], taking over the text of `carry` (the emulator of the session
    /// this one replaces: a reconnect) with a marker line under it, see `history`.
    #[cfg(test)]
    pub fn start_carrying(
        connected: Connected,
        cols: u16,
        rows: u16,
        theme: Arc<Theme>,
        opts: EmuOptions,
        log: Option<nekoterm_core::log::SessionLog>,
        carry: Option<Carried>,
    ) -> Result<(Terminal, UnboundedReceiver<()>), String> {
        Self::start_carrying_with_graphics(connected, cols, rows, theme, opts, log, carry, true)
    }

    /// [`Terminal::start_carrying`], initializing `ui.terminal_graphics` before the parser thread
    /// starts so disabled graphics never decode or ACK early arrivals.
    #[allow(clippy::too_many_arguments)]
    pub fn start_carrying_with_graphics(
        connected: Connected,
        cols: u16,
        rows: u16,
        theme: Arc<Theme>,
        opts: EmuOptions,
        log: Option<nekoterm_core::log::SessionLog>,
        carry: Option<Carried>,
        terminal_graphics: bool,
    ) -> Result<(Terminal, UnboundedReceiver<()>), String> {
        let theme = Arc::new(Mutex::new(theme));
        let (wake, wake_rx) = unbounded();
        let shared = Arc::new(Shared::new(cols, rows, wake));
        shared
            .terminal_graphics
            .store(terminal_graphics, Ordering::Release);
        let local = matches!(
            connected.session.kind(),
            None | Some(nekoterm_core::stream::SessionKind::Pty)
        );
        shared.resize_quiet_ns.store(
            crate::tab_activity::resize_quiet_ns(local),
            Ordering::Relaxed,
        );
        let screen_only =
            connected.session.kind() == Some(nekoterm_core::stream::SessionKind::Mosh);
        shared.screen_only.store(screen_only, Ordering::Relaxed);
        if let Some(l) = log {
            shared.attach_log(l);
        }
        let listener = Listener {
            session: connected.session.clone(),
            shared: shared.clone(),
            theme: theme.clone(),
        };
        let config = opts.config_for(screen_only);
        let dims = Dims {
            cols: usize::from(cols),
            lines: usize::from(rows),
        };
        let mut fresh = Term::new(config, &dims, listener.clone());
        let carried = carry.is_some();
        if let Some(old) = carry {
            // The old emulator no longer parses (its session was closed first); a lock held by
            // its last batch is waited for. The marker line comes with the first output.
            crate::history::carry_grid(&mut old.lock(), &mut fresh, opts.config_for(screen_only));
        }
        if screen_only {
            let mut first: Processor = Processor::new();
            first.advance(&mut fresh, SCREEN_ONLY_FIRST);
        }
        shared
            .mode_bits
            .store(fresh.mode().bits(), Ordering::Relaxed);
        let initial_scrolled = fresh.grid().scrolled_lines();
        let term = Arc::new(FairMutex::new(fresh));

        let events = connected.events;
        let thread_term = term.clone();
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("term-parse".into())
            .spawn(move || {
                parse_loop(
                    events,
                    thread_term,
                    thread_shared,
                    listener,
                    carried,
                    initial_scrolled,
                )
            })
            .map_err(|e| format!("could not start parser thread: {e}"))?;

        Ok((
            Terminal {
                term,
                session: connected.session,
                shared,
                size: (cols, rows),
                theme,
                carried,
                screen_only,
            },
            wake_rx,
        ))
    }

    /// Is what is typed into this terminal right now hidden (a no-echo password, a password
    /// prompt)? The same answer the session log's gate gives, asked whether or not a log runs.
    pub fn input_hidden_now(&self) -> bool {
        self.shared
            .gate
            .is_hidden(&self.shared.facts(&*self.session))
    }

    /// Does the terminal itself hide what is typed right now (echo off)? Not the prompt text:
    /// broadcast typing goes by this, where a wrong "yes" drops keys from other panes.
    pub fn input_echo_off_now(&self) -> bool {
        self.shared
            .gate
            .echo_off(&self.shared.facts(&*self.session))
    }

    /// Record bytes written to the session as input for `prod_shield::TypedLine`: typed keys and
    /// every other write that can end a line (toolbar text, quick commands, AI Run).
    pub fn note_input(&self, data: &[u8]) {
        self.note_input_as(data, self.input_hidden_now());
    }

    /// `note_input` with the answer to "is the input hidden" taken by the caller before it wrote
    /// (the program's reply to the write can change it). Hidden means the terminal does not echo,
    /// or the prompt text asks for a password (ConPTY and SSH password prompts).
    fn note_input_as(&self, data: &[u8], hidden: bool) {
        lock(&self.shared.typed_line).input(
            data,
            crate::stats::now_ns(),
            self.shared.output_batches.load(Ordering::Relaxed),
            hidden,
        );
    }

    /// What the user typed that the screen may not show yet (`prod_shield::TypedLine::pending`).
    pub fn pending_input(&self) -> crate::prod_shield::Pending {
        lock(&self.shared.typed_line).pending(
            self.shared.output_batches.load(Ordering::Relaxed),
            crate::stats::now_ns(),
        )
    }

    /// Current terminal mode flags, read lock-free from the mirrored atomic.
    pub fn mode(&self) -> TermMode {
        TermMode::from_bits_truncate(self.shared.mode_bits.load(Ordering::Relaxed))
    }

    /// Paste `text` the way this terminal's program asked for it: wrapped in `ESC [ 200 ~` ...
    /// `ESC [ 201 ~` when it turned bracketed paste on, bare otherwise. The whole paste is ONE
    /// write, so the start marker, the text and the end marker can never be split from each other
    /// on the way to a session (a lone ESC in front of a shell's read can be taken as the Escape key).
    pub fn paste(&self, text: &str) {
        let bracketed = self.mode().contains(TermMode::BRACKETED_PASTE);
        self.type_input(&crate::view::paste_bytes(text, bracketed));
    }

    /// What the user typed (keys, committed text, paste): written to the session, and to the session
    /// log when it logs typed input (off unless the user asked, see `LogConfig::log_input`). Replies
    /// the emulator generates itself and mouse reports go through `session.write` and are not "typed".
    pub fn type_input(&self, data: &[u8]) {
        // Snapshot the current output line and peek before sending (terminal settings change once
        // the program reads the input), without mutating `InputGate`. Commit the gate state and
        // write to the log only if the session accepted the input, and only against that same
        // line generation so a fast password prompt arriving on `term-parse` is never wiped.
        // What is typed while the terminal does not echo (a password prompt) is never recorded.
        // Recorded only when the session took the input (below), judged before the write.
        let hidden_now = self.input_hidden_now();
        let snap = self.shared.gate.snapshot();
        let hidden = (self.shared.logging.load(Ordering::Acquire)
            && self.shared.log_input.load(Ordering::Acquire))
        .then(|| self.shared.peek_typed_hidden(&*self.session))
        .flatten();
        if self.session.typed(data) {
            self.note_input_as(data, hidden_now);
            if let Some(hidden) = hidden {
                let d = self.shared.gate.commit_at(hidden, data, snap);
                self.shared.log_typed(d, data);
            } else {
                // No log decided (and so told the gate): Enter must still answer a password prompt.
                self.shared.gate.typed_at(data, snap);
            }
        }
    }

    /// Swap the palette used for OSC colour queries.
    pub fn set_theme(&self, theme: Arc<Theme>) {
        *lock(&self.theme) = theme;
    }

    /// Update active trigger rules for background notify/bell matching.
    pub fn set_triggers(&self, matcher: Arc<nekoterm_store::triggers::TriggerMatcher>) {
        let has_alerts = matcher.has_alerts();
        *lock(&self.shared.triggers) = matcher;
        self.shared
            .has_alert_triggers
            .store(has_alerts, Ordering::Release);
    }

    /// Apply scrollback length and default cursor shape to the running emulator.
    pub fn set_options(&self, opts: EmuOptions) {
        {
            let mut term = self.term.lock();
            term.set_options(opts.config_for(self.screen_only));
            self.shared.sync_stores(&term);
            self.shared.sync_term_state(&term, true);
        }
        self.shared.notify.mark();
    }

    /// See the field of the same name.
    pub fn screen_only(&self) -> bool {
        self.screen_only
    }

    /// This terminal holds text worth handing to a successor: it printed something, or it started
    /// with an earlier session's.
    pub fn has_text(&self) -> bool {
        self.carried || self.shared.bytes.load(Ordering::Relaxed) > 0
    }

    /// Current size in columns and rows.
    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    /// Compact trailing empty cells in scrollback rows and trim excess storage cache rows.
    /// Returns approximate heap bytes freed.
    #[cfg(test)]
    pub fn compact_scrollback(&self) -> usize {
        compact_scrollback_term(&self.term)
    }

    /// Resize the emulator and the session. No-op when nothing changed.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (cols, rows) == self.size {
            return;
        }
        self.size = (cols, rows);
        // The repaint that follows (ConPTY redraws the screen) is not activity.
        self.shared
            .resized_ns
            .store(activity_now_ns(&self.shared), Ordering::SeqCst);
        self.shared.cols.store(cols, Ordering::Relaxed);
        self.shared.rows.store(rows, Ordering::Relaxed);
        if self.shared.casting.load(Ordering::Acquire)
            && let Some(rec) = lock(&self.shared.asciinema).as_mut()
        {
            rec.record_resize(cols, rows, Instant::now());
        }
        {
            let mut term = self.term.lock();
            // Reflow renumbers lines: note where the marks and primary graphics are, resize, put them back.
            let alt = term
                .mode()
                .contains(alacritty_terminal::term::TermMode::ALT_SCREEN);
            let anchors = lock(&self.shared.shell).anchors(&term);
            let gfx_anchors = if !alt {
                let lines = lock(&self.shared.graphics).primary_anchor_lines();
                crate::shell_state::LineAnchors::capture(&term, &lines)
            } else {
                None
            };
            let alert_anchors = if !alt {
                let lines = lock(&self.shared.alert_lines).lines_vec();
                crate::shell_state::LineAnchors::capture(&term, &lines)
            } else {
                None
            };
            let ts_anchors = if !alt && self.shared.track_line_timestamps.load(Ordering::Relaxed) {
                let lines = lock(&self.shared.line_timestamps).lines_vec();
                if lines.is_empty() {
                    None
                } else {
                    crate::shell_state::LineAnchors::capture(&term, &lines)
                }
            } else {
                None
            };
            term.resize(Dims {
                cols: usize::from(cols),
                lines: usize::from(rows),
            });
            {
                let mut shell = lock(&self.shared.shell);
                match anchors {
                    Some(a) => shell.restore(&term, a),
                    // A full-screen program is shown: the primary screen cannot be read, so the
                    // marks (taken before it started) cannot be carried over the resize.
                    None if alt => shell.marks.clear(),
                    None => {}
                }
            }
            {
                let mut g = lock(&self.shared.graphics);
                g.clear_alt_placements();
                if let Some(ga) = gfx_anchors {
                    let resolved = ga.resolve(&term);
                    g.remap_primary_anchors(|old| resolved.get(&old).copied().flatten());
                } else if alt {
                    // A full-screen program is shown: the primary screen cannot be read, so the
                    // primary image anchors cannot be carried over the resize.
                    g.remap_primary_anchors(|_| None);
                }
            }
            {
                let mut al = lock(&self.shared.alert_lines);
                if let Some(aa) = alert_anchors {
                    let resolved = aa.resolve(&term);
                    al.remap(|old| resolved.get(&old).copied().flatten());
                } else if alt {
                    al.clear();
                }
            }
            if self.shared.track_line_timestamps.load(Ordering::Relaxed) {
                let mut ts = lock(&self.shared.line_timestamps);
                if let Some(ta) = ts_anchors {
                    let resolved = ta.resolve(&term);
                    ts.remap(|old| resolved.get(&old).copied().flatten());
                } else if alt {
                    ts.clear();
                }
            }
            self.shared.sync_stores(&term);
            self.shared.sync_term_state(&term, true);
        }
        self.session.resize(cols, rows);
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.shared.close_inband();
        self.session.close();
    }
}

/// The parser thread: takes frames off the session in batches, parses them
/// into the emulator holding its lock for at most [`MAX_LOCK_HOLD`] at a time,
/// then tells the UI. Ends when the session reports its end.
fn parse_loop(
    mut events: Box<dyn crate::session::EventSource>,
    term: Arc<FairMutex<Term<Listener>>>,
    shared: Arc<Shared>,
    listener: Listener,
    carried: bool,
    mut last_compacted_scrolled: u64,
) {
    let mut parser = Parser::new(listener.session.clone());
    // A session that replaces an earlier one marks the join when it first prints, not before: one
    // that fails at once leaves no marker behind.
    let mut marker_due = carried;
    let mut batch: Vec<(Bytes, bool)> = Vec::new();
    let mut end: Option<SessionEnd> = None;
    // Whether the output changes the screen (`tab_activity`), kept across reads.
    let mut scan = crate::tab_activity::ContentScan::default();
    let mut alert_scan = LineAlertScanner::default();
    let mut content = false;
    // This session's start (a new tab or a reconnect: each has its own parser thread).
    let mut start = crate::tab_activity::StartQuiet::new(crate::tab_activity::mono_ns());
    while end.is_none() {
        let first = events.recv();
        let matcher = shared
            .has_alert_triggers
            .load(Ordering::Acquire)
            .then(|| lock(&shared.triggers).clone());
        if matcher.is_none() {
            alert_scan.reset();
        }
        let mut batch_alerts = 0usize;
        let mut batch_newlines = 0usize;
        let mut batch_alert_nl_offsets: Vec<usize> = Vec::new();
        match first {
            Some(SessionEvent::End(e)) => end = Some(e),
            None => break,
            Some(ev) => {
                take_event(
                    ev,
                    &mut batch,
                    &shared,
                    &*listener.session,
                    &mut scan,
                    &mut content,
                    matcher.as_deref(),
                    &mut alert_scan,
                    &mut batch_alerts,
                    &mut batch_newlines,
                    &mut batch_alert_nl_offsets,
                );
            }
        }
        // Whatever else is already waiting goes into the same lock acquisition.
        let mut total: usize = batch.iter().map(|(b, _)| b.len()).sum();
        while end.is_none() && total < BATCH_BYTES {
            match events.try_recv() {
                Some(SessionEvent::End(e)) => end = Some(e),
                Some(ev) => {
                    total += take_event(
                        ev,
                        &mut batch,
                        &shared,
                        &*listener.session,
                        &mut scan,
                        &mut content,
                        matcher.as_deref(),
                        &mut alert_scan,
                        &mut batch_alerts,
                        &mut batch_newlines,
                        &mut batch_alert_nl_offsets,
                    )
                }
                None => break,
            }
        }
        if shared.logging.load(Ordering::Acquire) {
            tell_log_trouble(&shared);
        }
        if !batch.is_empty() {
            if std::mem::take(&mut marker_due) {
                let (h, m) = crate::clock::local_hour_minute();
                let mut guard = term.lock();
                crate::history::write_marker(&mut guard, &crate::history::marker_text(h, m));
                shared.sync_term_state(&guard, true);
            }
            parse_batch(
                &mut parser,
                &term,
                &shared,
                &batch,
                &mut last_compacted_scrolled,
                &batch_alert_nl_offsets,
                batch_newlines,
            );
            shared.bytes.fetch_add(total as u64, Ordering::Relaxed);
            shared
                .last_parse_ns
                .store(crate::stats::now_ns(), Ordering::Relaxed);
            shared.output_batches.fetch_add(1, Ordering::Relaxed);
            batch.clear();
            note_activity(&shared, &mut start, std::mem::take(&mut content));
            listener.mark_dirty();
        }
    }
    *lock(&shared.end) = Some(end.unwrap_or(SessionEnd::ClosedByRemote));
    shared.exited.store(true, Ordering::SeqCst);
    listener.mark_dirty();
    let freed = compact_scrollback_term(&term);
    if freed >= COMPACT_TRIM_THRESHOLD_BYTES {
        crate::alloc_tuning::trim();
    }
}

fn activity_now_ns(#[cfg_attr(not(test), allow(unused_variables))] shared: &Shared) -> u64 {
    let now = crate::tab_activity::mono_ns();
    #[cfg(test)]
    let now = now.saturating_add(shared.test_clock_advance_ns.load(Ordering::Relaxed));
    now
}

/// The batch just parsed changed the screen (`content`): that is activity for the tab, unless it
/// is part of the session's start (`start`, until the first prompt mark) or came within the quiet
/// time after a resize (the repaint the program or ConPTY sends then).
fn note_activity(shared: &Shared, start: &mut crate::tab_activity::StartQuiet, content: bool) {
    use crate::tab_activity::in_resize_quiet;
    let now = activity_now_ns(shared);
    let prompt = shared.prompt_mark.swap(false, Ordering::SeqCst);
    let after_start = start.batch(now, prompt);
    let quiet = in_resize_quiet(
        now,
        shared.resized_ns.load(Ordering::SeqCst),
        shared.resize_quiet_ns.load(Ordering::Relaxed),
    );
    if content && after_start && !quiet {
        shared.activity.store(true, Ordering::SeqCst);
    }
}

const MAX_ALERT_LINE_BYTES: usize = 4096;
const MAX_ALERTS_PER_BATCH: usize = 64;
const MAX_QUEUED_TRIGGER_ALERTS: usize = 32;

#[derive(Clone, Copy, Default)]
enum AnsiStripState {
    #[default]
    Normal,
    Esc,
    EscCharset,
    Csi,
    Osc,
    OscEsc,
}

/// Strips ANSI/OSC control sequences from terminal output and matches complete lines against
/// active alert triggers without allocating when disabled.
#[derive(Default)]
struct LineAlertScanner {
    state: AnsiStripState,
    line: Vec<u8>,
}

impl LineAlertScanner {
    fn reset(&mut self) {
        self.state = AnsiStripState::Normal;
        self.line.clear();
    }

    fn feed(
        &mut self,
        bytes: &[u8],
        matcher: &nekoterm_store::triggers::TriggerMatcher,
        budget: &mut usize,
        newlines: &mut usize,
        on_match: &mut impl FnMut(nekoterm_store::triggers::AlertMatch, usize),
    ) {
        for &b in bytes {
            match self.state {
                AnsiStripState::Normal => match b {
                    0x1b => self.state = AnsiStripState::Esc,
                    b'\n' => {
                        let nl_idx = *newlines;
                        if *budget < MAX_ALERTS_PER_BATCH && !self.line.is_empty() {
                            let text = String::from_utf8_lossy(&self.line);
                            for m in matcher.alert_matches(&text) {
                                if *budget >= MAX_ALERTS_PER_BATCH {
                                    break;
                                }
                                *budget += 1;
                                on_match(m, nl_idx);
                            }
                        }
                        *newlines = newlines.saturating_add(1);
                        self.line.clear();
                    }
                    b'\r' | 0x00..=0x08 | 0x0b..=0x1a | 0x1c..=0x1f | 0x7f => {}
                    _ => {
                        if self.line.len() < MAX_ALERT_LINE_BYTES {
                            self.line.push(b);
                        }
                    }
                },
                AnsiStripState::Esc => {
                    self.state = match b {
                        b'[' => AnsiStripState::Csi,
                        b']' | b'P' | b'_' | b'^' | b'X' => AnsiStripState::Osc,
                        b'(' | b')' | b'*' | b'+' => AnsiStripState::EscCharset,
                        _ => AnsiStripState::Normal,
                    };
                }
                AnsiStripState::EscCharset => {
                    self.state = AnsiStripState::Normal;
                }
                AnsiStripState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        self.state = AnsiStripState::Normal;
                    }
                }
                AnsiStripState::Osc => match b {
                    0x07 => self.state = AnsiStripState::Normal,
                    0x1b => self.state = AnsiStripState::OscEsc,
                    _ => {}
                },
                AnsiStripState::OscEsc => {
                    self.state = if b == b'\\' {
                        AnsiStripState::Normal
                    } else if b == 0x1b {
                        AnsiStripState::OscEsc
                    } else {
                        AnsiStripState::Osc
                    };
                }
            }
        }
    }
}

/// One event off the session: output is logged (when this tab logs) and parsed; echo and NekoTerm's own
/// notices are parsed but never logged as output; a state change updates the tab's status.
#[allow(clippy::too_many_arguments)]
fn take_event(
    ev: SessionEvent,
    batch: &mut Vec<(Bytes, bool)>,
    shared: &Shared,
    session: &dyn Session,
    scan: &mut crate::tab_activity::ContentScan,
    content: &mut bool,
    matcher: Option<&nekoterm_store::triggers::TriggerMatcher>,
    alert_scan: &mut LineAlertScanner,
    batch_alerts: &mut usize,
    batch_newlines: &mut usize,
    batch_alert_nl_offsets: &mut Vec<usize>,
) -> usize {
    match ev {
        SessionEvent::Output(b) => {
            // Echo of our own typing (below) is never activity; output that changes the screen is.
            *content |= scan.feed(&b);
            if let Some(m) = matcher {
                alert_scan.feed(&b, m, batch_alerts, batch_newlines, &mut |hit, nl_idx| {
                    if batch_alert_nl_offsets.last() != Some(&nl_idx) {
                        batch_alert_nl_offsets.push(nl_idx);
                    }
                    if hit.bell {
                        shared.ring_bell();
                    }
                    if hit.notify {
                        let mut q = lock(&shared.trigger_alerts);
                        if q.len() < MAX_QUEUED_TRIGGER_ALERTS {
                            q.push(hit);
                        }
                    }
                    shared.notify.mark();
                });
            } else {
                *batch_newlines =
                    batch_newlines.saturating_add(b.iter().filter(|&&c| c == b'\n').count());
            }
            // The prompt text rule (`streams::gate`) is asked by the paste question and broadcast
            // typing as well as by the log, so the gate sees all output, logging or not.
            shared.gate.output(&b);
            if shared.logging.load(Ordering::Acquire)
                && let Some(a) = lock(&shared.log).as_ref()
            {
                a.log.output_bytes(b.clone());
            }
            if shared.casting.load(Ordering::Acquire) {
                let echo_off = shared.gate.is_hidden(&shared.facts(session));
                let hit_cap = lock(&shared.asciinema)
                    .as_mut()
                    .is_some_and(|rec| rec.record_output(&b, echo_off, Instant::now()));
                if hit_cap {
                    shared.push_notice(
                        "Terminal recording (.cast) reached the 64 MiB limit; further output is not recorded."
                            .into(),
                    );
                }
            }
            let n = b.len();
            batch.push((b, true));
            n
        }
        SessionEvent::Echo(b) => {
            *batch_newlines =
                batch_newlines.saturating_add(b.iter().filter(|&&c| c == b'\n').count());
            let n = b.len();
            batch.push((b, false));
            n
        }
        // NekoTerm's own voice never enters the grid (remote bytes could draw the same thing there):
        // it goes to the tab's notice bar, which only this program draws into.
        SessionEvent::Notice(t) => {
            shared.push_notice(t);
            0
        }
        SessionEvent::State(sc) => {
            lock(&shared.stream).apply(&sc);
            shared.stream_dirty.store(true, Ordering::SeqCst);
            shared.notify.mark();
            0
        }
        SessionEvent::Inband(msg) => {
            lock(&shared.inband_queue).push_back(SharedInband::Msg(msg));
            shared.notify.mark();
            0
        }
        SessionEvent::Tmux(msg) => {
            lock(&shared.tmux_queue).push_back(msg);
            shared.notify.mark();
            0
        }
        SessionEvent::End(_) => 0,
    }
}

/// What the user was already told about the current log, so each trouble is shown once.
#[derive(Debug, Default, PartialEq, Eq)]
struct LogTold {
    /// "Cannot keep up" (output dropped while the log runs).
    dropped: bool,
    /// The log stopped on an error.
    stopped: bool,
    /// The current rotation failure episode (reset when a rotation succeeds and the error clears).
    rotation: bool,
}

/// Decide which notices the log's current state calls for, and mark them told. A stop is always
/// told once, even after a rotation failure. A rotation failure (logging goes on in the current
/// file) is told once per episode; it ends when a poll sees the error cleared (a clear and a new
/// failure between two polls read as one episode, which only saves a repeated notice). Only a log that is still running
/// and lost output because the writer fell behind says "cannot keep up".
fn log_notices(
    told: &mut LogTold,
    stop: Option<&str>,
    rotation: Option<&str>,
    dropped_bytes: u64,
) -> Vec<String> {
    let mut out = Vec::new();
    if rotation.is_none() {
        told.rotation = false;
    } else if !told.rotation {
        told.rotation = true;
        if let Some(e) = rotation {
            out.push(format!(
                "Session log could not be rotated ({e}); still writing to the current file."
            ));
        }
    }
    if let Some(e) = stop {
        if !told.stopped {
            told.stopped = true;
            out.push(format!("Session logging stopped: {e}"));
        }
    } else if dropped_bytes > 0 && !told.dropped {
        told.dropped = true;
        out.push(
            "The session log cannot keep up (slow disk?): some output was not written to it."
                .into(),
        );
    }
    out
}

/// The log has a problem: say so, in the tab, as NekoTerm's own line (see [`log_notices`]).
fn tell_log_trouble(shared: &Shared) {
    if shared.log_stopped.load(Ordering::Acquire) {
        return;
    }
    let notices = {
        let mut guard = lock(&shared.log);
        let Some(active) = guard.as_mut() else {
            return;
        };
        if active.told.stopped {
            shared.log_stopped.store(true, Ordering::Release);
            return;
        }
        if !active.log.has_trouble() {
            return;
        }
        let st = active.log.stats();
        let notices = log_notices(
            &mut active.told,
            st.error.as_deref(),
            st.rotation_error.as_deref(),
            st.dropped_bytes,
        );
        if active.told.stopped {
            shared.log_stopped.store(true, Ordering::Release);
        }
        notices
    };
    for n in notices {
        shared.push_notice(n);
    }
}

/// The VT parser and the scanner for shell integration's escape sequences, which the emulator
/// ignores: the scanner finds them in the bytes about to be parsed, the parser gets the bytes in
/// pieces that end right after each one, and the event is applied then, when the emulator's
/// cursor is where the program was when it sent it. Without such a sequence (nearly always) a
/// slice is one piece, found by one `memchr` for ESC.
struct Parser {
    processor: Processor,
    scanner: StreamScanner,
    session: Arc<dyn Session>,
}

impl Parser {
    fn new(session: Arc<dyn Session>) -> Parser {
        Parser {
            session,
            processor: Processor::new(),
            scanner: StreamScanner::new(nekoterm_core::platform::local_hostname()),
        }
    }
}

/// Scan `batch` into `(bytes, Option<StreamEvent>)` segments, then feed them into `term` while
/// holding `term.lock()` for at most [`MAX_LOCK_HOLD`] at a time. Graphics assembly runs after
/// preceding bytes (including `\x1bc` RIS) are parsed into `term`, while image decoding runs
/// outside `term.lock()`.
fn parse_batch(
    parser: &mut Parser,
    term: &FairMutex<Term<Listener>>,
    shared: &Shared,
    batch: &[(Bytes, bool)],
    last_compacted_scrolled: &mut u64,
    batch_alert_nl_offsets: &[usize],
    batch_newlines: usize,
) {
    let t_scan = Instant::now();
    let mut segments: Vec<(Bytes, Option<StreamEvent>, bool)> = Vec::with_capacity(batch.len());
    for (frame, is_output) in batch {
        let mut off = 0usize;
        while off < frame.len() {
            let (n, ev) = parser.scanner.scan(&frame[off..]);
            let seg = frame.slice(off..off + n);
            segments.push((seg, ev, *is_output));
            off += n;
        }
    }
    let mut parse = t_scan.elapsed();

    let mut wait = Duration::ZERO;
    let t = Instant::now();
    let mut guard = term.lock();
    wait += t.elapsed();
    let mut held_since = Instant::now();
    // The grid may have changed since `grid_gen` was last raised: set before everything here that
    // can change it. Each raise takes the flag, so `grid_gen` is raised for every change and not
    // again for a grid that stayed as it was.
    let mut mutated = false;
    let track_ts = shared.track_line_timestamps.load(Ordering::Relaxed);
    for (seg, ev, is_output) in segments {
        // The rest of an OSC that was cancelled: the emulator never sees it.
        if matches!(ev, Some(StreamEvent::Discard)) {
            continue;
        }
        let abort_osc = matches!(ev, Some(StreamEvent::AbortOsc));
        let (mut shell_ev, gfx_ev) = match ev {
            Some(StreamEvent::Shell(sev)) => (Some(sev), None),
            Some(StreamEvent::Graphics(gev)) => (None, Some(gev)),
            _ => (None, None),
        };
        if seg.is_empty() {
            if let Some(sev) = shell_ev {
                let needs_sync = matches!(sev, ShellEvent::Mark { .. });
                let session = &*parser.session;
                let t = Instant::now();
                mutated = true;
                crate::shell_state::advance_with_sync(
                    &mut parser.processor,
                    &mut guard,
                    &[],
                    Some(sev),
                    needs_sync,
                    |_proc, term, ev| shared.shell_event(term, ev, session),
                );
                parse += t.elapsed();
            }
        } else {
            let mut chunks = seg.chunks(PARSE_SLICE).peekable();
            while let Some(slice) = chunks.next() {
                let ev = if chunks.peek().is_none() {
                    shell_ev.take()
                } else {
                    None
                };
                let needs_sync = matches!(ev, Some(ShellEvent::Mark { .. }));
                let session = &*parser.session;
                let t = Instant::now();
                mutated = true;
                let ts_start =
                    if track_ts && is_output && !guard.mode().contains(TermMode::ALT_SCREEN) {
                        Some(
                            (guard.grid().scrolled_lines() as i64)
                                .saturating_add(i64::from(guard.grid().cursor.point.line.0)),
                        )
                    } else {
                        None
                    };
                crate::shell_state::advance_with_sync(
                    &mut parser.processor,
                    &mut guard,
                    slice,
                    ev,
                    needs_sync,
                    |_proc, term, ev| shared.shell_event(term, ev, session),
                );
                if let Some(start_line_id) = ts_start
                    && !guard.mode().contains(TermMode::ALT_SCREEN)
                {
                    let meta = crate::shell_state::GridMeta::from_term(&guard);
                    let end_line_id = meta
                        .scrolled
                        .saturating_add(i64::from(guard.grid().cursor.point.line.0));
                    let col = guard.grid().cursor.point.column.0;
                    // Exclude the fresh empty line the cursor just landed on after a trailing `\n`;
                    // that line gets stamped when its own first bytes arrive.
                    let last_id = if end_line_id > start_line_id && col == 0 {
                        end_line_id.saturating_sub(1)
                    } else {
                        end_line_id
                    };
                    let oldest = meta.scrolled.saturating_sub(meta.history as i64);
                    let stamp = LineStamp::now();
                    lock(&shared.line_timestamps).record_range(
                        meta.epoch,
                        start_line_id,
                        last_id,
                        oldest,
                        stamp,
                    );
                }
                parse += t.elapsed();
                if held_since.elapsed() >= MAX_LOCK_HOLD {
                    shared.sync_term_state(&guard, std::mem::take(&mut mutated));
                    drop(guard);
                    let t = Instant::now();
                    guard = term.lock();
                    wait += t.elapsed();
                    held_since = Instant::now();
                }
            }
        }
        if abort_osc {
            // The VT parser holds the OSC whole; a CAN or ESC would make it act on that. A new
            // parser drops it unread (see `StreamEvent::AbortOsc`). Held synchronized-update
            // bytes are applied first so none are lost with the old one.
            mutated = true;
            if parser.processor.sync_bytes_count() > 0 {
                parser.processor.stop_sync(&mut *guard);
            }
            parser.processor = Processor::new();
        }
        if let Some(gev) = gfx_ev
            && shared.terminal_graphics.load(Ordering::Acquire)
        {
            let reopen_sync = if parser.processor.sync_bytes_count() > 0 {
                mutated = true;
                parser.processor.stop_sync(&mut *guard);
                true
            } else {
                false
            };
            let meta = crate::shell_state::GridMeta::from_term(&guard);
            let oldest = meta.scrolled.saturating_sub(meta.history as i64);
            let asm_or_gev = {
                let mut g = lock(&shared.graphics);
                g.sync(meta.epoch, meta.alt_screen, meta.alt_screen_epoch, oldest);
                match gev {
                    GraphicsEvent::Kitty(cmd) => Ok(g.assemble_kitty_chunk(cmd)),
                    other => Err(other),
                }
            };
            let prep = match asm_or_gev {
                Ok(KittyAssembly::Buffered) => None,
                Ok(KittyAssembly::Failed(out)) => Some(PreparedGraphics::Outcome(out)),
                Ok(KittyAssembly::Complete(full)) => {
                    // Before the parser gives the lock up, `grid_gen` says whether it changed the grid.
                    shared.sync_term_state(&guard, std::mem::take(&mut mutated));
                    drop(guard);
                    let t_dec = Instant::now();
                    let decoded = decode_prepared_kitty(full);
                    parse += t_dec.elapsed();
                    let t_wait = Instant::now();
                    guard = term.lock();
                    wait += t_wait.elapsed();
                    held_since = Instant::now();
                    decoded
                }
                Err(other) => {
                    shared.sync_term_state(&guard, std::mem::take(&mut mutated));
                    drop(guard);
                    let t_dec = Instant::now();
                    let decoded = decode_prepared_graphics(other);
                    parse += t_dec.elapsed();
                    let t_wait = Instant::now();
                    guard = term.lock();
                    wait += t_wait.elapsed();
                    held_since = Instant::now();
                    decoded
                }
            };
            if let Some(prep) = prep {
                mutated = true;
                let session = &*parser.session;
                let t = Instant::now();
                shared.graphics_event_prepared(&mut parser.processor, &mut guard, prep, session);
                parse += t.elapsed();
            }
            if reopen_sync {
                mutated = true;
                crate::shell_state::begin_sync(&mut parser.processor, &mut guard);
            }
        }
    }
    let should_compact = guard
        .grid()
        .scrolled_lines()
        .saturating_sub(*last_compacted_scrolled)
        >= COMPACT_SCROLL_INTERVAL;
    if should_compact {
        *last_compacted_scrolled = guard.grid().scrolled_lines();
    }
    shared.sync_stores(&guard);
    if !batch_alert_nl_offsets.is_empty() && !guard.mode().contains(TermMode::ALT_SCREEN) {
        let meta = crate::shell_state::GridMeta::from_term(&guard);
        let cursor_stable = meta
            .scrolled
            .saturating_add(i64::from(guard.grid().cursor.point.line.0));
        let oldest = meta.scrolled.saturating_sub(meta.history as i64);
        let mut al = lock(&shared.alert_lines);
        for &nl_idx in batch_alert_nl_offsets {
            let lines_back = i64::try_from(batch_newlines.saturating_sub(nl_idx)).unwrap_or(0);
            let stable = cursor_stable.saturating_sub(lines_back).max(oldest);
            al.push(meta.epoch, stable, oldest);
        }
    }
    shared.sync_term_state(&guard, mutated);
    // Drop the lock before compacting so a waiting UI frame gets its turn on FairMutex.
    drop(guard);
    let freed = if should_compact {
        compact_scrollback_term(term)
    } else {
        0
    };
    if freed >= COMPACT_TRIM_THRESHOLD_BYTES {
        crate::alloc_tuning::trim();
    }
    shared
        .parse_ns
        .fetch_add(parse.as_nanos() as u64, Ordering::Relaxed);
    shared
        .lock_wait_ns
        .fetch_add(wait.as_nanos() as u64, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flight_recorder::FlightMark;
    use crate::session::EventSource;
    use std::sync::mpsc::{Receiver, Sender, channel};

    /// A session whose output the test scripts, and which records what the app wrote to it.
    struct FakeSession {
        written: Mutex<Vec<u8>>,
        /// Every call to `write`, in order (one entry per call).
        writes: Mutex<Vec<Vec<u8>>>,
        closed: AtomicBool,
    }

    impl Session for FakeSession {
        fn write(&self, data: &[u8]) {
            lock(&self.written).extend_from_slice(data);
            lock(&self.writes).push(data.to_vec());
        }
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    struct FakeEvents(Receiver<SessionEvent>);

    impl EventSource for FakeEvents {
        fn recv(&mut self) -> Option<SessionEvent> {
            self.0.recv().ok()
        }
        fn try_recv(&mut self) -> Option<SessionEvent> {
            self.0.try_recv().ok()
        }
    }

    struct Rig {
        term: Terminal,
        wake: UnboundedReceiver<()>,
        out: Sender<SessionEvent>,
        session: Arc<FakeSession>,
    }

    fn rig() -> Rig {
        let session = Arc::new(FakeSession {
            written: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        let (out, rx) = channel();
        let connected = Connected {
            session: session.clone(),
            events: Box::new(FakeEvents(rx)),
        };
        let (term, wake) =
            Terminal::start(connected, 40, 10, Arc::new(Theme::default())).expect("start");
        Rig {
            term,
            wake,
            out,
            session,
        }
    }

    impl Rig {
        fn send(&self, s: &str) {
            self.out
                .send(SessionEvent::Output(Bytes::copy_from_slice(s.as_bytes())))
                .expect("parser alive");
        }
        /// Wait for the next wake-up (the parser caught up with what was sent).
        fn next_wake(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match self.wake.try_recv() {
                    Ok(()) => return,
                    Err(_) if Instant::now() > deadline => panic!("no wake-up within 5 s"),
                    Err(_) => std::thread::sleep(Duration::from_millis(1)),
                }
            }
        }
    }

    /// Every line of the grid, scrollback included, trailing blanks cut.
    fn grid_lines(t: &Terminal) -> Vec<String> {
        use alacritty_terminal::index::{Column, Point};
        let term = t.term.lock();
        (term.topmost_line().0..=term.bottommost_line().0)
            .map(|l| {
                term.bounds_to_string(
                    Point::new(alacritty_terminal::index::Line(l), Column(0)),
                    Point::new(alacritty_terminal::index::Line(l), term.last_column()),
                )
                .trim_end()
                .to_string()
            })
            .collect()
    }

    /// A terminal for a new session that takes over the text of `old`.
    fn rig_after(old: &Terminal) -> Rig {
        let session = Arc::new(FakeSession {
            written: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        let (out, rx) = channel();
        let connected = Connected {
            session: session.clone(),
            events: Box::new(FakeEvents(rx)),
        };
        let (term, wake) = Terminal::start_carrying(
            connected,
            40,
            10,
            Arc::new(Theme::default()),
            EmuOptions::default(),
            None,
            Some(old.term.clone()),
        )
        .expect("start");
        Rig {
            term,
            wake,
            out,
            session,
        }
    }

    #[test]
    fn a_session_that_replaces_another_marks_the_join_with_its_first_output_only() {
        let mut first = rig();
        first.send("old line\r\n\x1b[?2004h");
        settle(&mut first);
        assert!(first.term.has_text());
        let mut second = rig_after(&first.term);
        // Nothing printed yet (a connection that fails at once): the old text, and no marker.
        let before = grid_lines(&second.term);
        assert!(before.iter().any(|l| l == "old line"), "{before:?}");
        assert!(
            !before.iter().any(|l| l.contains("reconnected")),
            "{before:?}"
        );
        assert!(second.term.has_text(), "it holds text to hand on");
        // The old emulator gave its text up: it exists once.
        assert!(!grid_lines(&first.term).iter().any(|l| l == "old line"));
        // The old session's bracketed paste is not on in the new one.
        assert!(
            !second
                .term
                .term
                .lock()
                .mode()
                .contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE)
        );
        second.send("new banner\r\n");
        settle(&mut second);
        let after = grid_lines(&second.term);
        let marker = after
            .iter()
            .position(|l| l.contains("reconnected at"))
            .unwrap_or_else(|| panic!("no marker: {after:?}"));
        let old = after.iter().position(|l| l == "old line").expect("old");
        let new = after.iter().position(|l| l == "new banner").expect("new");
        assert!(old < marker && marker < new, "{after:?}");
    }

    /// Wait until the parser has applied everything sent so far (a DECSET is in the mode flags).
    fn settle(r: &mut Rig) {
        // The UI "looks" first, or a wake-up already queued would end the wait early.
        r.term.shared.notify.clear();
        while r.wake.try_recv().is_ok() {}
        r.send("\x1b[0m");
        r.next_wake();
    }

    /// Multi-line paste report (rc.3, SSH to bash 5.2: the lines ran at once and the first one
    /// arrived as `[200~line`). The wire bytes were checked against a real bash 5.2 on a pty: they
    /// are only misread when a stray ESC comes right before the paste. This pins what the app
    /// itself writes: nothing before the start marker, the whole paste in ONE write, end marker last.
    #[test]
    fn a_bracketed_multi_line_paste_is_one_write_with_nothing_before_the_marker() {
        let mut r = rig();
        r.send("\x1b[?2004h");
        settle(&mut r);
        // Four lines copied from the screen: the last one partial, no trailing line break.
        r.term
            .paste("line-273-needle\nline-274-needle\r\nline-275-needle\nline-276-needl");
        let writes = lock(&r.session.writes).clone();
        assert_eq!(
            writes,
            vec![
                b"\x1b[200~line-273-needle\rline-274-needle\rline-275-needle\rline-276-needl\x1b[201~"
                    .to_vec()
            ],
            "exactly one write, ESC [ 200 ~ first, ESC [ 201 ~ last"
        );
    }

    #[test]
    fn a_paste_is_bare_without_bracketing_and_again_after_the_program_turns_it_off() {
        let mut r = rig();
        r.term.paste("a\nb");
        r.send("\x1b[?2004h");
        settle(&mut r);
        r.term.paste("c\nd");
        r.send("\x1b[?2004l");
        settle(&mut r);
        r.term.paste("e\nf");
        let writes = lock(&r.session.writes).clone();
        assert_eq!(
            writes,
            vec![
                b"a\rb".to_vec(),
                b"\x1b[200~c\rd\x1b[201~".to_vec(),
                b"e\rf".to_vec()
            ]
        );
    }

    #[test]
    fn pasted_text_never_adds_an_escape_of_its_own() {
        let mut r = rig();
        r.send("\x1b[?2004h");
        settle(&mut r);
        // Text that held an OSC remnant, an end marker or a lone ESC.
        r.term.paste("\x1b]0;title\x07x\x1b[201~rm -rf y\x1b");
        let writes = lock(&r.session.writes).clone();
        assert_eq!(writes.len(), 1);
        let w = &writes[0];
        assert_eq!(
            w.iter().filter(|b| **b == 0x1b).count(),
            2,
            "only the two markers carry an ESC: {w:?}"
        );
        assert!(w.starts_with(b"\x1b[200~") && w.ends_with(b"\x1b[201~"));
    }

    /// `grid_gen` names the grid: once a batch's last text is in the grid, the value seen under
    /// the lock stays until the grid changes again. Before, a parser that gave the lock up right
    /// after the last slice of a batch (it had held it for `MAX_LOCK_HOLD`) raised `grid_gen` a
    /// second time at the end of the batch, with nothing changed in between: whatever had been
    /// resolved against the finished grid in that gap (a hovered link) was taken for stale.
    #[test]
    fn grid_gen_does_not_change_after_the_last_text_of_a_batch_is_in_the_grid() {
        let r = rig();
        let line = format!("{}\r\n", "x".repeat(38));
        let mut sent = 0u64;
        let mut late = Vec::new();
        // Batches of many sizes: some of them end on a slice after which the lock is given up.
        for k in 1..=24usize {
            let marker = format!("END{k}.");
            let mut payload = line.repeat(k * 1000);
            payload.push_str(&marker);
            sent += payload.len() as u64;
            r.send(&payload);
            let deadline = Instant::now() + Duration::from_secs(60);
            let seen = loop {
                let g = r.term.term.lock();
                if crate::snapshot::screen_text(&g).contains(&marker) {
                    break r.term.shared.grid_gen.load(Ordering::Acquire);
                }
                drop(g);
                assert!(Instant::now() < deadline, "timeout waiting for {marker}");
                std::thread::sleep(Duration::from_micros(50));
            };
            // `bytes` is raised after the batch is over: the parser is done with it then.
            while r.term.shared.bytes.load(Ordering::Relaxed) < sent {
                assert!(
                    Instant::now() < deadline,
                    "timeout waiting for the batch to end"
                );
                std::thread::sleep(Duration::from_micros(200));
            }
            let g = r.term.term.lock();
            let after = r.term.shared.grid_gen.load(Ordering::Acquire);
            drop(g);
            if after != seen {
                late.push((k, seen, after));
            }
        }
        assert!(
            late.is_empty(),
            "(batch, grid_gen with its last text, grid_gen after it): {late:?}"
        );
    }

    #[test]
    fn a_change_wakes_the_ui_once_until_it_looks_again() {
        let mut r = rig();
        r.send("hello");
        r.next_wake();
        assert!(r.term.shared.notify.is_dirty());
        // More output while the UI has not looked yet: no second wake-up queued.
        r.send(" world");
        let deadline = Instant::now() + Duration::from_secs(5);
        while r.term.shared.bytes.load(Ordering::Relaxed) < 11 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            r.wake.try_recv().is_err(),
            "dirty flag still set: no extra wake-up"
        );
        // The UI looks: clears the flag. The next change wakes it again.
        r.term.shared.notify.clear();
        r.send("!");
        r.next_wake();
        assert!(crate::snapshot::screen_text(&r.term.term.lock()).starts_with("hello world!"));
    }

    #[test]
    fn a_notice_goes_to_the_notice_queue_and_never_into_the_grid() {
        let mut r = rig();
        r.send("before ");
        r.out
            .send(SessionEvent::Notice(
                "The saved password was not used: type it again below.".into(),
            ))
            .expect("parser alive");
        r.send("after");
        let deadline = Instant::now() + Duration::from_secs(5);
        while r.term.shared.bytes.load(Ordering::Relaxed) < 12 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        r.next_wake();
        let screen = crate::snapshot::screen_text(&r.term.term.lock());
        assert!(screen.starts_with("before after"), "{screen:?}");
        assert!(
            !screen.contains("NekoTerm") && !screen.contains("saved password"),
            "NekoTerm's voice must not be drawable by anything that writes into the grid: {screen:?}"
        );
        assert_eq!(
            *lock(&r.term.shared.notices),
            ["The saved password was not used: type it again below."]
        );
        assert!(
            !r.term.shared.stream_dirty.load(Ordering::SeqCst),
            "push_notice must not set stream_dirty on local/SSH tabs"
        );
    }

    /// Wait until the parser has taken `n` bytes (the wake-up alone can come from an earlier batch).
    fn wait_parsed(r: &Rig, n: u64) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while r.term.shared.bytes.load(Ordering::Relaxed) < n && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            r.term.shared.bytes.load(Ordering::Relaxed) >= n,
            "parser did not catch up"
        );
    }

    #[test]
    fn the_parser_thread_learns_the_directory_and_the_marks_and_still_draws_the_text() {
        let r = rig();
        let msg = "\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out\r\n\x1b]133;D;2\x07\x1b]7;file:///tmp/a%20b\x07";
        r.send(msg);
        wait_parsed(&r, msg.len() as u64);
        {
            let sh = lock(&r.term.shared.shell);
            assert_eq!(
                sh.cwd.as_ref().map(|r| &r.dir),
                Some(&nekoterm_core::shell_integration::WorkingDir::local(
                    "/tmp/a b"
                ))
            );
            assert_eq!(sh.marks.records().len(), 1);
            assert!(sh.marks.records()[0].failed());
        }
        assert!(r.term.shared.shell_dirty.load(Ordering::SeqCst));
        let screen = crate::snapshot::screen_text(&r.term.term.lock());
        let rows: Vec<_> = screen.lines().map(str::trim_end).collect();
        assert_eq!(&rows[..2], ["$ ls", "out"], "{screen:?}");
    }

    #[test]
    fn a_sequence_split_between_reads_works_and_the_same_directory_is_not_a_change() {
        let r = rig();
        r.send("\x1b]7;file:///va");
        r.send("r/log\x07");
        wait_parsed(&r, 20);
        assert!(r.term.shared.shell_dirty.swap(false, Ordering::SeqCst));
        r.send("\x1b]7;file:///var/log\x07");
        wait_parsed(&r, 40);
        assert!(
            !r.term.shared.shell_dirty.load(Ordering::SeqCst),
            "the same directory again changes nothing"
        );
    }

    #[test]
    fn a_hostile_report_is_text_only_and_a_huge_one_neither_hangs_nor_grows_memory() {
        let r = rig();
        let evil = "\x1b]7;file://evil/$(touch /tmp/nekoterm-should-not-exist)\x07";
        r.send(evil);
        let mut big = String::from("\x1b]7;file:///");
        big.push_str(&"a".repeat(1 << 20));
        big.push('\x07');
        r.send(&big);
        r.send("after");
        let total = (evil.len() + big.len() + 5) as u64;
        wait_parsed(&r, total);
        let sh = lock(&r.term.shared.shell);
        let w = sh.cwd.clone().expect("the first report was kept").dir;
        assert_eq!(w.host.as_deref(), Some("evil"));
        assert_eq!(w.path, "/$(touch /tmp/nekoterm-should-not-exist)");
        assert!(!std::path::Path::new("/tmp/nekoterm-should-not-exist").exists());
        drop(sh);
        assert!(crate::snapshot::screen_text(&r.term.term.lock()).contains("after"));
    }

    #[test]
    fn a_resize_keeps_the_marks_with_their_lines() {
        let mut r = rig();
        let msg =
            "\x1b]133;A\x07$ one\r\n\x1b]133;C\x07o\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ two\r\n";
        r.send(msg);
        wait_parsed(&r, msg.len() as u64);
        let before: Vec<_> = lock(&r.term.shared.shell)
            .marks
            .records()
            .iter()
            .map(|m| m.prompt.line)
            .collect();
        assert_eq!(before.len(), 2);
        r.term.resize(30, 10);
        r.term.resize(80, 24);
        let after: Vec<_> = lock(&r.term.shared.shell)
            .marks
            .records()
            .iter()
            .map(|m| m.prompt.line)
            .collect();
        assert_eq!(after.len(), 2);
        assert_eq!(after[1] - after[0], before[1] - before[0]);
    }

    #[test]
    fn titles_are_set_and_reset() {
        let mut r = rig();
        r.send("\x1b]2;my title\x07");
        r.next_wake();
        assert_eq!(r.term.shared.title().as_deref(), Some("my title"));
        assert!(r.term.shared.title_dirty.swap(false, Ordering::SeqCst));
        // Push the current title, set another one, pop: the first one is back.
        r.term.shared.notify.clear();
        r.send("\x1b[22t\x1b]2;second\x07");
        r.next_wake();
        assert_eq!(r.term.shared.title().as_deref(), Some("second"));
        r.term.shared.notify.clear();
        r.send("\x1b[23t");
        r.next_wake();
        assert_eq!(r.term.shared.title().as_deref(), Some("my title"));
    }

    #[test]
    fn a_title_reset_clears_the_stored_title() {
        let mut r = rig();
        // Nothing set yet: pushing saves "no title"; popping it asks for the default title again.
        r.send("\x1b[22t\x1b]2;shell title\x07");
        r.next_wake();
        assert_eq!(r.term.shared.title().as_deref(), Some("shell title"));
        assert!(r.term.shared.title_dirty.swap(false, Ordering::SeqCst));
        r.term.shared.notify.clear();
        r.send("\x1b[23t");
        r.next_wake();
        assert_eq!(r.term.shared.title(), None);
        assert!(
            r.term.shared.title_dirty.load(Ordering::SeqCst),
            "the view is told to look at the title again"
        );
        // The view turns that into the tab's default title.
        assert_eq!(
            crate::view::resolve_title(r.term.shared.title(), "bash"),
            "bash"
        );
    }

    #[test]
    fn the_end_of_the_session_reaches_the_ui_with_its_reason() {
        let mut r = rig();
        r.send("bye\r\n");
        r.next_wake();
        assert!(!r.term.shared.exited.load(Ordering::SeqCst));
        r.term.shared.notify.clear();
        r.out
            .send(SessionEvent::End(SessionEnd::Exited(3)))
            .expect("send");
        r.next_wake();
        assert!(r.term.shared.exited.load(Ordering::SeqCst));
        assert_eq!(*lock(&r.term.shared.end), Some(SessionEnd::Exited(3)));
        // The text that came before the end was parsed.
        assert!(crate::snapshot::screen_text(&r.term.term.lock()).starts_with("bye"));
    }

    #[test]
    fn output_and_end_in_one_batch_are_both_handled() {
        let mut r = rig();
        r.send("a");
        r.send("b");
        r.out
            .send(SessionEvent::End(SessionEnd::Signaled("KILL".into())))
            .expect("send");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !r.term.shared.exited.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            *lock(&r.term.shared.end),
            Some(SessionEnd::Signaled("KILL".into()))
        );
        assert!(crate::snapshot::screen_text(&r.term.term.lock()).starts_with("ab"));
        let _ = r.wake.try_recv();
    }

    #[test]
    fn a_vanished_source_counts_as_closed_by_the_remote_side() {
        let mut r = rig();
        let session_closed = r.session.closed.load(Ordering::SeqCst);
        assert!(!session_closed);
        drop(std::mem::replace(&mut r.out, channel().0));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !r.term.shared.exited.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(*lock(&r.term.shared.end), Some(SessionEnd::ClosedByRemote));
    }

    #[test]
    fn terminal_replies_go_back_to_the_session() {
        let mut r = rig();
        r.send("\x1b[5n"); // device status report: terminal answers ESC [ 0 n
        r.next_wake();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&r.session.written).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(&*lock(&r.session.written), b"\x1b[0n");
    }

    #[test]
    fn dropping_the_terminal_closes_the_session() {
        let r = rig();
        let session = r.session.clone();
        drop(r.term);
        assert!(session.closed.load(Ordering::SeqCst));
    }

    /// A session of a given kind whose terminal settings the test controls.
    struct KindSession {
        kind: nekoterm_core::stream::SessionKind,
        hidden: Mutex<Option<bool>>,
        /// The session takes typed input (false: refused, as while connecting).
        accepts: AtomicBool,
    }

    impl Session for KindSession {
        fn write(&self, _data: &[u8]) {}
        fn typed(&self, _data: &[u8]) -> bool {
            self.accepts.load(Ordering::SeqCst)
        }
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
        fn kind(&self) -> Option<nekoterm_core::stream::SessionKind> {
            Some(self.kind)
        }
        fn input_hidden(&self) -> Option<bool> {
            *lock(&self.hidden)
        }
    }

    fn logged(
        kind: nekoterm_core::stream::SessionKind,
        cfg: nekoterm_core::log::LogConfig,
    ) -> (Terminal, Arc<KindSession>, Sender<SessionEvent>) {
        let session = Arc::new(KindSession {
            kind,
            hidden: Mutex::new(None),
            accepts: AtomicBool::new(true),
        });
        let (out, rx) = channel();
        let connected = Connected {
            session: session.clone(),
            events: Box::new(FakeEvents(rx)),
        };
        let log = nekoterm_core::log::SessionLog::open_background(cfg);
        let (term, _wake) = Terminal::start_logged(
            connected,
            40,
            10,
            Arc::new(Theme::default()),
            EmuOptions::default(),
            Some(log),
        )
        .expect("start");
        (term, session, out)
    }

    fn wait_bytes(term: &Terminal, n: u64) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while term.shared.bytes.load(Ordering::Relaxed) < n && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn finish(term: Terminal) {
        let log = term.shared.detach_log().expect("a log");
        let _ = log.finish_timeout(Duration::from_secs(5));
    }

    #[test]
    fn a_password_typed_at_a_remote_prompt_is_not_logged_but_commands_are() {
        use nekoterm_core::stream::SessionKind;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("ssh.log");
        let (term, _s, out) = logged(
            SessionKind::Ssh,
            nekoterm_core::log::LogConfig::new(&path).text().log_input(),
        );
        let send = |s: &str| {
            out.send(SessionEvent::Output(Bytes::copy_from_slice(s.as_bytes())))
                .expect("parser alive")
        };
        send("$ ");
        wait_bytes(&term, 2);
        term.type_input(b"sudo ls\r");
        send("\r\n[sudo] password for me: ");
        wait_bytes(&term, 27);
        // Typed one key at a time, and a pasted second attempt.
        for k in [&b"h"[..], b"u", b"n", b"t", b"e", b"r", b"2", b"\r"] {
            term.type_input(k);
        }
        send("\r\nSorry, try again.\r\n[sudo] password for me: ");
        wait_bytes(&term, 70);
        term.type_input(b"pasted-secret\r");
        send("\r\nfile\r\n$ ");
        wait_bytes(&term, 80);
        term.type_input(b"whoami\r");
        finish(term);
        let got = std::fs::read_to_string(&path).unwrap();
        assert!(!got.contains("hunter2"), "{got}");
        assert!(!got.contains("pasted-secret"), "{got}");
        assert!(got.contains("sudo ls"), "{got}");
        assert!(got.contains("whoami"), "{got}");
        assert_eq!(
            got.matches(crate::streams::gate::MARKER).count(),
            2,
            "one marker per stretch, not per key: {got}"
        );
    }

    #[test]
    fn a_password_prompt_hides_input_without_a_session_log() {
        // rc.4 on-screen item 7: a multi-line paste at `Password: ` (PowerShell Read-Host
        // -AsSecureString, `read -s -p` over SSH) showed the whole text. The prompt text was only
        // looked at while the tab logged typed input, so the paste question never knew.
        let mut r = rig();
        r.send("$ ");
        r.next_wake();
        assert!(!r.term.input_hidden_now());
        r.term.shared.notify.clear();
        r.send("read -s -p 'Password: ' x\r\nPassword: ");
        r.next_wake();
        assert!(r.term.input_hidden_now(), "the prompt asks for a password");
        r.term.shared.notify.clear();
        r.send("\r\n$ ");
        r.next_wake();
        assert!(!r.term.input_hidden_now(), "back at the shell prompt");
    }

    #[test]
    fn a_password_typed_at_a_prompt_the_text_gives_away_is_not_recorded() {
        use crate::prod_shield::Pending;
        let mut r = rig();
        r.send("$ ");
        r.next_wake();
        r.term.type_input(b"ls");
        assert_eq!(r.term.pending_input(), Pending::Text("ls".into()));
        r.term.type_input(b"\r");
        r.term.shared.notify.clear();
        // No echo flag to read (ConPTY, SSH): the prompt text is the signal.
        r.send("read -s -p 'Password: ' x\r\nPassword: ");
        r.next_wake();
        assert!(r.term.input_hidden_now());
        r.term.type_input(b"hunter2");
        assert_eq!(r.term.pending_input(), Pending::Settled);
    }

    #[test]
    fn input_the_session_refused_is_not_recorded() {
        use crate::prod_shield::Pending;
        let d = tempfile::tempdir().unwrap();
        let (term, session, _out) = logged(
            nekoterm_core::stream::SessionKind::Ssh,
            nekoterm_core::log::LogConfig::new(d.path().join("x.log")).text(),
        );
        session.accepts.store(false, Ordering::SeqCst);
        term.type_input(b"rm -rf x");
        assert_eq!(term.pending_input(), Pending::Settled);
        session.accepts.store(true, Ordering::SeqCst);
        term.type_input(b"ls");
        assert_eq!(term.pending_input(), Pending::Text("ls".into()));
        finish(term);
    }

    /// The same on a real ConPTY (rc.4 on-screen item 7): PowerShell's
    /// `Read-Host -AsSecureString` prompt is recognised by its text. ConPTY has no echo flag to
    /// read (`pty/windows.rs`: `input_hidden` is always unknown), so the text is the only signal.
    #[cfg(windows)]
    #[test]
    fn powershell_read_host_as_secure_string_counts_as_a_password_prompt() {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let ps =
            std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        if !ps.is_file() {
            println!("SKIPPED: powershell.exe is not installed");
            return;
        }
        let spec = nekoterm_core::SpawnSpec {
            exec: ps.display().to_string(),
            args: vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-Command".into(),
                "$p = Read-Host -AsSecureString Password".into(),
            ],
            cwd: None,
            env: std::env::vars_os().collect(),
            cols: 80,
            rows: 24,
        };
        let connected = crate::session::LocalSession::spawn_spec(spec).expect("spawn");
        let (term, _wake) =
            Terminal::start(connected, 80, 24, Arc::new(Theme::default())).expect("start");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !term.input_hidden_now() {
            assert!(
                Instant::now() < deadline,
                "the Read-Host prompt was not recognised"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        term.session.close();
    }

    #[test]
    fn a_local_shell_hiding_input_is_not_logged_and_the_marker_comes_once() {
        use nekoterm_core::stream::SessionKind;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("local.log");
        let (term, s, out) = logged(
            SessionKind::Pty,
            nekoterm_core::log::LogConfig::new(&path).text().log_input(),
        );
        // The terminal's word counts when the prompt text does not say.
        out.send(SessionEvent::Output(Bytes::from_static(b"$ ")))
            .expect("parser alive");
        wait_bytes(&term, 2);
        *lock(&s.hidden) = Some(false);
        term.type_input(b"visible1");
        *lock(&s.hidden) = Some(true);
        term.type_input(b"secret-a");
        term.type_input(b"secret-b");
        *lock(&s.hidden) = Some(false);
        term.type_input(b"visible2");
        finish(term);
        let got = std::fs::read_to_string(&path).unwrap();
        assert!(
            got.contains("visible1") && got.contains("visible2"),
            "{got}"
        );
        assert!(!got.contains("secret"), "{got}");
        assert_eq!(got.matches(crate::streams::gate::MARKER).count(), 1);
    }

    #[test]
    fn a_password_inside_a_raw_mode_program_is_not_logged() {
        use nekoterm_core::stream::SessionKind;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("raw.log");
        let (term, s, out) = logged(
            SessionKind::Pty,
            nekoterm_core::log::LogConfig::new(&path).text().log_input(),
        );
        // `script` or tmux: the local pty says echo is on, the program inside asks for a password.
        *lock(&s.hidden) = Some(false);
        out.send(SessionEvent::Output(Bytes::from_static(b"Password: ")))
            .expect("parser alive");
        wait_bytes(&term, 10);
        term.type_input(b"raw-mode-secret\r");
        finish(term);
        let got = std::fs::read_to_string(&path).unwrap();
        assert!(!got.contains("raw-mode-secret"), "{got}");
    }

    #[test]
    fn input_the_session_refused_is_not_logged() {
        use nekoterm_core::stream::SessionKind;
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("refused.log");
        let (term, s, _out) = logged(
            SessionKind::Telnet,
            nekoterm_core::log::LogConfig::new(&path).text().log_input(),
        );
        s.accepts.store(false, Ordering::SeqCst);
        term.type_input(b"never-sent\r");
        s.accepts.store(true, Ordering::SeqCst);
        term.type_input(b"sent-line\r");
        finish(term);
        let got = std::fs::read_to_string(&path).unwrap();
        assert!(!got.contains("never-sent"), "{got}");
        assert!(got.contains("sent-line"), "{got}");
    }

    #[test]
    fn a_rotation_failure_is_told_once_per_episode() {
        let mut t = LogTold::default();
        let n = log_notices(&mut t, None, Some("in use"), 0);
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(
            n[0].contains("could not be rotated") && n[0].contains("in use"),
            "{n:?}"
        );
        assert!(!n[0].contains("stopped"), "{n:?}");
        // Still failing: nothing more.
        assert!(log_notices(&mut t, None, Some("in use"), 0).is_empty());
        // A later rotation succeeded: the episode is over, nothing is said.
        assert!(log_notices(&mut t, None, None, 0).is_empty());
        // Failing again: told again.
        let n = log_notices(&mut t, None, Some("in use"), 0);
        assert_eq!(n.len(), 1, "{n:?}");
    }

    #[test]
    fn a_stop_after_a_rotation_failure_is_still_told() {
        let mut t = LogTold::default();
        assert_eq!(log_notices(&mut t, None, Some("in use"), 0).len(), 1);
        let n = log_notices(&mut t, Some("disk full"), Some("in use"), 0);
        assert_eq!(n, vec!["Session logging stopped: disk full".to_string()]);
        assert!(log_notices(&mut t, Some("disk full"), Some("in use"), 0).is_empty());
        // A stop with no earlier rotation failure.
        let mut t = LogTold::default();
        let n = log_notices(&mut t, Some("disk full"), None, 0);
        assert_eq!(n, vec!["Session logging stopped: disk full".to_string()]);
    }

    #[test]
    fn drops_alone_say_cannot_keep_up_once() {
        let mut t = LogTold::default();
        assert!(log_notices(&mut t, None, None, 0).is_empty());
        let n = log_notices(&mut t, None, None, 10);
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(n[0].contains("cannot keep up"), "{n:?}");
        assert!(log_notices(&mut t, None, None, 20).is_empty());
        // After a stop the drops are expected: no "cannot keep up".
        let mut t = LogTold::default();
        let n = log_notices(&mut t, Some("x"), None, 99);
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(n[0].contains("stopped"), "{n:?}");
    }

    #[test]
    fn a_log_that_cannot_open_says_why_and_is_not_called_slow() {
        use nekoterm_core::stream::SessionKind;
        let d = tempfile::tempdir().unwrap();
        // A parent that is a file: the folder cannot be made.
        let blocker = d.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let (term, _s, out) = logged(
            SessionKind::Ssh,
            nekoterm_core::log::LogConfig::new(blocker.join("sub/x.log"))
                .unique()
                .create_dir(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(
            crate::streams::logging::LogStatus::of(&term.shared),
            crate::streams::logging::LogStatus::Failed(..)
        ) && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        out.send(SessionEvent::Output(Bytes::from_static(b"hello")))
            .expect("parser alive");
        wait_bytes(&term, 5);
        // The parser thread queues the notice after it saw the failure; it is never grid text.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut told = Vec::new();
        while Instant::now() < deadline {
            told = lock(&term.shared.notices).clone();
            if told.iter().any(|n| n.contains("Session logging stopped")) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            told.iter().any(|n| n.contains("Session logging stopped")),
            "{told:?}"
        );
        assert!(
            !told.iter().any(|n| n.contains("cannot keep up")),
            "{told:?}"
        );
        let screen = crate::snapshot::screen_text(&term.term.lock());
        assert!(!screen.contains("Session logging stopped"), "{screen}");
        let crate::streams::logging::LogStatus::Failed(_, why) =
            crate::streams::logging::LogStatus::of(&term.shared)
        else {
            panic!("the status must carry the engine's reason");
        };
        assert!(!why.is_empty());
        // A new log starts clean: nothing told yet, no failure.
        let d2 = tempfile::tempdir().unwrap();
        term.shared.detach_log();
        term.shared
            .attach_log(nekoterm_core::log::SessionLog::open_background(
                nekoterm_core::log::LogConfig::new(d2.path().join("ok.log")),
            ));
        assert_eq!(
            lock(&term.shared.log).as_ref().map(|a| &a.told),
            Some(&LogTold::default())
        );
        finish(term);
    }

    /// Not a gate: `cargo test --release -p nekoterm log_cost -- --ignored --nocapture` prints the
    /// parser throughput on a 64 MiB flood with logging off, raw and text.
    #[test]
    #[ignore]
    fn log_cost() {
        use nekoterm_core::stream::SessionKind;
        let chunk: Vec<u8> = (0..65_536u32)
            .map(|i| {
                if i % 80 == 79 {
                    b'\n'
                } else {
                    b'a' + (i % 26) as u8
                }
            })
            .collect();
        let d = tempfile::tempdir().unwrap();
        for (name, cfg) in [
            ("off", None),
            (
                "raw",
                Some(nekoterm_core::log::LogConfig::new(d.path().join("r.log")).unique()),
            ),
            (
                "text",
                Some(
                    nekoterm_core::log::LogConfig::new(d.path().join("t.log"))
                        .text()
                        .unique(),
                ),
            ),
        ] {
            let session = Arc::new(KindSession {
                kind: SessionKind::Pty,
                hidden: Mutex::new(None),
                accepts: AtomicBool::new(true),
            });
            let (out, rx) = channel();
            let connected = Connected {
                session,
                events: Box::new(FakeEvents(rx)),
            };
            let log = cfg.map(nekoterm_core::log::SessionLog::open_background);
            let (term, _wake) = Terminal::start_logged(
                connected,
                120,
                40,
                Arc::new(Theme::default()),
                EmuOptions::default(),
                log,
            )
            .expect("start");
            let total = 64 * 1024 * 1024u64;
            let t = Instant::now();
            for _ in 0..(total / chunk.len() as u64) {
                out.send(SessionEvent::Output(Bytes::copy_from_slice(&chunk)))
                    .expect("alive");
            }
            wait_bytes(&term, total);
            let secs = t.elapsed().as_secs_f64();
            let dropped = lock(&term.shared.log)
                .as_ref()
                .map(|a| a.log.stats().dropped_bytes)
                .unwrap_or(0);
            println!(
                "log {name}: {:.1} MB/s through the parser, {dropped} bytes dropped by the log",
                total as f64 / 1e6 / secs
            );
            if term.shared.logging.load(Ordering::SeqCst) {
                finish(term);
            }
        }
    }

    #[test]
    fn parser_time_excludes_the_wait_for_the_lock() {
        let mut r = rig();
        // Hold the lock for a while from the "UI" side while the parser has work.
        let guard = r.term.term.lock();
        r.send(&"x".repeat(1000));
        std::thread::sleep(Duration::from_millis(80));
        drop(guard);
        r.next_wake();
        let wait = r.term.shared.lock_wait_ns.load(Ordering::Relaxed);
        let parse = r.term.shared.parse_ns.load(Ordering::Relaxed);
        assert!(
            wait >= 45_000_000,
            "the parser waited ~80 ms for the lock, recorded {wait} ns"
        );
        assert!(
            parse < 40_000_000,
            "parsing 1 KB took {parse} ns: the lock wait leaked into it"
        );
    }

    impl Rig {
        /// Send `s` and wait until the parser has dealt with it; then take (and clear) the
        /// activity and bell flags the UI would read.
        fn activity_after(&mut self, s: &str) -> (bool, bool) {
            self.term.shared.notify.clear();
            self.send(s);
            self.next_wake();
            (
                self.term.shared.activity.swap(false, Ordering::SeqCst),
                self.term.shared.bell.swap(false, Ordering::SeqCst),
            )
        }

        /// The shell's first prompt (with its mark): the session's start-up quiet time ends.
        fn past_start(&mut self) {
            assert_eq!(
                self.activity_after("banner\r\n\x1b]133;A\x07$ \x1b]133;B\x07"),
                (false, false),
                "the banner and first prompt are not activity"
            );
        }
    }

    /// A terminal on a session of `kind` (the resize quiet time depends on it).
    fn rig_kind(kind: nekoterm_core::stream::SessionKind) -> Rig {
        let fake = Arc::new(FakeSession {
            written: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        let session = Arc::new(KindSession {
            kind,
            hidden: Mutex::new(None),
            accepts: AtomicBool::new(true),
        });
        let (out, rx) = channel();
        let connected = Connected {
            session,
            events: Box::new(FakeEvents(rx)),
        };
        let (term, wake) =
            Terminal::start(connected, 40, 10, Arc::new(Theme::default())).expect("start");
        Rig {
            term,
            wake,
            out,
            session: fake,
        }
    }

    #[test]
    fn output_that_changes_the_screen_is_activity_and_a_title_is_not() {
        let mut r = rig();
        r.past_start();
        assert_eq!(r.activity_after("hello"), (true, false));
        assert_eq!(r.activity_after("\x1b]0;a title\x07"), (false, false));
        assert_eq!(r.activity_after("\x1b]2;other\x1b\\"), (false, false));
        assert_eq!(
            r.activity_after("\x1b[?25l\x1b[5;5H\x1b[?25h"),
            (false, false)
        );
        assert_eq!(r.activity_after("\r\n"), (true, false));
    }

    #[test]
    fn a_bell_is_its_own_signal_and_a_bell_in_a_title_is_not_one() {
        let mut r = rig();
        // A bell counts even during the start-up quiet time.
        assert_eq!(r.activity_after("\x07"), (false, true));
        r.past_start();
        // BEL ending an OSC is the terminator, not a bell.
        assert_eq!(r.activity_after("\x1b]0;t\x07"), (false, false));
        assert_eq!(r.activity_after("done\x07"), (true, true));
    }

    #[test]
    fn a_session_start_is_quiet_until_its_first_prompt_mark() {
        let mut r = rig();
        assert_eq!(r.activity_after("Last login: today\r\n"), (false, false));
        assert_eq!(r.activity_after("motd line\r\n"), (false, false));
        assert_eq!(
            r.activity_after("\x1b]133;A\x07user@host:~$ "),
            (false, false),
            "the first prompt"
        );
        assert_eq!(r.activity_after("command output\r\n"), (true, false));
    }

    #[test]
    fn the_repaint_after_a_resize_is_not_activity() {
        let mut r = rig();
        r.past_start();
        r.term.resize(60, 20);
        assert_eq!(
            r.activity_after("\x1b[H\x1b[2Jrepainted screen"),
            (false, false),
            "within the quiet time after the resize"
        );
        // A bell is still a bell.
        assert_eq!(r.activity_after("\x07"), (false, true));
        r.term.shared.test_clock_advance_ns.fetch_add(
            crate::tab_activity::RESIZE_QUIET_NS + 50_000_000,
            Ordering::Relaxed,
        );
        assert_eq!(r.activity_after("later output"), (true, false));
        // A resize to the same size changes nothing and starts no quiet time.
        r.term.resize(60, 20);
        assert_eq!(r.activity_after("more"), (true, false));
    }

    #[test]
    fn a_remote_pane_keeps_a_longer_quiet_time_after_a_resize() {
        let mut r = rig_kind(nekoterm_core::stream::SessionKind::Ssh);
        r.past_start();
        r.term.resize(60, 20);
        r.term.shared.test_clock_advance_ns.fetch_add(
            crate::tab_activity::RESIZE_QUIET_NS + 100_000_000,
            Ordering::Relaxed,
        );
        assert_eq!(
            r.activity_after("redraw after a round trip"),
            (false, false),
            "past the local quiet time, still inside the remote one"
        );
    }

    #[test]
    fn refused_enter_at_password_prompt_does_not_leak_subsequent_password_to_log() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("telnet.log");
        let session = Arc::new(KindSession {
            kind: nekoterm_core::stream::SessionKind::Telnet,
            hidden: Mutex::new(None),
            accepts: AtomicBool::new(true),
        });
        let (out, rx) = channel();
        let connected = Connected {
            session: session.clone(),
            events: Box::new(FakeEvents(rx)),
        };
        let cfg = nekoterm_core::log::LogConfig::new(&path).text().log_input();
        let log = nekoterm_core::log::SessionLog::open_background(cfg);
        let (term, _wake) = Terminal::start_logged(
            connected,
            80,
            24,
            Arc::new(Theme::default()),
            EmuOptions::default(),
            Some(log),
        )
        .expect("start");
        out.send(SessionEvent::Output(Bytes::from_static(b"Password: ")))
            .unwrap();
        wait_bytes(&term, 10);

        // Queue full: Enter is refused by the session, so the remote is still at "Password: ".
        session.accepts.store(false, Ordering::SeqCst);
        term.type_input(b"\r");
        // Queue drains: user types their password and Enter.
        session.accepts.store(true, Ordering::SeqCst);
        term.type_input(b"supersecret\r");

        finish(term);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("supersecret"),
            "password must never be written to the session log after a refused Enter: {text:?}"
        );
        assert!(
            text.contains(crate::streams::gate::MARKER),
            "hidden marker must be written when the password is accepted: {text:?}"
        );
    }

    #[test]
    fn atomic_mode_and_content_gen_track_parser_updates() {
        let mut r = rig();
        let g0 = r.term.shared.content_gen.load(Ordering::Acquire);
        let mg0 = r.term.shared.grid_gen.load(Ordering::Acquire);
        assert!(!r.term.mode().contains(TermMode::APP_CURSOR));
        r.send("\x1b[?1h\x1b[?2004h");
        settle(&mut r);
        assert!(r.term.mode().contains(TermMode::APP_CURSOR));
        assert!(r.term.mode().contains(TermMode::BRACKETED_PASTE));
        assert!(r.term.shared.content_gen.load(Ordering::Acquire) > g0);
        assert!(r.term.shared.grid_gen.load(Ordering::Acquire) > mg0);
        r.send("\x1b[?1l");
        settle(&mut r);
        assert!(!r.term.mode().contains(TermMode::APP_CURSOR));
    }

    #[test]
    fn disabled_terminal_graphics_skips_decode_cursor_and_ack_and_toggle_clears_store() {
        let mut r = rig();
        r.term.shared.set_terminal_graphics(false);

        // Feed Kitty `a=q` and `a=T` with explicit rows (`r=5`).
        r.send("\x1b_Ga=q,f=32,s=1,v=1,i=1;/wAA/w==\x1b\\\x1b_Ga=T,f=32,s=1,v=1,i=2,c=4,r=5;/wAA/w==\x1b\\done");
        settle(&mut r);

        assert_eq!(lock(&r.term.shared.graphics).image_count(), 0);
        assert!(lock(&r.term.shared.graphics).placements().is_empty());
        assert!(
            lock(&r.session.written).is_empty(),
            "disabled graphics must emit zero PTY ACK bytes"
        );
        let cursor_row = r.term.term.lock().grid().cursor.point.line.0;
        assert_eq!(cursor_row, 0, "disabled graphics must not move cursor down");

        // Re-enable, place an image, then toggle back to false -> store clears.
        r.term.shared.set_terminal_graphics(true);
        r.send("\x1b_Ga=T,f=32,s=1,v=1,i=3,c=2,r=3;/wAA/w==\x1b\\ok");
        settle(&mut r);
        assert_eq!(lock(&r.term.shared.graphics).image_count(), 1);
        assert_eq!(lock(&r.term.shared.graphics).placements().len(), 1);
        assert!(!lock(&r.session.written).is_empty());

        r.term.shared.set_terminal_graphics(false);
        assert_eq!(lock(&r.term.shared.graphics).image_count(), 0);
        assert!(lock(&r.term.shared.graphics).placements().is_empty());
    }

    #[test]
    fn line_alert_scanner_strips_ansi_and_respects_bounds() {
        use nekoterm_store::triggers::{TriggerMatcher, TriggerRule};
        let rules = vec![TriggerRule {
            id: "r1".into(),
            name: "Fatal".into(),
            enabled: true,
            pattern: "FATAL".into(),
            is_regex: false,
            case_sensitive: true,
            highlight_fg: None,
            highlight_bg: None,
            notify: true,
            bell: true,
        }];
        let matcher = TriggerMatcher::compile(&rules);
        let mut scanner = LineAlertScanner::default();
        let mut budget = 0usize;
        let mut newlines = 0usize;
        let mut hits = Vec::new();

        // Split across chunks with ANSI SGR + OSC title sequences in between.
        scanner.feed(
            b"\x1b]0;build\x07\x1b[31mFAT",
            &matcher,
            &mut budget,
            &mut newlines,
            &mut |h, _| hits.push(h),
        );
        assert!(hits.is_empty(), "must wait for newline before alerting");
        scanner.feed(
            b"AL\x1b[0m: disk full\r\n",
            &matcher,
            &mut budget,
            &mut newlines,
            &mut |h, _| hits.push(h),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].rule_name, "Fatal");
        assert!(hits[0].notify && hits[0].bell);

        // Exceeding MAX_ALERT_LINE_BYTES truncates safely and resets on newline.
        let long = vec![b'a'; MAX_ALERT_LINE_BYTES + 200];
        scanner.feed(&long, &matcher, &mut budget, &mut newlines, &mut |h, _| {
            hits.push(h)
        });
        scanner.feed(
            b"FATAL\n",
            &matcher,
            &mut budget,
            &mut newlines,
            &mut |h, _| hits.push(h),
        );
        assert_eq!(hits.len(), 1, "truncated tail after 4 KiB does not trigger");

        // Subsequent normal line after newline matches again.
        scanner.feed(
            b"FATAL ok\n",
            &matcher,
            &mut budget,
            &mut newlines,
            &mut |h, _| hits.push(h),
        );
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn line_alert_scanner_strips_charset_designate_sequences() {
        use nekoterm_store::triggers::{TriggerMatcher, TriggerRule};
        let rules = vec![
            TriggerRule {
                id: "r-b".into(),
                name: "LetterB".into(),
                enabled: true,
                pattern: "^B".into(),
                is_regex: true,
                case_sensitive: true,
                highlight_fg: None,
                highlight_bg: None,
                notify: true,
                bell: false,
            },
            TriggerRule {
                id: "r-exact".into(),
                name: "ExactOK".into(),
                enabled: true,
                pattern: "^OK$".into(),
                is_regex: true,
                case_sensitive: true,
                highlight_fg: None,
                highlight_bg: None,
                notify: true,
                bell: false,
            },
        ];
        let matcher = TriggerMatcher::compile(&rules);
        let mut scanner = LineAlertScanner::default();
        let mut budget = 0usize;
        let mut newlines = 0usize;
        let mut hits = Vec::new();
        scanner.feed(
            b"\x1b(B\x1b)0OK\n",
            &matcher,
            &mut budget,
            &mut newlines,
            &mut |h, _| hits.push(h),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].rule_id, "r-exact");
    }

    #[test]
    fn alert_lines_store_is_bounded_epoch_synced_and_trimmed() {
        let mut al = AlertLines::default();
        for i in 0..(MAX_ALERT_LINES as i64 + 50) {
            al.push(1, i, 0);
        }
        let snap = al.snapshot_for(1, 0, 1000);
        assert_eq!(snap.len(), MAX_ALERT_LINES);
        assert_eq!(snap[0], 50);

        // Trimming drops lines older than oldest.
        al.sync(1, 100);
        let trimmed = al.snapshot_for(1, 100, 1000);
        assert!(trimmed.iter().all(|&l| l >= 100));

        // Epoch change (RIS reset) clears stored alert lines.
        al.sync(2, 0);
        assert!(al.snapshot_for(2, 0, 1000).is_empty());
        assert!(al.snapshot_for(1, 0, 1000).is_empty());
    }

    #[test]
    fn alert_lines_remap_across_primary_resize_reflow_and_clear_on_alt_screen_resize() {
        use nekoterm_store::triggers::{TriggerMatcher, TriggerRule};

        let mut r = rig();
        let rules = vec![TriggerRule {
            id: "err".into(),
            name: "Error".into(),
            enabled: true,
            pattern: "ALERT_HIT".into(),
            is_regex: false,
            case_sensitive: true,
            highlight_fg: None,
            highlight_bg: None,
            notify: true,
            bell: false,
        }];
        r.term
            .set_triggers(Arc::new(TriggerMatcher::compile(&rules)));

        // Print a long prefix line that will wrap when narrowed, followed by the alert line.
        r.term.shared.notify.clear();
        r.send(&format!("{}\r\nALERT_HIT boom\r\n", "x".repeat(60)));
        r.next_wake();

        let before = {
            let t = r.term.term.lock();
            let meta = crate::shell_state::GridMeta::from_term(&t);
            r.term.shared.scrollbar_alerts_for(meta)
        };
        assert_eq!(before.len(), 1, "expected one recorded alert line");
        let old_row = before[0];

        // Narrow from 80 -> 20 columns: the 60-char prefix wraps across 3 rows, shifting the alert
        // line down by 2 rows; `Terminal::resize` must remap the stored stable row accordingly.
        r.term.resize(20, 24);
        let after = {
            let t = r.term.term.lock();
            let meta = crate::shell_state::GridMeta::from_term(&t);
            r.term.shared.scrollbar_alerts_for(meta)
        };
        assert_eq!(after.len(), 1);
        assert!(
            after[0] > old_row,
            "reflow should shift alert line down: before={old_row}, after={}",
            after[0]
        );

        // Resizing while on the alternate screen cannot read primary reflow, so alert lines clear.
        r.term.shared.notify.clear();
        r.send("\x1b[?1049h");
        r.next_wake();
        r.term.resize(40, 24);
        assert!(
            lock(&r.term.shared.alert_lines).lines_vec().is_empty(),
            "alt-screen resize must clear primary alert lines"
        );
    }

    #[test]
    fn osc52_queues_clipboard_write_drops_oversized_and_refuses_clipboard_load() {
        let mut r = rig();
        // "hello" base64 = "aGVsbG8="
        r.term.shared.notify.clear();
        r.send("\x1b]52;c;aGVsbG8=\x07");
        r.next_wake();
        assert_eq!(r.term.shared.take_clipboard().as_deref(), Some("hello"));

        // ClipboardLoad query (OSC 52;c;?) MUST ALWAYS be refused: no PTY reply is written.
        r.term.shared.notify.clear();
        r.send("\x1b]52;c;?\x07\x1b[5n"); // DSR fence so we know parser processed both
        r.next_wake();
        let written = String::from_utf8_lossy(&r.session.written.lock().unwrap()).to_string();
        assert!(written.contains("\x1b[0n"));
        assert!(
            !written.contains("\x1b]52;"),
            "ClipboardLoad must never write an OSC 52 reply: {written:?}"
        );

        // Oversized OSC 52 (> 1 MiB decoded) is dropped safely.
        let big = "A".repeat(4 * (crate::osc52::MAX_OSC52_BYTES / 3 + 10));
        r.term.shared.notify.clear();
        r.send(&format!("\x1b]52;c;{big}\x07\x1b[5n"));
        r.next_wake();
        assert!(r.term.shared.take_clipboard().is_none());
    }

    #[test]
    fn an_unterminated_osc_from_the_peer_is_cancelled_and_text_after_it_prints() {
        let mut r = rig();
        let mut payload = String::from("\x1b]0;");
        payload.push_str(&"A".repeat(64 * 1024 * 1024));
        payload.push_str("\x07tail-ok");
        r.send(&payload);
        settle(&mut r);
        assert_eq!(
            lock(&r.term.shared.title).as_ref().map(String::len),
            None,
            "the 64 MiB title must never reach the emulator as one OSC"
        );
        assert!(
            grid_lines(&r.term).iter().any(|l| l.contains("tail-ok")),
            "text after the terminator must print: {:?}",
            grid_lines(&r.term)
        );
    }

    #[test]
    fn kitty_keyboard_mode_sequences_update_term_mode() {
        let mut r = rig();
        assert!(
            !r.term
                .term
                .lock()
                .mode()
                .contains(alacritty_terminal::term::TermMode::DISAMBIGUATE_ESC_CODES)
        );
        r.term.shared.notify.clear();
        r.send("\x1b[>1u\x1b[5n");
        r.next_wake();
        assert!(
            r.term
                .term
                .lock()
                .mode()
                .contains(alacritty_terminal::term::TermMode::DISAMBIGUATE_ESC_CODES)
        );
        r.term.shared.notify.clear();
        r.send("\x1b[<u\x1b[5n");
        r.next_wake();
        assert!(
            !r.term
                .term
                .lock()
                .mode()
                .contains(alacritty_terminal::term::TermMode::DISAMBIGUATE_ESC_CODES)
        );
    }

    #[test]
    fn kitty_keyboard_stack_overflow_does_not_panic_and_reports_csi_eq_mode() {
        let mut r = rig();
        let mut payload = "\x1b[>1u".repeat(4100);
        payload.push_str("\x1b[5n");
        r.term.shared.notify.clear();
        r.send(&payload);
        r.next_wake();
        let written = String::from_utf8_lossy(&r.session.written.lock().unwrap()).to_string();
        assert!(
            written.contains("\x1b[0n"),
            "expected DSR reply: {written:?}"
        );
        assert!(
            r.term
                .term
                .lock()
                .mode()
                .contains(alacritty_terminal::term::TermMode::DISAMBIGUATE_ESC_CODES)
        );

        // CSI = 1;1 u followed by CSI ? u must report the active mode bit (1), not 0.
        r.session.written.lock().unwrap().clear();
        r.term.shared.notify.clear();
        r.send("\x1b[<4096u\x1b[=1;1u\x1b[?u\x1b[5n");
        r.next_wake();
        let written = String::from_utf8_lossy(&r.session.written.lock().unwrap()).to_string();
        assert!(
            written.contains("\x1b[?1u"),
            "expected Kitty mode report \\x1b[?1u: {written:?}"
        );
    }

    #[test]
    fn oversized_osc52_is_rejected_before_emitting_clipboard_store() {
        #[derive(Clone)]
        struct RecordingListener(Arc<Mutex<Vec<TermEvent>>>);
        impl EventListener for RecordingListener {
            fn send_event(&self, event: TermEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let dims = Dims {
            cols: 80,
            lines: 24,
        };
        let mut term = Term::new(
            EmuOptions::default().config(),
            &dims,
            RecordingListener(events.clone()),
        );
        let mut processor: Processor = Processor::new();
        let big_b64 = "A".repeat(4 * (crate::osc52::MAX_OSC52_BYTES / 3 + 10));
        let seq = format!("\x1b]52;c;{big_b64}\x07\x1b[5n");
        processor.advance(&mut term, seq.as_bytes());

        let recorded = events.lock().unwrap();
        assert!(
            !recorded
                .iter()
                .any(|e| matches!(e, TermEvent::ClipboardStore(..))),
            "oversized OSC 52 must not emit ClipboardStore"
        );
        assert!(
            recorded
                .iter()
                .any(|e| matches!(e, TermEvent::PtyWrite(s) if s == "\x1b[0n")),
            "DSR fence should still be processed"
        );
    }

    #[test]
    fn bell_event_increments_counter_and_wakes_ui() {
        let mut r = rig();
        assert_eq!(r.term.shared.bell_seq.load(Ordering::SeqCst), 0);
        r.send("\x07");
        settle(&mut r);
        assert_eq!(r.term.shared.bell_seq.load(Ordering::SeqCst), 1);
        r.send("hi\x07\x07");
        settle(&mut r);
        assert_eq!(r.term.shared.bell_seq.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn decscusr_overrides_cursor_shape_and_resets_to_default() {
        let mut r = rig();
        assert_eq!(r.term.term.lock().cursor_style().shape, CursorShape::Block);
        // DECSCUSR 6 = steady beam
        r.send("\x1b[6 q");
        settle(&mut r);
        assert_eq!(
            r.term.term.lock().cursor_style(),
            CursorStyle {
                shape: CursorShape::Beam,
                blinking: false
            }
        );
        // DECSCUSR 3 = blinking underline
        r.send("\x1b[3 q");
        settle(&mut r);
        assert_eq!(
            r.term.term.lock().cursor_style(),
            CursorStyle {
                shape: CursorShape::Underline,
                blinking: true
            }
        );
        // DECSCUSR 0 = reset to user default
        r.send("\x1b[0 q");
        settle(&mut r);
        assert_eq!(r.term.term.lock().cursor_style().shape, CursorShape::Block);
    }

    #[test]
    fn compact_scrollback_preserves_snapshot_search_and_shell_output() {
        let mut r = rig();
        r.send("\x1b]133;C\x07");
        for i in 0..80 {
            if i % 3 == 0 {
                r.send("\r\n");
            } else {
                r.send(&format!("match item {i:02}\r\n"));
            }
        }
        r.send("\x1b]133;D;0\x07\x1b]133;A\x07$ ");
        settle(&mut r);

        let (before_output, before_snap, before_matches) = {
            let mut guard = r.term.term.lock();
            let output = lock(&r.term.shared.shell).last_output(&guard);
            guard.scroll_display(alacritty_terminal::grid::Scroll::Top);
            let mut snap = crate::snapshot::Snapshot::default();
            snap.update(&mut guard, &Theme::default(), 40, 10);
            let mut finder = crate::find::Finder::new();
            finder.set_query("match");
            finder.search(&guard, crate::find::viewport_anchor(&guard));
            let matches: Vec<_> = finder
                .visible(i64::MIN, i64::MAX)
                .map(|(_, s)| *s)
                .collect();
            (
                output,
                snap.rows
                    .iter()
                    .map(|row| row.cells.clone())
                    .collect::<Vec<_>>(),
                matches,
            )
        };

        let freed = r.term.compact_scrollback();
        assert!(freed > 0, "expected compaction to free heap bytes");

        let (after_output, after_snap, after_matches) = {
            let mut guard = r.term.term.lock();
            let output = lock(&r.term.shared.shell).last_output(&guard);
            let mut snap = crate::snapshot::Snapshot::default();
            snap.update(&mut guard, &Theme::default(), 40, 10);
            let mut finder = crate::find::Finder::new();
            finder.set_query("match");
            finder.search(&guard, crate::find::viewport_anchor(&guard));
            let matches: Vec<_> = finder
                .visible(i64::MIN, i64::MAX)
                .map(|(_, s)| *s)
                .collect();
            (
                output,
                snap.rows
                    .iter()
                    .map(|row| row.cells.clone())
                    .collect::<Vec<_>>(),
                matches,
            )
        };

        assert_eq!(after_output, before_output);
        assert_eq!(after_snap, before_snap);
        assert_eq!(after_matches, before_matches);
    }

    #[test]
    fn parser_flood_compacts_periodically_without_losing_lines() {
        let mut r = rig();
        // Send > 2,000 lines so parse_batch hits COMPACT_SCROLL_INTERVAL automatically.
        let mut payload = String::new();
        for i in 0..2_500 {
            payload.push_str(&format!("line {i:04}\r\n"));
        }
        r.send(&payload);
        settle(&mut r);

        let guard = r.term.term.lock();
        assert!(guard.grid().scrolled_lines() >= 2_400);
        // History lines have been compacted below full width (40 cols).
        let history = guard.grid().history_size();
        assert!(history > 0);
        let any_compacted = (-(history as i32)..0)
            .any(|l| guard.grid()[alacritty_terminal::index::Line(l)].len() < 40);
        assert!(
            any_compacted,
            "expected flood compaction to shrink short scrollback rows"
        );
    }

    #[test]
    fn push_notice_does_not_set_stream_dirty_while_session_state_does() {
        let r = rig();
        r.term.shared.push_notice("hello".into());
        assert!(!r.term.shared.stream_dirty.load(Ordering::SeqCst));
        assert_eq!(lock(&r.term.shared.notices).as_slice(), ["hello"]);

        let (wake_tx, _wake_rx) = futures::channel::mpsc::unbounded();
        let shared = Shared::new_for_test(wake_tx);
        shared.push_notice("notice".into());
        assert!(!shared.stream_dirty.load(Ordering::SeqCst));

        // SessionEvent::State still sets stream_dirty.
        r.out
            .send(SessionEvent::State(
                nekoterm_core::stream::StateChange::Connected,
            ))
            .expect("parser alive");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !r.term.shared.stream_dirty.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(r.term.shared.stream_dirty.load(Ordering::SeqCst));
    }

    #[test]
    fn close_inband_auto_skips_queued_and_late_asks() {
        use nekoterm_core::inband::{Collision, DirSink, FileMeta, FileSink, SinkOpen};

        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.txt"), b"existing").expect("write existing");

        let (wake_tx, _wake_rx) = futures::channel::mpsc::unbounded();
        let shared = Arc::new(Shared::new_for_test(wake_tx));

        // 1. Queued ask before close_inband() is answered Skip when close_inband() runs.
        let shared1 = shared.clone();
        let dir1 = dir.path().to_path_buf();
        let h1 = std::thread::spawn(move || {
            let mut sink = DirSink::new(&dir1, Collision::Ask).on_ask(
                move |req| shared1.push_inband_ask(req),
                Duration::from_secs(5),
            );
            sink.open(&FileMeta::file("a.txt", Some(20)))
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock(&shared.inband_queue).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(lock(&shared.inband_queue).len(), 1);
        shared.close_inband();
        assert!(matches!(
            h1.join().expect("thread1").expect("open1"),
            SinkOpen::Skip
        ));

        // 2. Late ask after close_inband() is immediately answered Skip without queuing.
        let shared2 = shared.clone();
        let start = Instant::now();
        let mut sink2 = DirSink::new(dir.path(), Collision::Ask).on_ask(
            move |req| shared2.push_inband_ask(req),
            Duration::from_secs(5),
        );
        let res2 = sink2
            .open(&FileMeta::file("a.txt", Some(20)))
            .expect("open2");
        assert!(matches!(res2, SinkOpen::Skip));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "late ask after close_inband must answer Skip immediately"
        );
        assert!(lock(&shared.inband_queue).is_empty());
    }

    #[test]
    fn alert_trigger_bell_increments_bell_seq() {
        let mut r = rig();
        let matcher = nekoterm_store::triggers::TriggerMatcher::compile(&[
            nekoterm_store::triggers::TriggerRule {
                id: "t1".into(),
                name: "Err".into(),
                enabled: true,
                pattern: "ERROR".into(),
                is_regex: false,
                case_sensitive: true,
                highlight_fg: None,
                highlight_bg: None,
                notify: false,
                bell: true,
            },
        ]);
        r.term.set_triggers(Arc::new(matcher));
        assert_eq!(r.term.shared.bell_seq.load(Ordering::SeqCst), 0);
        r.send("ERROR happened\r\n");
        settle(&mut r);
        assert!(r.term.shared.bell.load(Ordering::SeqCst));
        assert_eq!(r.term.shared.bell_seq.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ris_resets_pending_kitty_chunks_in_same_batch_and_graphics_visible_is_readonly() {
        let mut r = rig();
        // Base64 of 1x1 RGBA [1, 2, 3, 4] = "AQIDBA==".
        let b64 = "AQIDBA==";
        let mid = 4;
        // Batch: start chunked Kitty i=42 (m=1), then RIS (\x1bc), then orphan continuation (m=0).
        let seq = format!(
            "\x1b_Ga=T,f=32,s=1,v=1,i=42,m=1;{}\x1b\\\x1bc\x1b_Gm=0;{}\x1b\\",
            &b64[..mid],
            &b64[mid..]
        );
        r.send(&seq);
        settle(&mut r);
        {
            let g = lock(&r.term.shared.graphics);
            assert_eq!(g.epoch(), 1);
            assert!(
                g.placements().is_empty(),
                "chunk before RIS must not assemble with chunk after RIS"
            );
            assert_eq!(g.image_count(), 0);
        }

        // Now place an image under epoch=1, then query graphics_visible with stale epoch=0.
        let good = format!("\x1b_Ga=T,f=32,s=1,v=1,i=7;{b64}\x1b\\");
        r.send(&good);
        settle(&mut r);
        let stale_meta = crate::shell_state::GridMeta {
            scrolled: 0,
            history: 0,
            display_offset: 0,
            screen_lines: 10,
            epoch: 0,
            alt_screen: false,
            alt_screen_epoch: 0,
        };
        let (_gen, vis) = r.term.shared.graphics_visible(stale_meta);
        assert!(vis.is_empty());
        let g = lock(&r.term.shared.graphics);
        assert_eq!(
            g.epoch(),
            1,
            "stale graphics_visible must never rewind epoch"
        );
        assert_eq!(g.placements().len(), 1);
        assert_eq!(g.image_count(), 1);
    }

    #[test]
    fn resize_remaps_primary_graphics_anchors_and_clears_alt_placements() {
        let mut r = rig();
        let b64 = "AQIDBA==";
        // Print 6 lines on 40x10 screen, then place an image at cursor (line 6).
        for i in 0..6 {
            r.send(&format!("line {i}\r\n"));
        }
        r.send(&format!("\x1b_Ga=T,f=32,s=1,v=1,i=5;{b64}\x1b\\"));
        settle(&mut r);
        let before_line = lock(&r.term.shared.graphics).placements()[0].anchor_line;
        assert_eq!(before_line, 6);

        // Shrink height from 10 to 4 -> top lines push into scrollback, anchor remains valid in visible/history.
        r.term.resize(40, 4);
        let after_shrink = lock(&r.term.shared.graphics).placements()[0].anchor_line;
        // Grow height back to 12 -> lines pulled from history, anchor advances accordingly.
        r.term.resize(40, 12);
        let after_grow = lock(&r.term.shared.graphics).placements()[0].anchor_line;
        assert_ne!(after_shrink, after_grow);
        // Verify cursor's stable line matches after_grow (since cursor stayed on that line).
        let cursor_stable = {
            let term = r.term.term.lock();
            i64::try_from(term.grid().scrolled_lines()).unwrap()
                + i64::from(term.grid().cursor.point.line.0)
        };
        assert_eq!(after_grow, cursor_stable);

        // Enter alt-screen, place an image, resize -> alt-screen placement is cleared.
        r.send(&format!(
            "\x1b[?1049h\x1b_Ga=T,f=32,s=1,v=1,i=8;{b64}\x1b\\"
        ));
        settle(&mut r);
        assert!(
            lock(&r.term.shared.graphics)
                .placements()
                .iter()
                .any(|p| p.alt_screen)
        );
        r.term.resize(40, 10);
        assert!(
            lock(&r.term.shared.graphics)
                .placements()
                .iter()
                .all(|p| !p.alt_screen),
            "alt-screen placements must be cleared on resize"
        );
    }

    #[test]
    fn alt_screen_resize_clears_primary_graphics_placements() {
        let mut r = rig();
        let b64 = "AQIDBA==";
        for i in 0..6 {
            r.send(&format!("line {i}\r\n"));
        }
        r.send(&format!("\x1b_Ga=T,f=32,s=1,v=1,i=5;{b64}\x1b\\"));
        settle(&mut r);
        assert_eq!(lock(&r.term.shared.graphics).placements().len(), 1);

        // Enter alt-screen, place an alt-screen image, then resize while alt-screen is active.
        r.send(&format!(
            "\x1b[?1049h\x1b_Ga=T,f=32,s=1,v=1,i=8;{b64}\x1b\\"
        ));
        settle(&mut r);
        assert_eq!(lock(&r.term.shared.graphics).placements().len(), 2);

        r.term.resize(20, 6);
        assert!(
            lock(&r.term.shared.graphics).placements().is_empty(),
            "resizing in alt-screen must clear both alt-screen and primary placements so stale pre-reflow anchors never survive"
        );
    }

    #[test]
    fn fleet_capture_tracks_atomics_and_captures_only_when_armed() {
        use crate::ui::fleet_diff::FleetMarkEvent;
        let mut r = rig();
        // Disarmed by default: atomics update, queue stays empty.
        r.send("\x1b]133;A\x07$ \x1b]133;B\x07echo one\r\n\x1b]133;C\x07one\r\n\x1b]133;D;0\x07");
        settle(&mut r);
        assert_eq!(r.term.shared.fleet_snapshot_meta(), (1, 0, true, true));
        assert!(r.term.shared.take_fleet_marks().is_empty());

        // Arm capture: next command emits CommandStarted + CommandFinished with bounded output.
        r.term.shared.set_fleet_capture_armed(true);
        r.send(
            "\x1b]133;A\x07$ \x1b]133;B\x07echo two\r\n\x1b]133;C\x07two-line\r\n\x1b]133;D;42\x07",
        );
        settle(&mut r);
        assert_eq!(r.term.shared.fleet_snapshot_meta(), (2, 0, true, true));
        let marks = r.term.shared.take_fleet_marks();
        assert_eq!(marks.len(), 2);
        assert!(matches!(
            &marks[0],
            FleetMarkEvent::CommandStarted {
                command_seq: 2,
                hidden: false,
                ..
            }
        ));
        assert!(matches!(
            &marks[1],
            FleetMarkEvent::CommandFinished {
                command_seq: 2,
                exit_code: Some(42),
                output: Some(out),
                hidden: false,
                ..
            } if out == "two-line"
        ));

        // Queue is bounded at 8 and cleared on disarm.
        for i in 0..6 {
            r.send(&format!(
                "\x1b]133;A\x07$ \x1b]133;B\x07cmd{i}\r\n\x1b]133;C\x07out{i}\r\n\x1b]133;D;0\x07"
            ));
        }
        settle(&mut r);
        assert!(lock(&r.term.shared.fleet_marks).len() <= 8);
        r.term.shared.set_fleet_capture_armed(false);
        assert!(r.term.shared.take_fleet_marks().is_empty());
    }

    #[test]
    fn disarm_never_leaves_a_racing_mark_in_queue() {
        use crate::ui::fleet_diff::FleetMarkEvent;
        use std::sync::atomic::AtomicBool;

        let (wake_tx, _wake_rx) = futures::channel::mpsc::unbounded();
        let shared = Arc::new(Shared::new(80, 24, wake_tx));
        let stop = Arc::new(AtomicBool::new(false));
        let writer_shared = shared.clone();
        let writer_stop = stop.clone();
        let writer = std::thread::spawn(move || {
            let mut seq = 1u64;
            while !writer_stop.load(Ordering::Relaxed) {
                if writer_shared.fleet_capture_armed.load(Ordering::Acquire) {
                    writer_shared.push_fleet_mark(FleetMarkEvent::CommandStarted {
                        command_seq: seq,
                        command: None,
                        hidden: false,
                        timestamp_ms: 0,
                    });
                    seq = seq.wrapping_add(1);
                } else {
                    std::thread::yield_now();
                }
            }
        });

        for _ in 0..500 {
            shared.set_fleet_capture_armed(true);
            std::thread::yield_now();
            shared.set_fleet_capture_armed(false);
            assert!(
                shared.take_fleet_marks().is_empty(),
                "a mark pushed concurrently must never survive set_fleet_capture_armed(false)"
            );
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().expect("writer thread");
    }

    #[test]
    fn fleet_capture_never_reads_grid_when_input_is_hidden() {
        use crate::ui::fleet_diff::FleetMarkEvent;

        struct HiddenPtySession;
        impl Session for HiddenPtySession {
            fn write(&self, _data: &[u8]) {}
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
            fn kind(&self) -> Option<nekoterm_core::stream::SessionKind> {
                Some(nekoterm_core::stream::SessionKind::Pty)
            }
            fn input_hidden(&self) -> Option<bool> {
                Some(true)
            }
        }

        let (out, rx) = channel();
        let connected = Connected {
            session: Arc::new(HiddenPtySession),
            events: Box::new(FakeEvents(rx)),
        };
        let (term, mut wake) =
            Terminal::start(connected, 40, 10, Arc::new(Theme::default())).expect("start");
        term.shared.set_fleet_capture_armed(true);
        out.send(SessionEvent::Output(Bytes::from_static(
            b"\x1b]133;A\x07$ \x1b]133;B\x07supersecret\r\n\x1b]133;C\x07secret-output\r\n\x1b]133;D;0\x07",
        )))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock(&term.shared.fleet_marks).len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = wake.try_recv();
        let marks = term.shared.take_fleet_marks();
        assert_eq!(marks.len(), 2);
        for ev in &marks {
            match ev {
                FleetMarkEvent::CommandStarted {
                    command, hidden, ..
                } => {
                    assert!(*hidden, "CommandStarted must mark hidden");
                    assert!(
                        command.is_none(),
                        "hidden CommandStarted must never read command"
                    );
                }
                FleetMarkEvent::CommandFinished { output, hidden, .. } => {
                    assert!(*hidden, "CommandFinished must mark hidden");
                    assert!(
                        output.is_none(),
                        "hidden CommandFinished must never read grid cells"
                    );
                }
                FleetMarkEvent::OrphanCommandEnd { hidden, .. } => {
                    assert!(*hidden);
                }
            }
        }
    }

    /// A terminal over a fake session fed `bytes`, waited on until `marks` flight marks arrived
    /// (or, for none, until the text after them is on screen).
    fn flight_marks_of(hidden: bool, bytes: Vec<u8>, marks: usize) -> Vec<FlightMark> {
        struct Fake(bool);
        impl Session for Fake {
            fn write(&self, _data: &[u8]) {}
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
            fn kind(&self) -> Option<nekoterm_core::stream::SessionKind> {
                Some(nekoterm_core::stream::SessionKind::Pty)
            }
            fn input_hidden(&self) -> Option<bool> {
                Some(self.0)
            }
        }
        let (out, rx) = channel();
        let connected = Connected {
            session: Arc::new(Fake(hidden)),
            events: Box::new(FakeEvents(rx)),
        };
        let (term, mut wake) =
            Terminal::start(connected, 40, 10, Arc::new(Theme::default())).expect("start");
        let mut bytes = bytes;
        bytes.extend_from_slice(b"\r\nthe-end");
        out.send(SessionEvent::Output(Bytes::from(bytes))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && (lock(&term.shared.flight_marks).len() < marks
                || !grid_lines(&term).concat().contains("the-end"))
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = wake.try_recv();
        assert!(grid_lines(&term).concat().contains("the-end"));
        term.shared.take_flight_marks()
    }

    const ONE_COMMAND: &[u8] = b"\x1b]133;A\x07$ \x1b]133;B\x07supersecret\r\n\x1b]133;C\x07secret-output\r\n\x1b]133;D;0\x07";

    #[test]
    fn flight_capture_never_reads_grid_when_input_is_hidden() {
        let marks = flight_marks_of(true, ONE_COMMAND.to_vec(), 2);
        assert_eq!(marks.len(), 2);
        assert!(matches!(
            marks[0],
            FlightMark::Started {
                command: None,
                hidden: true,
                ..
            }
        ));
        assert!(matches!(
            marks[1],
            FlightMark::Finished {
                output: None,
                hidden: true,
                ..
            }
        ));
    }

    #[test]
    fn flight_capture_takes_the_command_and_its_output() {
        let marks = flight_marks_of(false, ONE_COMMAND.to_vec(), 2);
        assert!(
            matches!(&marks[0], FlightMark::Started { command: Some(c), .. } if c == "supersecret")
        );
        assert!(
            matches!(&marks[1], FlightMark::Finished { output: Some(o), exit: Some(0), .. }
                if o.contains("secret-output"))
        );
    }

    #[test]
    fn pending_flight_marks_are_capped_and_none_exist_without_shell_integration() {
        let many = ONE_COMMAND.repeat(MAX_FLIGHT_MARKS);
        assert_eq!(
            flight_marks_of(false, many, MAX_FLIGHT_MARKS).len(),
            MAX_FLIGHT_MARKS
        );
        assert!(flight_marks_of(false, b"$ make\r\nok\r\n".to_vec(), 0).is_empty());
    }

    /// D-7: a compacted history row is shorter than the grid is wide (the vendored alacritty
    /// shortens it); writing through `IndexMut` or reading a range past its end must not panic.
    fn compacted_row() -> alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell> {
        use alacritty_terminal::index::Column;
        let mut row =
            alacritty_terminal::grid::Row::<alacritty_terminal::term::cell::Cell>::new(80);
        row[Column(0)].c = 'a';
        row[Column(1)].c = 'b';
        assert!(row.compact() > 0);
        assert!(row.len() < 80);
        row
    }

    #[test]
    fn compacted_row_index_mut_column_past_the_end_grows_the_row() {
        use alacritty_terminal::index::Column;
        let mut row = compacted_row();
        row[Column(40)].c = 'x';
        assert_eq!(row[Column(40)].c, 'x');
        assert_eq!(row[Column(1)].c, 'b');
        assert_eq!(row[Column(41)].c, ' ');
    }

    #[test]
    fn compacted_row_ranges_past_the_end_do_not_panic() {
        use alacritty_terminal::index::Column;
        let mut row = compacted_row();
        let len = row.len();
        // Reads see the stored cells only (the rest are default cells).
        assert_eq!(row[Column(0)..Column(80)].len(), len);
        assert_eq!(row[..Column(80)].len(), len);
        assert_eq!(row[Column(0)..Column(80)][1].c, 'b');
        assert!(row[Column(79)..].is_empty());
        // Writes make the cells exist.
        let w: &mut [_] = &mut row[Column(10)..Column(20)];
        assert_eq!(w.len(), 10);
        let w: &mut [_] = &mut row[..Column(30)];
        assert_eq!(w.len(), 30);
        let w: &mut [_] = &mut row[..=Column(39)];
        assert_eq!(w.len(), 40);
        let w: &mut [_] = &mut row[Column(45)..];
        assert_eq!(w.len(), 0);
        assert_eq!(row.len(), 45);
        assert_eq!(row[Column(1)].c, 'b');
    }

    /// D-7 follow-up: an absurd column index (a caller bug) is a clear panic, not an
    /// allocation failure or an overflow.
    #[test]
    #[should_panic(expected = "largest supported row")]
    fn compacted_row_index_mut_absurd_column_panics_clearly() {
        use alacritty_terminal::index::Column;
        let mut row = compacted_row();
        row[Column(usize::MAX / 2)].c = 'x';
    }

    #[test]
    fn line_timestamps_store_preserves_first_arrival_prunes_and_resets_on_epoch() {
        let mut ts = LineTimestamps::default();
        let s1 = LineStamp {
            wall_ms_of_day: 1_000,
            mono_ns: 100_000_000,
        };
        let s2 = LineStamp {
            wall_ms_of_day: 2_000,
            mono_ns: 200_000_000,
        };
        // First arrival wins for an already-stamped line.
        ts.record_range(1, 0, 2, 0, s1);
        ts.record_range(1, 2, 4, 0, s2);
        let meta = crate::shell_state::GridMeta {
            epoch: 1,
            scrolled: 0,
            history: 0,
            display_offset: 0,
            screen_lines: 5,
            alt_screen: false,
            alt_screen_epoch: 0,
        };
        let (rows, prev) = ts.snapshot_for(meta);
        assert_eq!(prev, None);
        assert_eq!(rows[0], Some(s1));
        assert_eq!(rows[2], Some(s1), "partial line keeps first arrival stamp");
        assert_eq!(rows[3], Some(s2));

        // Pruning drops rows older than oldest.
        ts.sync(1, 3);
        let (rows2, _) = ts.snapshot_for(meta);
        assert_eq!(rows2[0], None);
        assert_eq!(rows2[2], None);
        assert_eq!(rows2[3], Some(s2));

        // Epoch change (RIS) clears stored timestamps.
        ts.sync(2, 0);
        assert!(ts.is_empty());
    }

    #[test]
    fn line_timestamps_track_output_skip_trailing_empty_and_remap_on_resize() {
        let mut r = rig();
        // Disabled by default: zero stamps recorded.
        r.term.shared.notify.clear();
        r.send("untracked\r\n");
        r.next_wake();
        assert!(lock(&r.term.shared.line_timestamps).is_empty());

        // Enable tracking (Serial tabs): records output lines, skips trailing empty line after `\n`,
        // preserves first-arrival on multi-chunk partial lines, and remaps across column reflow.
        r.term
            .shared
            .track_line_timestamps
            .store(true, Ordering::Relaxed);
        r.term.shared.notify.clear();
        r.send(&format!("{}\r\nhello", "a".repeat(60)));
        r.next_wake();
        let before_count = lock(&r.term.shared.line_timestamps).lines_vec().len();
        assert!(
            before_count >= 2,
            "expected >=2 stamped lines, got {before_count}"
        );

        // Trailing newline alone should not stamp the fresh empty line at col 0.
        let lines_before_nl = lock(&r.term.shared.line_timestamps).lines_vec();
        r.term.shared.notify.clear();
        r.send("\r\n");
        r.next_wake();
        let lines_after_nl = lock(&r.term.shared.line_timestamps).lines_vec();
        assert_eq!(
            lines_after_nl, lines_before_nl,
            "fresh empty line after trailing newline must not be stamped prematurely"
        );

        // Narrowing columns causes reflow; LineAnchors remaps timestamps cleanly without losing them.
        r.term.resize(40, 24);
        assert!(
            !lock(&r.term.shared.line_timestamps).is_empty(),
            "timestamps must survive primary-grid reflow resize"
        );
    }

    #[test]
    fn line_timestamps_survive_alt_screen_enter_and_exit() {
        let mut r = rig();
        r.term
            .shared
            .track_line_timestamps
            .store(true, Ordering::Relaxed);
        r.term.shared.notify.clear();
        r.send("boot line 1\r\nboot line 2\r\n");
        r.next_wake();
        let before = lock(&r.term.shared.line_timestamps).lines_vec();
        assert_eq!(
            before.len(),
            2,
            "expected 2 stamped primary lines: {before:?}"
        );

        // Enter alt-screen, draw output there (must not overwrite or wipe primary timestamps), then exit.
        r.term.shared.notify.clear();
        r.send("\x1b[?1049hALT SCREEN CONTENT\r\n");
        r.next_wake();
        {
            let guard = r.term.term.lock();
            let meta = crate::shell_state::GridMeta::from_term(&guard);
            assert!(meta.alt_screen);
            let (rows, _) = r.term.shared.line_timestamps_for(meta);
            assert!(rows.is_empty(), "alt-screen snapshot must hide timestamps");
        }

        r.term.shared.notify.clear();
        r.send("\x1b[?1049l");
        r.next_wake();
        let after = lock(&r.term.shared.line_timestamps).lines_vec();
        assert_eq!(
            after, before,
            "primary-grid timestamps must remain intact after exiting alt-screen"
        );
    }
}
