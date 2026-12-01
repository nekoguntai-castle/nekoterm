//! The terminal view: draws the emulator's visible grid and turns keyboard,
//! mouse, IME and clipboard input into session bytes.

use crate::keys::{Mods, key_to_bytes_with_mode};
use crate::mouse::{self, Button, Kind, Report, Wheel};
use crate::pacer::Pacer;
use crate::runs::{CellView, Underline, bg_spans, text_segments};
use crate::session::{Connected, LocalSession, SessionEnd};
use crate::snapshot::{Snapshot, grid_point, selection_cols};
use crate::stats;
use crate::terminal::{EmuOptions, Terminal};
use crate::theme::{Theme, hsla};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::CursorShape;
use futures::StreamExt;
use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, Corners, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, Font, FontFallbacks, FontStyle,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, RenderImage, ScrollDelta,
    ScrollWheelEvent, ShapedLine, Size, StrikethroughStyle, Styled, TextRun, UTF16Selection,
    UnderlineStyle, Window, canvas, div, fill, outline, point, px, size,
};
use nekoterm_core::shell_integration::WorkingDir;
use nekoterm_core::shell_integration::marks::LineId;
use nekoterm_core::terminal::graphics::Placement;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;
use unicode_width::UnicodeWidthChar;

#[cfg(all(test, not(windows)))]
mod copy_select_tests;
mod find_ui;
#[cfg(all(test, not(windows)))]
mod osc_tests;

pub(crate) const PADDING: f32 = 4.0;
pub(crate) const FONT_SIZE: f32 = 14.0;
/// Half a blink period: the cursor is on for this long, then off for this long.
pub const BLINK_HALF: std::time::Duration = std::time::Duration::from_millis(530);
/// The cursor stops blinking (and stays solid) after this long without typing or output, like
/// VTE's `gtk-cursor-blink-timeout`. gpui 0.2.2 repaints the whole window for every frame (there
/// is no damage region to restrict a repaint to the cursor cell), so on software rendering each
/// blink frame costs about 50 ms of CPU; an idle focused terminal therefore stops after this
/// long instead of spending that for ever. Typing or output starts it again.
pub const BLINK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Has the blink timer run long enough without activity to stop?
pub fn blink_timed_out(since_activity: std::time::Duration) -> bool {
    since_activity >= BLINK_TIMEOUT
}

/// Everything a terminal view takes from the application settings; changed live through
/// [`TerminalView::apply`].
#[derive(Clone, Debug)]
pub struct TermSettings {
    pub font: Font,
    pub font_size: f32,
    /// Render programming font ligatures (`ui.font_ligatures`).
    pub font_ligatures: bool,
    pub scrollback_lines: u32,
    pub cursor_style: nekoterm_store::settings::CursorStyle,
    pub cursor_blink: bool,
    pub copy_on_select: bool,
    /// What a right click does (`ui.right_click`).
    pub right_click: crate::term_menu::RightClick,
    /// Render inline terminal graphics (`ui.terminal_graphics`).
    pub terminal_graphics: bool,
    /// Show sticky prompt header when scrolled inside a command block (`ui.sticky_prompt`).
    pub sticky_prompt: bool,
    /// OSC 52 clipboard write policy (`ui.osc52`).
    pub osc52: crate::osc52::Osc52Mode,
    /// Terminal notification policy (`ui.notifications`).
    pub notifications: crate::notifications::NotifyMode,
    /// Session logging of a tab started with these settings (`None`: not logging).
    pub log: Option<crate::streams::logging::LogSpec>,
    /// Opacity of the default background fill (below 1 only with a window backdrop on).
    pub bg_alpha: f32,
    /// The background picture (decoded), with how it is placed and dimmed.
    pub bg_image: Option<crate::bg_image::Paint>,
    /// Minimum text contrast (0 = off); applied through the theme (`Theme::min_contrast`).
    pub min_contrast: f32,
    /// Compiled keyword highlight and alert trigger rules (`ui.triggers`).
    pub triggers: Arc<nekoterm_store::triggers::TriggerMatcher>,
    /// Show live Linux server resource metrics in SSH panes (`ui.ssh_resource_bar`).
    pub ssh_resource_bar: bool,
}

impl Default for TermSettings {
    fn default() -> Self {
        let mut font = gpui::font("monospace");
        font.features = crate::ligatures::font_features(false);
        TermSettings {
            font,
            font_size: FONT_SIZE,
            font_ligatures: false,
            scrollback_lines: crate::terminal::SCROLLBACK_LINES as u32,
            cursor_style: nekoterm_store::settings::CursorStyle::Block,
            cursor_blink: false,
            copy_on_select: false,
            right_click: crate::term_menu::RightClick::Menu,
            terminal_graphics: true,
            sticky_prompt: true,
            osc52: crate::osc52::Osc52Mode::Write,
            notifications: crate::notifications::NotifyMode::Background,
            log: None,
            bg_alpha: 1.0,
            bg_image: None,
            min_contrast: 0.0,
            triggers: Arc::new(nekoterm_store::triggers::TriggerMatcher::default()),
            ssh_resource_bar: false,
        }
    }
}

impl TermSettings {
    fn emu(&self) -> EmuOptions {
        use alacritty_terminal::vte::ansi::CursorShape;
        use nekoterm_store::settings::CursorStyle as S;
        EmuOptions {
            scrollback_lines: self.scrollback_lines as usize,
            cursor_shape: match self.cursor_style {
                S::Block => CursorShape::Block,
                S::Beam => CursorShape::Beam,
                S::Underline => CursorShape::Underline,
            },
            osc52: self.osc52,
        }
    }
}

/// `c` with its opacity set to `a` (a window backdrop lets the default background show through).
fn with_alpha(mut c: gpui::Hsla, a: f32) -> gpui::Hsla {
    c.a = a;
    c
}

/// Should the cursor blink timer exist right now? Every condition must hold, so an
/// unfocused window, a background tab, a finished session or a hidden cursor costs no wake-ups.
pub fn blink_wanted(
    enabled: bool,
    focused: bool,
    window_active: bool,
    cursor_visible: bool,
    ended: bool,
) -> bool {
    enabled && focused && window_active && cursor_visible && !ended
}

/// The on/off phase of a blinking cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlinkPhase {
    on: bool,
}

impl Default for BlinkPhase {
    fn default() -> Self {
        BlinkPhase { on: true }
    }
}

impl BlinkPhase {
    pub fn toggle(&mut self) {
        self.on = !self.on;
    }
    /// Typing or output: solid again.
    pub fn reset(&mut self) {
        self.on = true;
    }
    /// Draw the cursor? Always when no timer runs (`blinking` false), else per phase.
    pub fn visible(&self, blinking: bool) -> bool {
        !blinking || self.on
    }
}

/// Columns and rows of a grid filling the content area for the given cell size (pure part of
/// [`estimate_grid_for`]).
pub fn grid_for(cw: f32, lh: f32, content_w: f32, content_h: f32) -> (u16, u16) {
    let pad = PADDING * 2.0;
    let cols = ((content_w - pad) / cw.max(1.0)).floor().clamp(20.0, 500.0);
    let rows = ((content_h - pad) / lh.max(1.0)).floor().clamp(5.0, 200.0);
    (cols as u16, rows as u16)
}

/// Columns and rows a terminal filling `content` would have in this font and size.
pub fn estimate_grid_for(
    window: &Window,
    font: &Font,
    font_size: f32,
    content: Size<Pixels>,
) -> (u16, u16) {
    let m = Metrics::measure(window, font, font_size);
    grid_for(
        f32::from(m.cw),
        f32::from(m.lh),
        f32::from(content.width),
        f32::from(content.height),
    )
}
/// Families tried in order; the first one the system has wins.
const FONT_CANDIDATES: &[&str] = &[
    "JetBrains Mono",
    "DejaVu Sans Mono",
    "Menlo",
    "Consolas",
    "Liberation Mono",
    "Noto Sans Mono",
    "Cascadia Mono",
    "Courier New",
];
/// Used for glyphs the main font lacks (CJK and friends).
const FALLBACK_FONTS: &[&str] = &[
    "Noto Sans Mono CJK JP",
    "Noto Sans CJK JP",
    "Droid Sans Fallback",
    "PingFang SC",
    "Hiragino Sans",
    "Microsoft YaHei",
    "DejaVu Sans",
];

/// Pick the terminal font from what the system actually has.
pub fn pick_font(available: &[String]) -> Font {
    let has = |n: &str| available.iter().any(|a| a == n);
    let family = FONT_CANDIDATES
        .iter()
        .find(|n| has(n))
        .copied()
        .unwrap_or("monospace");
    let fallbacks: Vec<String> = FALLBACK_FONTS
        .iter()
        .filter(|n| has(n))
        .map(|n| (*n).to_string())
        .collect();
    let mut f = gpui::font(family);
    if !fallbacks.is_empty() {
        f.fallbacks = Some(FontFallbacks(Arc::new(fallbacks)));
    }
    f
}

/// Something the user typed into a terminal, in a form every other terminal can encode for itself
/// (broadcast typing: each receiving pane applies its own cursor-key, keypad and bracketed-paste
/// modes, never the sender's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Typed {
    /// A key the terminal turned into bytes (text, Enter, Ctrl+C, arrows, ...).
    Key {
        key: String,
        key_char: Option<String>,
        mods: Mods,
        /// The sending terminal's input gate said, before it sent this, that what is typed is
        /// hidden (a no-echo password).
        hidden: bool,
    },
    /// Text the user committed (IME, dead keys).
    Text { text: String, hidden: bool },
}

impl Typed {
    /// The sending terminal's gate said this is hidden (a no-echo password).
    pub fn hidden(&self) -> bool {
        match self {
            Typed::Key { hidden, .. } | Typed::Text { hidden, .. } => *hidden,
        }
    }
}

pub enum ViewEvent {
    TitleChanged,
    /// The user typed this into the view and the view sent it on. Nothing acts on it unless
    /// broadcast typing is on.
    Typed(Typed),
    /// The user asked to paste this text (Ctrl+Shift+V, Shift+Insert); `hidden` as for
    /// [`Typed`]. The host answers with [`TerminalView::paste_text`] for this view and, under
    /// broadcast typing, for the others.
    PasteRequested {
        text: String,
        hidden: bool,
    },
    /// A right click that opens the terminal menu (the host draws it and runs the answer).
    ContextMenu(crate::term_menu::MenuRequest),
    /// A message from NekoTerm itself about this session (log trouble, link state). It is shown
    /// in chrome by whoever hosts the view, never drawn into the grid, so output cannot forge it.
    Notice(String),
    /// The session is over (emitted once), with the reason.
    Ended(SessionEnd),
    /// Output that changed the screen arrived, or the bell rang (`bell`), since the last look:
    /// the host marks the tab when it is not on screen (`tab_activity`).
    Activity {
        bell: bool,
    },
    /// An alert trigger rule with `notify = true` matched newly arriving output (rate-limited).
    TriggerAlert(String),
    /// A sanitized terminal notification (`OSC 9`, `OSC 777`, `OSC 99`) allowed by `ui.notifications`.
    Notification {
        title: String,
        body: String,
    },
}

/// Size of one cell in the terminal font.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub cw: Pixels,
    pub lh: Pixels,
}

impl Metrics {
    pub fn measure(window: &Window, font: &Font, font_size: f32) -> Metrics {
        let ts = window.text_system();
        let size = px(font_size);
        let id = ts.resolve_font(font);
        let cw = ts
            .advance(id, size, 'm')
            .map(|s| s.width)
            .unwrap_or(size * 0.6);
        let lh = (ts.ascent(id, size) + ts.descent(id, size).abs()).ceil();
        Metrics { cw, lh }
    }
}

/// Where the grid sits in the window, derived from the view's bounds and the
/// cell metrics. It is a pure function of those two, so it cannot go stale:
/// whenever the bounds change (paint, window resize, a hidden tab being
/// resized) the layout is recomputed from them, never cached on its own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridLayout {
    pub origin: Point<Pixels>,
    pub cw: Pixels,
    pub lh: Pixels,
    pub cols: usize,
    pub rows: usize,
}

impl GridLayout {
    pub fn compute(bounds: Bounds<Pixels>, m: Metrics) -> GridLayout {
        let pad = px(PADDING);
        let cols = (f32::from(bounds.size.width - pad * 2.0) / f32::from(m.cw))
            .floor()
            .max(1.0) as usize;
        let rows = (f32::from(bounds.size.height - pad * 2.0) / f32::from(m.lh))
            .floor()
            .max(1.0) as usize;
        GridLayout {
            origin: point(bounds.origin.x + pad, bounds.origin.y + pad),
            cw: m.cw,
            lh: m.lh,
            cols: cols.min(usize::from(u16::MAX)),
            rows: rows.min(usize::from(u16::MAX)),
        }
    }

    /// The cell under a window position (clamped to the grid) and the half of
    /// the cell the position is in.
    pub fn cell_at(&self, pos: Point<Pixels>) -> (usize, usize, Side) {
        let x = f32::from(pos.x - self.origin.x);
        let y = f32::from(pos.y - self.origin.y);
        let cw = f32::from(self.cw);
        let col = (x / cw).floor().clamp(0.0, (self.cols.max(1) - 1) as f32) as usize;
        let row = (y / f32::from(self.lh))
            .floor()
            .clamp(0.0, (self.rows.max(1) - 1) as f32) as usize;
        let side = if (x - col as f32 * cw) < cw / 2.0 {
            Side::Left
        } else {
            Side::Right
        };
        (col, row, side)
    }

    /// The grid point (scrollback aware) and cell side for a selection at `pos`.
    pub fn selection_point(&self, pos: Point<Pixels>, display_offset: usize) -> (GridPoint, Side) {
        let (col, row, side) = self.cell_at(pos);
        (grid_point(col, row, display_offset), side)
    }
}

/// The title to show: what the shell last set, or the tab's default after a reset.
/// The title is text chosen by whatever runs in the terminal (OSC 0/2), so it is sanitised and
/// capped before it can reach the tab strip, the window title or a confirmation dialog.
pub fn resolve_title(stored: Option<String>, default: &str) -> String {
    match stored {
        Some(t) => crate::ui::display::title_text(&t, default),
        None => default.to_string(),
    }
}

/// The status line of a local tab whose shell ended without closing the tab.
pub fn status_line(end: &SessionEnd) -> String {
    match end {
        SessionEnd::Exited(n) => format!(
            "[process exited with status {}]",
            nekoterm_core::stream::exit_status_text(*n)
        ),
        SessionEnd::Signaled(s) => format!("[killed by signal {s}]"),
        other => format!("[{}]", other.describe()),
    }
}

/// Precomputed background quad of a row.
struct BgQuad {
    col: usize,
    cols: usize,
    color: gpui::Hsla,
}

/// Cached shaped text of one row, valid while the row's generation and trigger generation are unchanged.
#[derive(Default)]
struct RowShape {
    generation: u64,
    triggers_gen: u64,
    bg: Vec<BgQuad>,
    segs: Vec<(usize, ShapedLine)>,
}

/// Cached shaped glyph under the focused block cursor.
struct CursorGlyph {
    row_gen: u64,
    col: usize,
    font_size_bits: u32,
    color: alacritty_terminal::vte::ansi::Rgb,
    line: ShapedLine,
}

/// Everything painting keeps between frames.
#[derive(Default)]
struct Frame {
    snap: Snapshot,
    shapes: Vec<RowShape>,
    gutter: Vec<crate::shell_state::GutterMark>,
    snap_gen: u64,
    snap_grid_gen: u64,
    sel_gen: u64,
    cursor_glyph: Option<CursorGlyph>,
    gfx_gen: u64,
    gfx_placements: Vec<(Placement, u32, u32)>,
    image_cache: HashMap<u64, Arc<RenderImage>>,
    stale_images: Vec<Arc<RenderImage>>,
}

/// How a local tab starts its shell: builds the spawn spec for a grid size, and optionally
/// types a startup command once the shell is up.
#[derive(Clone)]
pub struct LocalLaunch {
    pub spec: Arc<dyn Fn(u16, u16) -> nekoterm_core::SpawnSpec + Send + Sync>,
    pub post_input: Option<String>,
}

/// The least time between two changes of the reported working directory reaching the host (the
/// window title is rebuilt each time).
pub const SHELL_EMIT_GAP: std::time::Duration = std::time::Duration::from_millis(250);

/// Per-session live interaction, shell-dir throttle, and cursor-blink state. Dropped automatically
/// when the session ends or restarts so no stale state can leak into the next session.
struct LiveSession {
    terminal: Terminal,
    token: u64,
    _wake_task: gpui::Task<()>,
    scroll_acc: f32,
    /// The mouse button whose press was reported to the application.
    reported: Option<Button>,
    /// A left press on this grid started a selection that the next release ends. Only that release
    /// copies (copy on select); a release after a press elsewhere (a tab, the sidebar) never does.
    selecting: SelectGesture,
    /// Last cell a motion report was sent for.
    last_cell: Option<(usize, usize)>,
    /// IME composition (preedit) text, drawn at the cursor.
    marked: Option<String>,
    /// When a change of the reported working directory last reached the host (see `SHELL_EMIT_GAP`).
    shell_emitted: Option<Instant>,
    /// The timer that delivers a change that arrived too soon after the last one.
    shell_flush: Option<gpui::Task<()>>,
    /// The directory last shown for this pane (what `shown_dir` said when the host last heard).
    shell_shown: Option<(WorkingDir, bool)>,
    /// A background `platform::foreground(pid)` check is running right now.
    shell_checking: bool,
    /// Another check was requested while `shell_checking` was true.
    shell_recheck: bool,
    /// Repaint pacer shared with the keystroke handler so input resets flooding immediately.
    pacer: std::rc::Rc<std::cell::RefCell<Pacer>>,
    /// Output arrived while `!visible`; flushed once on becoming visible.
    hidden_dirty: bool,
    blink: BlinkPhase,
    blink_task: Option<gpui::Task<()>>,
    /// Output or typing happened: restart the blink timer at the next sync so the cursor stays solid.
    blink_restart: bool,
    /// The blink timer stopped after `BLINK_TIMEOUT` of inactivity; the cursor stays solid until
    /// the next key press or output.
    blink_expired: bool,
}

/// An ended session retains its terminal buffer for scrollback/selection/copy while dropping all
/// live timers, wake tasks, IME composition, and mouse-reporting state.
struct EndedSession {
    terminal: Terminal,
    end: SessionEnd,
    shell_shown: Option<(WorkingDir, bool)>,
    scroll_acc: f32,
    selecting: SelectGesture,
}

/// Explicit lifecycle of a [`TerminalView`] session, replacing split `terminal`/`ended`/
/// `ended_sent`/`error`/`session_token` fields.
enum ViewLifecycle {
    Empty,
    Running(Box<LiveSession>),
    Ended(Box<EndedSession>),
    Failed(String),
}

impl ViewLifecycle {
    fn terminal(&self) -> Option<&Terminal> {
        match self {
            ViewLifecycle::Running(s) => Some(&s.terminal),
            ViewLifecycle::Ended(s) => Some(&s.terminal),
            ViewLifecycle::Empty | ViewLifecycle::Failed(_) => None,
        }
    }

    fn terminal_mut(&mut self) -> Option<&mut Terminal> {
        match self {
            ViewLifecycle::Running(s) => Some(&mut s.terminal),
            ViewLifecycle::Ended(s) => Some(&mut s.terminal),
            ViewLifecycle::Empty | ViewLifecycle::Failed(_) => None,
        }
    }

    fn running(&self) -> Option<&LiveSession> {
        match self {
            ViewLifecycle::Running(s) => Some(s),
            _ => None,
        }
    }

    fn running_mut(&mut self) -> Option<&mut LiveSession> {
        match self {
            ViewLifecycle::Running(s) => Some(s),
            _ => None,
        }
    }

    fn ended(&self) -> Option<&SessionEnd> {
        match self {
            ViewLifecycle::Ended(s) => Some(&s.end),
            _ => None,
        }
    }

    fn is_ended(&self) -> bool {
        matches!(self, ViewLifecycle::Ended(_))
    }

    fn error(&self) -> Option<&str> {
        match self {
            ViewLifecycle::Failed(e) => Some(e.as_str()),
            _ => None,
        }
    }

    fn selecting_mut(&mut self) -> Option<&mut SelectGesture> {
        match self {
            ViewLifecycle::Running(s) => Some(&mut s.selecting),
            ViewLifecycle::Ended(s) => Some(&mut s.selecting),
            ViewLifecycle::Empty | ViewLifecycle::Failed(_) => None,
        }
    }

    fn scroll_acc_mut(&mut self) -> Option<&mut f32> {
        match self {
            ViewLifecycle::Running(s) => Some(&mut s.scroll_acc),
            ViewLifecycle::Ended(s) => Some(&mut s.scroll_acc),
            ViewLifecycle::Empty | ViewLifecycle::Failed(_) => None,
        }
    }
}

pub struct TerminalView {
    lifecycle: ViewLifecycle,
    /// The find bar, while it is open (`find_ui`).
    find: Option<find_ui::FindBar>,
    focus: FocusHandle,
    theme: Arc<Theme>,
    font: Font,
    font_size: f32,
    settings: TermSettings,
    metrics: Option<Metrics>,
    /// The area the grid is drawn in (window coordinates). Set by paint, and by
    /// the window for tabs that are not shown.
    bounds: Option<Bounds<Pixels>>,
    frame: Frame,
    default_title: String,
    pub title: String,
    /// A local shell that Enter can start again after it ended.
    restartable: bool,
    /// Broadcast typing is active on this window, so `on_key_down` reads `tcgetattr` and emits `ViewEvent::Typed`.
    broadcast_active: bool,
    /// Whether this pane is currently on screen (not on a background tab or behind a zoom).
    visible: bool,
    /// How to start the local shell (default shell when `None`); used again on restart.
    local_launch: Option<LocalLaunch>,
    /// Cached sticky prompt state keyed by `(content_gen, sticky_prompt_enabled)`.
    sticky_cache: Option<(u64, bool, Option<crate::shell_state::StickyPrompt>)>,
    /// Bumped whenever `settings.triggers` changes so cached `RowShape` entries re-shape.
    triggers_gen: u64,
    /// Per-rule + cross-rule rate limiter for `TriggerAlert` notifications.
    trigger_alerts: TriggerRateLimiter,
    _subs: Vec<gpui::Subscription>,
}

const TRIGGER_ALERT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(2);
const MAX_TRIGGER_ALERTS_PER_WINDOW: usize = 4;

#[derive(Default)]
struct TriggerRateLimiter {
    last_by_rule: std::collections::HashMap<String, Instant>,
    burst: std::collections::VecDeque<Instant>,
}

impl TriggerRateLimiter {
    fn allow(&mut self, rule_id: &str, now: Instant) -> bool {
        while let Some(&front) = self.burst.front() {
            if now.saturating_duration_since(front) >= TRIGGER_ALERT_COOLDOWN {
                self.burst.pop_front();
            } else {
                break;
            }
        }
        if self.burst.len() >= MAX_TRIGGER_ALERTS_PER_WINDOW {
            return false;
        }
        if self.last_by_rule.len() > 64 {
            self.last_by_rule
                .retain(|_, at| now.saturating_duration_since(*at) < TRIGGER_ALERT_COOLDOWN);
        }
        let ok = self
            .last_by_rule
            .get(rule_id)
            .is_none_or(|at| now.saturating_duration_since(*at) >= TRIGGER_ALERT_COOLDOWN);
        if ok {
            self.last_by_rule.insert(rule_id.to_string(), now);
            self.burst.push_back(now);
        }
        ok
    }
}

impl EventEmitter<ViewEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalView {
    fn blank(
        settings: TermSettings,
        theme: Arc<Theme>,
        title: String,
        restartable: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        TerminalView {
            font: settings.font.clone(),
            font_size: settings.font_size,
            settings,
            lifecycle: ViewLifecycle::Empty,
            find: None,
            focus: cx.focus_handle(),
            theme,
            metrics: None,
            bounds: None,
            frame: Frame::default(),
            default_title: title.clone(),
            title,
            restartable,
            broadcast_active: false,
            visible: true,
            local_launch: None,
            sticky_cache: None,
            triggers_gen: 0,
            trigger_alerts: TriggerRateLimiter::default(),
            _subs: Vec::new(),
        }
    }

    /// A local tab started from `launch` (custom shell, arguments, directory, environment). It
    /// takes over `prefetched`, a shell already started with the same launch (see
    /// `root::prefetch_shell`), when there is one; that shell started before the window size was
    /// known, so it is resized to `cols` x `rows` first.
    #[allow(clippy::too_many_arguments)]
    pub fn new_launch(
        settings: TermSettings,
        theme: Arc<Theme>,
        title: String,
        launch: LocalLaunch,
        prefetched: Option<Connected>,
        cols: u16,
        rows: u16,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::blank(settings, theme.clone(), title, true, cx);
        view.local_launch = Some(launch);
        let connected = match prefetched {
            Some(c) => {
                c.session.resize(cols, rows);
                Ok(c)
            }
            None => view.spawn_local(cols, rows),
        };
        let started = connected.and_then(|c| view.start_term(c, cols, rows, theme, None));
        view.install(started, cx);
        view
    }

    /// Start the emulator for a connected session, opening the tab's session log first when it has
    /// one, so the log holds everything from the first byte.
    fn start_term(
        &mut self,
        c: Connected,
        cols: u16,
        rows: u16,
        theme: Arc<Theme>,
        carry: Option<crate::terminal::Carried>,
    ) -> Result<(Terminal, futures::channel::mpsc::UnboundedReceiver<()>), String> {
        let emu = self.settings.emu();
        // The settings as they are when this session starts (`TermSettings::log`); opening the file
        // happens on the log's writer thread, so nothing here can wait on a disk.
        let log = self.settings.log.as_ref().map(|s| s.open());
        let (term, wake) = Terminal::start_carrying_with_graphics(
            c,
            cols,
            rows,
            theme,
            emu,
            log,
            carry,
            self.settings.terminal_graphics,
        )?;
        term.set_triggers(self.settings.triggers.clone());
        Ok((term, wake))
    }

    /// What this tab's log is doing, from the live log handle. A tab whose session is over shows
    /// nothing: there is nothing left to record.
    pub fn log_status(&self) -> crate::streams::logging::LogStatus {
        use crate::streams::logging::LogStatus;
        match &self.lifecycle {
            ViewLifecycle::Running(s) if self.session_live() => LogStatus::of(&s.terminal.shared),
            _ => LogStatus::Off,
        }
    }

    /// The session is attached and has not ended (the exit flag is set before the lifecycle moves
    /// to `Ended`).
    pub fn session_live(&self) -> bool {
        matches!(
            &self.lifecycle,
            ViewLifecycle::Running(s)
                if !s.terminal.shared.exited.load(std::sync::atomic::Ordering::SeqCst)
        )
    }

    /// Closing this local pane needs the "still has a running session" question unless every
    /// piece of evidence says it is idle (`close_ask`): the prompt marks, the OS foreground (on
    /// Windows an answer up to 250 ms old, `win_foreground::CACHE_TTL`; elsewhere read now) and
    /// the other programs the shell started.
    pub fn needs_close_question(&self) -> bool {
        use crate::close_ask::{Foreground, LocalLook, Prompt, Session, needs_question};
        let live = self.session_live();
        let Some(t) = self.lifecycle.terminal() else {
            return needs_question(live, Session::Remote);
        };
        let look = match t.session.local_pid() {
            Some(pid) => LocalLook {
                foreground: Foreground::from_os(nekoterm_core::platform::shell_in_foreground(pid)),
                prompt: t
                    .shared
                    .shell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .prompt_state(),
                others: nekoterm_core::platform::session_procs(pid).into(),
            },
            None => LocalLook {
                foreground: Foreground::Unknown,
                prompt: Prompt::Unknown,
                others: crate::close_ask::Others::Unknown,
            },
        };
        needs_question(live, Session::Local(look))
    }

    /// The directory to show for this terminal (window title, tab label), and whether it is a
    /// path of this machine. Returns the cached directory synchronously without blocking the UI
    /// thread (`check_shell_dir` refreshes it in the background).
    pub fn shown_dir(&self) -> Option<(WorkingDir, bool)> {
        match &self.lifecycle {
            ViewLifecycle::Running(s) => s.shell_shown.clone(),
            ViewLifecycle::Ended(s) => s.shell_shown.clone(),
            ViewLifecycle::Empty | ViewLifecycle::Failed(_) => None,
        }
    }

    /// Refresh `shell_shown` off the UI thread (for local shells via `platform::foreground`) or
    /// directly from reported CWD (for remote sessions). Emits `ViewEvent::TitleChanged` only
    /// when the displayed directory actually changed.
    fn check_shell_dir(&mut self, cx: &mut Context<Self>) {
        use std::sync::atomic::Ordering::SeqCst;
        let Some(s) = self.lifecycle.running_mut() else {
            return;
        };
        let reported_changed = s.terminal.shared.shell_dirty.swap(false, SeqCst);
        s.shell_emitted = Some(Instant::now());
        s.shell_flush = None;
        let pid = s.terminal.session.local_pid();
        if let Some(pid) = pid {
            if s.shell_checking {
                s.shell_recheck = true;
                return;
            }
            s.shell_checking = true;
            s.shell_recheck = false;
            let token = s.token;
            let shared = s.terminal.shared.clone();
            cx.spawn(async move |this, cx| {
                let shown = cx
                    .background_executor()
                    .spawn(async move {
                        let os = nekoterm_core::platform::foreground(pid);
                        let reported = shared
                            .shell
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .cwd
                            .clone();
                        crate::shell_state::shown_dir(true, os.as_ref(), reported.as_ref())
                    })
                    .await;
                let _ = this.update(cx, |v, cx| {
                    let Some(s) = v.lifecycle.running_mut() else {
                        return;
                    };
                    if s.token != token {
                        return;
                    }
                    s.shell_checking = false;
                    let emit = if shown != s.shell_shown {
                        s.shell_shown = shown;
                        true
                    } else {
                        false
                    };
                    let recheck = std::mem::take(&mut s.shell_recheck);
                    if emit {
                        cx.emit(ViewEvent::TitleChanged);
                    }
                    if recheck {
                        v.check_shell_dir(cx);
                    }
                });
            })
            .detach();
        } else if reported_changed {
            let reported = s
                .terminal
                .shared
                .shell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cwd
                .clone();
            let shown = crate::shell_state::shown_dir(false, None, reported.as_ref());
            if shown != s.shell_shown {
                s.shell_shown = shown;
                cx.emit(ViewEvent::TitleChanged);
            }
        }
    }

    /// Update whether broadcast typing is active on this window.
    pub fn set_broadcast_active(&mut self, active: bool) {
        self.broadcast_active = active;
    }

    /// Update whether this pane is visible on screen; flushes missed output notifications once
    /// when becoming visible again.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        let dirty = self
            .lifecycle
            .running_mut()
            .is_some_and(|s| std::mem::take(&mut s.hidden_dirty));
        if visible && dirty {
            self.find_follow_output(cx);
            cx.notify();
        }
    }

    /// Where a new local shell opened from this pane starts: the OS's word for the directory of
    /// what runs in the foreground here, and nothing a program printed. `None` for a pane that
    /// is not a local shell, and where the OS cannot say (the default directory is used).
    pub fn start_dir(&self) -> Option<nekoterm_core::shell_integration::OsDir> {
        let pid = self.lifecycle.terminal()?.session.local_pid()?;
        nekoterm_core::platform::foreground(pid).map(|f| f.cwd)
    }
    /// Scroll to the previous or next prompt. `false`: nowhere to go.
    pub fn jump_prompt(&mut self, back: bool, cx: &mut Context<Self>) -> bool {
        let Some(t) = self.lifecycle.terminal() else {
            return false;
        };
        let mut term = t.term.lock();
        let moved = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .jump(&mut term, back);
        if moved {
            t.shared.bump_scroll(&term);
        }
        drop(term);
        if moved {
            cx.notify();
        }
        moved
    }

    /// The output of the last command that ended, to the clipboard. `Some(truncated)` when
    /// something was copied; `None` when there is no such output.
    pub fn copy_last_output(&mut self, cx: &mut Context<Self>) -> Option<bool> {
        let (text, cut) = self.last_command_output()?;
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        Some(cut)
    }

    /// Read the last finished command's output (if shell integration captured it) without touching
    /// the clipboard.
    pub fn last_command_output(&self) -> Option<(String, bool)> {
        let t = self.lifecycle.terminal()?;
        let term = t.term.lock();
        let found = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_output(&term);
        drop(term);
        found.filter(|(s, _)| !s.is_empty())
    }

    /// Read the visible screen rows (bounded to `max_bytes`) for opt-in AI context sharing.
    /// Returns empty when no terminal exists or input is hidden (password prompt).
    pub fn visible_context_text(&self, max_bytes: usize) -> String {
        if self.input_hidden() {
            return String::new();
        }
        let Some(t) = self.lifecycle.terminal() else {
            return String::new();
        };
        let term = t.term.lock();
        let grid = term.grid();
        let cols = grid.columns();
        let rows = grid.screen_lines();
        let mut lines = Vec::with_capacity(rows);
        for r in 0..rows {
            let p = grid_point(0, r, grid.display_offset());
            if p.line < grid.topmost_line() || p.line > grid.bottommost_line() {
                continue;
            }
            let mut line = String::with_capacity(cols);
            for c in 0..cols {
                let cell = &grid[p.line][alacritty_terminal::index::Column(c)];
                if !cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
                {
                    line.push(cell.c);
                }
            }
            lines.push(line.trim_end().to_string());
        }
        drop(term);
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        let joined = lines.join("\n");
        if joined.len() <= max_bytes {
            joined
        } else {
            let mut start = joined.len() - max_bytes;
            while !joined.is_char_boundary(start) && start < joined.len() {
                start += 1;
            }
            joined[start..].to_string()
        }
    }

    /// Select the output of the finished command block whose prompt is at `prompt_line`.
    pub fn select_block_output(&mut self, prompt_line: LineId, cx: &mut Context<Self>) -> bool {
        let Some(t) = self.lifecycle.terminal() else {
            return false;
        };
        let mut term = t.term.lock();
        let span = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .block_output_at_prompt(&term, prompt_line);
        let Some((start, end)) = span else {
            return false;
        };
        let Some(sel) = crate::shell_state::block_selection(&term, start, end) else {
            return false;
        };
        term.selection = Some(sel);
        t.shared.bump_selection(&term);
        drop(term);
        cx.notify();
        true
    }

    /// Copy the output of the finished command block whose prompt is at `prompt_line`.
    pub fn copy_block_output(
        &mut self,
        prompt_line: LineId,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let t = self.lifecycle.terminal()?;
        let term = t.term.lock();
        let mut shell = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (start, end) = shell.block_output_at_prompt(&term, prompt_line)?;
        let (text, cut) = shell.block_output_text(&term, start, end)?;
        drop(shell);
        drop(term);
        if text.is_empty() {
            return None;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        Some(cut)
    }

    /// Scroll so stable line `line_id` sits at the top of the viewport.
    pub fn jump_to_line(&mut self, line_id: LineId, cx: &mut Context<Self>) -> bool {
        let Some(t) = self.lifecycle.terminal() else {
            return false;
        };
        let mut term = t.term.lock();
        let moved = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .jump_to_line(&mut term, line_id);
        if moved {
            t.shared.bump_scroll(&term);
        }
        drop(term);
        if moved {
            cx.notify();
        }
        moved
    }

    pub fn is_casting(&self) -> bool {
        self.lifecycle
            .terminal()
            .is_some_and(|t| t.shared.is_casting())
    }

    pub fn start_asciinema(&self, title: Option<&str>) -> bool {
        self.lifecycle
            .terminal()
            .is_some_and(|t| t.shared.start_asciinema(title))
    }

    pub fn stop_asciinema(&self) -> Option<Vec<u8>> {
        self.lifecycle
            .terminal()
            .and_then(|t| t.shared.stop_asciinema())
    }

    pub fn discard_asciinema(&self) -> bool {
        self.lifecycle
            .terminal()
            .is_some_and(|t| t.shared.discard_asciinema())
    }

    pub fn export_asciinema_snapshot(&self, title: Option<&str>) -> Option<Vec<u8>> {
        let t = self.lifecycle.terminal()?;
        let term = t.term.lock();
        Some(t.shared.export_asciinema_snapshot(&term, title))
    }

    fn current_sticky_prompt(&mut self) -> Option<crate::shell_state::StickyPrompt> {
        if !self.settings.sticky_prompt {
            return None;
        }
        let t = self.lifecycle.terminal()?;
        let content_gen = t
            .shared
            .content_gen
            .load(std::sync::atomic::Ordering::Acquire);
        if let Some((cached_gen, cached_en, ref cached)) = self.sticky_cache
            && cached_gen == content_gen
            && cached_en
        {
            return cached.clone();
        }
        let meta = {
            let term = t.term.lock();
            crate::shell_state::GridMeta::from_term(&term)
        };
        let sticky = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sticky_prompt_for(meta, true);
        self.sticky_cache = Some((content_gen, true, sticky.clone()));
        sticky
    }

    fn block_at_pos(&self, pos: Point<Pixels>) -> Option<LineId> {
        let (l, t) = (self.layout()?, self.lifecycle.terminal()?);
        let (_, row, _) = l.cell_at(pos);
        let line_id = self.frame.snap.first_stable_row.saturating_add(row as i64);
        let term = t.term.lock();
        t.shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .block_at_line(&term, line_id)
            .map(|(p, _, _)| p)
    }

    /// Drain cached and stale GPU `RenderImage` textures through `window.drop_image`.
    pub fn drop_gpu_images(&mut self, window: &mut Window) {
        for (_, img) in self.frame.image_cache.drain() {
            let _ = window.drop_image(img);
        }
        for img in self.frame.stale_images.drain(..) {
            let _ = window.drop_image(img);
        }
        self.frame.gfx_gen = 0;
    }

    fn reset_frame(&mut self, window: Option<&mut Window>) {
        if let Some(w) = window {
            self.drop_gpu_images(w);
            self.frame = Frame::default();
        } else {
            let stale: Vec<_> = self.frame.image_cache.drain().map(|(_, v)| v).collect();
            let mut prev = std::mem::take(&mut self.frame.stale_images);
            prev.extend(stale);
            self.frame = Frame {
                stale_images: prev,
                ..Frame::default()
            };
        }
    }

    /// Start logging a running tab (see `streams::logging`). The file is opened in the background.
    pub fn start_logging(
        &mut self,
        spec: &crate::streams::logging::LogSpec,
    ) -> Result<std::path::PathBuf, String> {
        let s = self
            .lifecycle
            .running()
            .filter(|_| self.session_live())
            .ok_or_else(|| "The tab has no running session.".to_string())?;
        let path = spec.path();
        crate::streams::logging::start(&s.terminal.shared, &spec.eff, &path);
        Ok(path)
    }

    /// The logging settings for the next session this view starts (a restarted shell). A running log
    /// is not touched: settings apply to sessions that start after the change.
    pub fn set_log_spec(&mut self, spec: Option<crate::streams::logging::LogSpec>) {
        self.settings.log = spec;
    }

    /// Stop logging; the file is flushed in the background.
    pub fn stop_logging(&mut self) -> bool {
        self.lifecycle
            .terminal()
            .is_some_and(|t| crate::streams::logging::stop(&t.shared).is_some())
    }

    fn spawn_local(&self, cols: u16, rows: u16) -> Result<Connected, String> {
        match &self.local_launch {
            Some(l) => {
                let c = LocalSession::spawn_spec((l.spec)(cols, rows))?;
                if let Some(p) = &l.post_input {
                    c.session.write(p.as_bytes());
                }
                Ok(c)
            }
            None => LocalSession::spawn(cols, rows),
        }
    }

    /// A view on an already connected session (SSH), started at `cols` x `rows`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_connected_with(
        settings: TermSettings,
        theme: Arc<Theme>,
        title: String,
        connected: Connected,
        carry: Option<crate::terminal::Carried>,
        cols: u16,
        rows: u16,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::blank(settings, theme.clone(), title, false, cx);
        let started = view.start_term(connected, cols, rows, theme, carry);
        view.install(started, cx);
        view
    }

    /// Change font, size, theme, scrollback, cursor and copy-on-select of a running view.
    pub fn apply(
        &mut self,
        settings: &TermSettings,
        theme: Arc<Theme>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let font_changed = settings.font != self.font
            || settings.font_size != self.font_size
            || settings.font_ligatures != self.settings.font_ligatures;
        let theme_changed = *theme != *self.theme;
        let emu_changed = settings.emu() != self.settings.emu();
        let prev_graphics = self.settings.terminal_graphics;
        let triggers_changed = !Arc::ptr_eq(&self.settings.triggers, &settings.triggers);
        let osc52_re_enabled = self.settings.osc52 == crate::osc52::Osc52Mode::Off
            && settings.osc52 != crate::osc52::Osc52Mode::Off;
        let notifs_re_enabled = self.settings.notifications
            == crate::notifications::NotifyMode::Off
            && settings.notifications != crate::notifications::NotifyMode::Off;
        self.font = settings.font.clone();
        self.font_size = settings.font_size;
        // The logging spec is replaced like the rest, whatever it is (also `None`): it only decides
        // how the *next* session of this view starts; the log of the running one is left alone.
        self.settings = settings.clone();
        if let Some(t) = self.lifecycle.terminal() {
            t.shared.set_terminal_graphics(settings.terminal_graphics);
        }
        if prev_graphics && !settings.terminal_graphics {
            self.drop_gpu_images(window);
            self.frame.gfx_placements.clear();
        }
        if triggers_changed {
            self.triggers_gen = self.triggers_gen.wrapping_add(1);
            if let Some(t) = self.lifecycle.terminal() {
                t.set_triggers(settings.triggers.clone());
            }
        }
        if theme_changed {
            self.theme = theme.clone();
            if let Some(t) = self.lifecycle.terminal() {
                t.set_theme(theme);
            }
        }
        if emu_changed && let Some(t) = self.lifecycle.terminal() {
            t.set_options(settings.emu());
        }
        if let Some(t) = self.lifecycle.terminal() {
            if osc52_re_enabled {
                let _ = t.shared.take_clipboard();
            }
            if notifs_re_enabled {
                let _ = t.shared.take_notifications();
            }
        }
        if font_changed {
            self.metrics = None;
            self.ensure_metrics(window);
            self.apply_size();
        }
        if font_changed || theme_changed {
            // Colours and glyph shapes are resolved when a row is snapshotted: start over.
            self.reset_frame(Some(window));
        }
        if let Some(s) = self.lifecycle.running_mut() {
            s.blink_restart = true;
        }
        self.sync_blink(window, cx);
        cx.notify();
    }

    /// Drop cached shaped lines when this tab moves off-screen so hidden tabs do not pin
    /// `ShapedLine` glyph buffers; `snap.rows` and `generation` stay intact for re-shaping on
    /// return.
    pub fn evict_cached_shapes(&mut self) {
        self.frame.shapes.clear();
    }

    /// Start or stop the blink timer to match [`blink_wanted`]. Called on focus and window
    /// activation changes, on settings changes and after every paint (which knows whether
    /// the cursor is visible).
    fn sync_blink(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted = blink_wanted(
            self.settings.cursor_blink,
            self.focus.is_focused(window),
            window.is_window_active(),
            self.frame.snap.cursor.is_some(),
            !self.session_live(),
        );
        let Some(s) = self.lifecycle.running_mut() else {
            return;
        };
        if !wanted {
            // Losing focus (or the cursor) re-arms the timeout for the next time.
            s.blink_expired = false;
            if s.blink_task.take().is_some() {
                s.blink.reset();
                s.blink_restart = false;
                cx.notify();
            }
            return;
        }
        if (s.blink_task.is_some() || s.blink_expired) && !s.blink_restart {
            return;
        }
        s.blink_restart = false;
        s.blink_expired = false;
        s.blink.reset();
        let started = Instant::now();
        s.blink_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(BLINK_HALF).await;
                let go = this
                    .update_in(cx, |v, window, cx| {
                        let still = blink_wanted(
                            v.settings.cursor_blink,
                            v.focus.is_focused(window),
                            window.is_window_active(),
                            v.frame.snap.cursor.is_some(),
                            !v.session_live(),
                        );
                        let Some(s) = v.lifecycle.running_mut() else {
                            return false;
                        };
                        if still && blink_timed_out(started.elapsed()) {
                            // Idle for a while: leave the cursor solid and stop waking up.
                            s.blink.reset();
                            s.blink_task = None;
                            s.blink_expired = true;
                            cx.notify();
                            return false;
                        }
                        if still {
                            s.blink.toggle();
                            cx.notify();
                        } else {
                            s.blink.reset();
                            s.blink_task = None;
                        }
                        still
                    })
                    .unwrap_or(false);
                if !go {
                    break;
                }
            }
        }));
    }

    fn install(
        &mut self,
        started: Result<(Terminal, futures::channel::mpsc::UnboundedReceiver<()>), String>,
        cx: &mut Context<Self>,
    ) {
        match started {
            Ok((terminal, mut wake_rx)) => {
                let shared = terminal.shared.clone();
                let is_local = terminal.session.local_pid().is_some();
                let pacer = std::rc::Rc::new(std::cell::RefCell::new(Pacer::new()));
                let task_pacer = pacer.clone();
                let wake_task = cx.spawn(async move |this, cx| {
                    while wake_rx.next().await.is_some() {
                        // A wake-up after an idle gap repaints at once; one that follows a
                        // recent repaint (or, in a flood, a longer interval) waits it out.
                        let wait = task_pacer.borrow().delay(Instant::now());
                        if !wait.is_zero() {
                            cx.background_executor().timer(wait).await;
                        }
                        task_pacer.borrow_mut().painted(
                            Instant::now(),
                            shared.bytes.load(std::sync::atomic::Ordering::Relaxed),
                        );
                        if this.update(cx, |v, cx| v.on_wake(cx)).is_err() {
                            break;
                        }
                    }
                });
                self.lifecycle = ViewLifecycle::Running(Box::new(LiveSession {
                    terminal,
                    token: next_session_token(),
                    _wake_task: wake_task,
                    scroll_acc: 0.0,
                    reported: None,
                    selecting: SelectGesture::default(),
                    last_cell: None,
                    marked: None,
                    shell_emitted: None,
                    shell_flush: None,
                    shell_shown: None,
                    shell_checking: false,
                    shell_recheck: false,
                    pacer,
                    hidden_dirty: false,
                    blink: BlinkPhase::default(),
                    blink_task: None,
                    blink_restart: false,
                    blink_expired: false,
                }));
                if is_local {
                    self.check_shell_dir(cx);
                }
            }
            Err(e) => self.lifecycle = ViewLifecycle::Failed(e),
        }
    }

    /// A live session is attached (not ended, not failed to start).
    pub fn is_running(&self) -> bool {
        self.session_live()
    }

    /// Identifies the session running in this view: a number no other session of this process has
    /// had, new each time a session is installed (a restart, a reconnect, a serial device
    /// plugged back in), 0 while there is none. A question asked about "this pane" is only
    /// answered into the same session.
    pub fn session_token(&self) -> u64 {
        self.lifecycle.running().map_or(0, |s| s.token)
    }

    /// The emulator of this session, for the one that replaces it (a reconnect), once this one has
    /// shown something or started with an earlier one's text (a failed attempt has nothing new).
    pub fn carry(&self) -> Option<crate::terminal::Carried> {
        let t = self.lifecycle.terminal()?;
        t.has_text().then(|| t.term.clone())
    }

    pub fn terminal(&self) -> Option<&Terminal> {
        self.lifecycle.terminal()
    }

    /// Write raw bytes to the session (used by the self-test).
    pub fn send(&self, data: &[u8]) {
        if let Some(s) = self.lifecycle.running() {
            s.terminal.session.write(data);
        }
    }

    /// The grid layout, derived from the current bounds and metrics.
    pub fn layout(&self) -> Option<GridLayout> {
        Some(GridLayout::compute(self.bounds?, self.metrics?))
    }

    /// Measure the cell size now if it has not been done yet.
    pub fn ensure_metrics(&mut self, window: &Window) -> Metrics {
        let (font, size) = (&self.font, self.font_size);
        let m = *self
            .metrics
            .get_or_insert_with(|| Metrics::measure(window, font, size));
        if let Some(t) = self.lifecycle.terminal() {
            let cw = f32::from(m.cw).round().clamp(1.0, f32::from(u16::MAX)) as u16;
            let lh = f32::from(m.lh).round().clamp(1.0, f32::from(u16::MAX)) as u16;
            t.shared.set_cell_px(cw, lh);
        }
        m
    }

    /// The area the view occupies changed (painted, or the window was resized
    /// while the tab was hidden): recompute the layout and bring the emulator
    /// and the session to the matching size.
    pub fn set_bounds(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        self.ensure_metrics(window);
        self.bounds = Some(bounds);
        self.apply_size();
    }

    /// Resize to a content area of `size` (the window less the tab bar) without waiting for a paint.
    pub fn set_viewport(&mut self, size: Size<Pixels>, window: &Window) {
        let origin = self.bounds.map_or(point(px(0.0), px(0.0)), |b| b.origin);
        self.set_bounds(Bounds::new(origin, size), window);
    }

    fn apply_size(&mut self) {
        let Some(l) = self.layout() else { return };
        let mut resized = false;
        if let Some(t) = self.lifecycle.terminal_mut() {
            let before = t.size();
            t.resize(l.cols as u16, l.rows as u16);
            resized = t.size() != before;
        }
        // Lines were reflowed: the matches have new places.
        if resized {
            self.find_mark_stale();
        }
    }

    fn on_wake(&mut self, cx: &mut Context<Self>) {
        use std::sync::atomic::Ordering::SeqCst;
        let (
            title_changed,
            output,
            bell,
            shell_check,
            fresh_notices,
            fresh_alerts,
            fresh_clipboard,
            fresh_notifs,
            exited,
            stream_dirty,
        ) = {
            let Some(s) = self.lifecycle.running_mut() else {
                return;
            };
            let t = &s.terminal;
            // Clear before looking so a change racing with this wake-up re-arms it.
            t.shared.notify.clear();
            // Load `exited` BEFORE reading `title_dirty`, `activity`, `bell`, `shell_dirty`, and
            // `notices` so any final writes committed by the reader thread before
            // `exited.store(true, SeqCst)` are guaranteed to be drained before `Running -> Ended`
            // drops `_wake_task`.
            let exited = t.shared.exited.load(SeqCst);
            if s.blink_task.is_some() || s.blink_expired {
                s.blink_restart = true;
            }
            let title_changed = t
                .shared
                .title_dirty
                .swap(false, SeqCst)
                .then(|| t.shared.title());
            let output = t.shared.activity.swap(false, SeqCst);
            let bell = t.shared.bell.swap(false, SeqCst);
            let shell_check = t.shared.shell_dirty.load(SeqCst) || t.session.local_pid().is_some();
            let stream_dirty = t.shared.stream_dirty.load(SeqCst);
            // One place drains the queue, for every kind of tab; the host decides where it shows.
            let fresh_notices = std::mem::take(
                &mut *t
                    .shared
                    .notices
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            let fresh_alerts = std::mem::take(
                &mut *t
                    .shared
                    .trigger_alerts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            let fresh_clipboard = t.shared.take_clipboard();
            let fresh_notifs = t.shared.take_notifications();
            (
                title_changed,
                output,
                bell,
                shell_check,
                fresh_notices,
                fresh_alerts,
                fresh_clipboard,
                fresh_notifs,
                exited,
                stream_dirty,
            )
        };
        if !fresh_alerts.is_empty() {
            let now = Instant::now();
            for alert in fresh_alerts {
                if self.trigger_alerts.allow(&alert.rule_id, now) {
                    cx.emit(ViewEvent::TriggerAlert(alert.rule_name));
                }
            }
        }
        if let Some(title) = title_changed {
            self.title = resolve_title(title, &self.default_title);
            cx.emit(ViewEvent::TitleChanged);
        }
        if output || bell {
            cx.emit(ViewEvent::Activity { bell });
        }
        // A report arrived, or this is a local shell whose directory the OS answers for: `cd` in a
        // shell without the snippet sends nothing, but it prints a prompt, which wakes us here.
        if shell_check {
            // A program can send its directory as often as it likes (every prompt, or in a loop):
            // the host hears of it at most once per `SHELL_EMIT_GAP`, and always of the last one.
            let now = Instant::now();
            let wait = self
                .lifecycle
                .running()
                .and_then(|s| s.shell_emitted)
                .map(|at| SHELL_EMIT_GAP.saturating_sub(now.saturating_duration_since(at)))
                .filter(|w| !w.is_zero());
            match wait {
                None => self.check_shell_dir(cx),
                Some(w)
                    if self
                        .lifecycle
                        .running()
                        .is_some_and(|s| s.shell_flush.is_none()) =>
                {
                    let task = cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(w).await;
                        let _ = this.update(cx, |v, cx| {
                            if let Some(s) = v.lifecycle.running_mut() {
                                s.shell_flush = None;
                            }
                            v.check_shell_dir(cx);
                        });
                    });
                    if let Some(s) = self.lifecycle.running_mut() {
                        s.shell_flush = Some(task);
                    }
                }
                Some(_) => {}
            }
        }
        for n in fresh_notices {
            cx.emit(ViewEvent::Notice(n));
        }
        // Drain pending OSC 52 clipboard write (always drain so an Off->Write toggle never fires
        // stale clipboard text later).
        if let Some(text) = fresh_clipboard
            && self.settings.osc52 == crate::osc52::Osc52Mode::Write
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        // Drain pending rate-limited terminal notifications and emit when enabled.
        if self.settings.notifications != crate::notifications::NotifyMode::Off {
            for n in fresh_notifs {
                cx.emit(ViewEvent::Notification {
                    title: n.title,
                    body: n.body,
                });
            }
        }
        if exited {
            // Transition Running -> Ended once: drops live timers, wake task, IME preedit, and
            // mouse-reporting state automatically while preserving the terminal buffer for copy.
            if let ViewLifecycle::Running(s) =
                std::mem::replace(&mut self.lifecycle, ViewLifecycle::Empty)
            {
                let end = s
                    .terminal
                    .shared
                    .end
                    .lock()
                    .ok()
                    .and_then(|e| e.clone())
                    .unwrap_or(SessionEnd::ClosedByRemote);
                self.lifecycle = ViewLifecycle::Ended(Box::new(EndedSession {
                    terminal: s.terminal,
                    end: end.clone(),
                    shell_shown: s.shell_shown,
                    scroll_acc: 0.0,
                    selecting: SelectGesture::default(),
                }));
                cx.emit(ViewEvent::Ended(end));
            }
        }
        let decision = wake_notify(self.visible, stream_dirty);
        if decision.defer_hidden
            && !exited
            && let Some(s) = self.lifecycle.running_mut()
        {
            s.hidden_dirty = true;
        }
        if decision.follow_find {
            self.find_follow_output(cx);
        }
        if decision.notify || exited {
            cx.notify();
        }
    }

    /// Start the shell again in this tab (local tabs whose shell ended).
    fn restart(&mut self, cx: &mut Context<Self>) {
        if !self.restartable {
            return;
        }
        let (cols, rows) = self.lifecycle.terminal().map_or((80, 24), Terminal::size);
        // Dropping the old lifecycle clears every per-session field (wake/blink/shell-flush
        // tasks, selection/mouse/scroll/IME state) by construction.
        self.lifecycle = ViewLifecycle::Empty;
        self.reset_frame(None);
        self.sticky_cache = None;
        self.title = self.default_title.clone();
        let theme = self.theme.clone();
        let started = match self.spawn_local(cols, rows) {
            Ok(c) => self.start_term(c, cols, rows, theme, None),
            Err(e) => Err(e),
        };
        self.install(started, cx);
        // A new shell: what the bar found belongs to the old one.
        self.find_mark_stale();
        cx.emit(ViewEvent::TitleChanged);
        cx.notify();
    }

    fn mods(ks: &gpui::Keystroke) -> Mods {
        Mods {
            ctrl: ks.modifiers.control,
            alt: ks.modifiers.alt,
            shift: ks.modifiers.shift,
            super_key: false,
        }
    }

    fn mode(&self) -> TermMode {
        self.lifecycle
            .terminal()
            .map_or(TermMode::NONE, Terminal::mode)
    }

    fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let mut term = t.term.lock();
        if term.grid().display_offset() != 0 {
            term.scroll_display(Scroll::Bottom);
            t.shared.bump_scroll(&term);
            cx.notify();
        }
    }

    /// Text the user committed (IME, dead keys): to the shell, like typing it.
    fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() || !self.session_live() || !crate::ui::focus::terminal_accepts_input(cx)
        {
            return;
        }
        if self.broadcast_active {
            let hidden = self.input_echo_off();
            self.send_text(text, cx);
            cx.emit(ViewEvent::Typed(Typed::Text {
                text: text.to_string(),
                hidden,
            }));
        } else {
            self.send_text(text, cx);
        }
    }

    /// Is what is typed here right now hidden (a no-echo password, a password prompt)?
    pub fn input_hidden(&self) -> bool {
        self.lifecycle
            .terminal()
            .is_some_and(|t| t.input_hidden_now())
    }

    /// Does the terminal hide what is typed (echo off)? What broadcast typing goes by: the prompt
    /// text of [`Self::input_hidden`] is only a hint, for the paste question.
    pub fn input_echo_off(&self) -> bool {
        self.lifecycle
            .terminal()
            .is_some_and(|t| t.input_echo_off_now())
    }

    /// Clear scrollback offset and selection under a single lock, if either is active.
    fn clear_scroll_and_selection(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        if self.frame.snap.display_offset == 0
            && self.frame.snap.selection.is_none()
            && !t
                .shared
                .scrolled_back
                .load(std::sync::atomic::Ordering::Relaxed)
            && !t
                .shared
                .has_selection
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let mut term = t.term.lock();
        let mut changed = false;
        if term.grid().display_offset() != 0 {
            term.scroll_display(Scroll::Bottom);
            t.shared.bump_scroll(&term);
            changed = true;
        }
        if term.selection.take().is_some() {
            t.shared.bump_selection(&term);
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Write typed text to the session (no keyboard-owner check: the caller decided).
    fn send_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(s) = self.lifecycle.running() {
            s.terminal.type_input(text.as_bytes());
        }
        self.clear_scroll_and_selection(cx);
    }

    /// Encode a key with THIS terminal's modes and send it. False when the key sends nothing.
    fn send_key(
        &mut self,
        key: &str,
        key_char: Option<&str>,
        m: Mods,
        cx: &mut Context<Self>,
    ) -> bool {
        let mode = self.mode();
        let Some(s) = self.lifecycle.running() else {
            return false;
        };
        let t = &s.terminal;
        let Some(bytes) = key_to_bytes_with_mode(key, key_char, m, mode) else {
            return false;
        };
        t.type_input(&bytes);
        self.clear_scroll_and_selection(cx);
        true
    }

    /// Typing another pane received under broadcast. Encoded with this terminal's own modes; a
    /// pane that ended or has no session ignores it. Never re-emitted (no echo between panes).
    pub fn receive_typed(&mut self, typed: &Typed, cx: &mut Context<Self>) {
        if !self.session_live() {
            return;
        }
        match typed {
            Typed::Key {
                key,
                key_char,
                mods,
                ..
            } => {
                self.send_key(key, key_char.as_deref(), *mods, cx);
            }
            Typed::Text { text, .. } if !text.is_empty() => self.send_text(text, cx),
            Typed::Text { .. } => {}
        }
    }

    /// Paste `text` into this session with this terminal's bracketed-paste mode.
    pub fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        if !self.session_live() {
            return false;
        }
        let Some(s) = self.lifecycle.running() else {
            return false;
        };
        s.terminal.paste(text);
        self.scroll_to_bottom(cx);
        true
    }

    /// Send a quick command: the text as a paste (this terminal's bracketed-paste mode), then
    /// Enter when asked. An ended pane ignores it; the host checked the pane was ready.
    pub fn run_text(&mut self, text: &str, enter: bool, cx: &mut Context<Self>) {
        if !self.session_live() {
            return;
        }
        self.paste_text(&quick_text_bytes(text), cx);
        if enter {
            self.send_key("enter", None, Mods::default(), cx);
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        // Focus invariant (ui/focus.rs rule 3): a terminal never handles a key while a dialog,
        // menu, palette or prompt owns the keyboard, whatever gpui focus says at this instant.
        if !crate::ui::focus::terminal_accepts_input(cx) {
            return;
        }
        // A key that bubbles up from the find field is the field's (or the bar's), never the shell's.
        if self.find_has_focus(w, cx) {
            return;
        }
        if let Some(s) = self.lifecycle.running_mut() {
            if s.blink_task.is_some() || s.blink_expired {
                // Solid cursor right after a key press; the next paint restarts the period.
                s.blink.reset();
                s.blink_restart = true;
            }
            s.pacer.borrow_mut().on_input();
        }
        let ks = &ev.keystroke;
        let m = Self::mods(ks);
        if ks.modifiers.platform {
            return;
        }
        if self.lifecycle.is_ended() {
            if self.restartable && ks.key == "enter" && !m.ctrl && !m.alt && !m.shift {
                self.restart(cx);
                cx.stop_propagation();
            }
            return;
        }
        if m.ctrl && m.shift && !m.alt {
            match ks.key.as_str() {
                "c" => return self.copy(cx),
                "v" => return self.paste(cx),
                _ => {}
            }
        }
        if m.shift && !m.ctrl && !m.alt {
            let page = match ks.key.as_str() {
                "pageup" => Some(Scroll::PageUp),
                "pagedown" => Some(Scroll::PageDown),
                "insert" => return self.paste(cx),
                _ => None,
            };
            if let (Some(s), Some(t)) = (page, self.lifecycle.terminal()) {
                let mut term = t.term.lock();
                term.scroll_display(s);
                t.shared.bump_scroll(&term);
                cx.notify();
                return;
            }
        }
        if self.broadcast_active {
            // Asked before the key is sent: the key itself can change the answer (Enter ends a prompt).
            let hidden = self.input_echo_off();
            if self.send_key(&ks.key, ks.key_char.as_deref(), m, cx) {
                cx.emit(ViewEvent::Typed(Typed::Key {
                    key: ks.key.clone(),
                    key_char: ks.key_char.clone(),
                    mods: m,
                    hidden,
                }));
                cx.stop_propagation();
            }
        } else if self.send_key(&ks.key, ks.key_char.as_deref(), m, cx) {
            cx.stop_propagation();
        }
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let text = t.term.lock().selection_to_string();
        if let Some(text) = text.filter(|s| !s.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// The selected text (never empty), if there is a selection.
    pub fn selection_text(&self) -> Option<String> {
        let t = self.lifecycle.terminal()?;
        t.term
            .lock()
            .selection_to_string()
            .filter(|s| !s.is_empty())
    }

    /// Select the whole grid, scrollback included.
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let mut term = t.term.lock();
        let (top, bottom, last) = {
            let g = term.grid();
            (g.topmost_line(), g.bottommost_line(), g.last_column())
        };
        let mut sel = Selection::new(
            SelectionType::Simple,
            GridPoint::new(top, alacritty_terminal::index::Column(0)),
            Side::Left,
        );
        sel.update(GridPoint::new(bottom, last), Side::Right);
        term.selection = Some(sel);
        t.shared.bump_selection(&term);
        cx.notify();
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let mut term = t.term.lock();
        term.selection = None;
        t.shared.bump_selection(&term);
        cx.notify();
    }

    /// Paste the clipboard, the way Ctrl+Shift+V does (bracketed paste, the host's questions).
    pub fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        self.paste(cx);
    }

    /// The web link in the cell at `pos` (the word there, on that row), if it is one.
    fn url_at(&self, pos: Point<Pixels>) -> Option<String> {
        let (l, t) = (self.layout()?, self.lifecycle.terminal()?);
        let (col, row, _) = l.cell_at(pos);
        let term = t.term.lock();
        let grid = term.grid();
        let p = grid_point(0, row, grid.display_offset());
        if p.line < grid.topmost_line() || p.line > grid.bottommost_line() {
            return None;
        }
        let cells: Vec<char> = (0..grid.columns())
            .map(|c| {
                let cell = &grid[p.line][alacritty_terminal::index::Column(c)];
                if cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
                {
                    '\0'
                } else {
                    cell.c
                }
            })
            .collect();
        crate::term_menu::url_in_row(&cells, col)
    }

    /// A right click that the program does not get: the menu, a copy or a paste (the setting).
    fn right_click(&mut self, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        use crate::term_menu::{Decision, MenuRequest, as_http_url, decide};
        let selection = self.selection_text();
        match decide(self.settings.right_click, selection.is_some(), false) {
            Decision::Report => {}
            Decision::OpenMenu => {
                let url = selection
                    .as_deref()
                    .and_then(as_http_url)
                    .or_else(|| self.url_at(ev.position).filter(|_| selection.is_none()));
                let block_prompt_line = if selection.is_none() {
                    self.block_at_pos(ev.position)
                } else {
                    None
                };
                cx.emit(ViewEvent::ContextMenu(MenuRequest {
                    at: ev.position,
                    selection,
                    url,
                    block_prompt_line,
                }));
            }
            Decision::CopyAndClear => {
                self.copy(cx);
                self.clear_selection(cx);
            }
            Decision::Paste => self.paste(cx),
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if !self.session_live() {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else {
            return;
        };
        // The host decides who receives it (this pane, or all panes of a broadcast).
        let hidden = self.input_hidden();
        cx.emit(ViewEvent::PasteRequested { text, hidden });
    }

    /// Send one mouse report to the application. Returns whether anything was sent.
    fn send_report(&mut self, kind: Kind, pos: Point<Pixels>, m: &gpui::Modifiers) -> bool {
        let Some(l) = self.layout() else {
            return false;
        };
        let Some(s) = self.lifecycle.running_mut() else {
            return false;
        };
        let (col, row, _) = l.cell_at(pos);
        let mode = s.terminal.mode();
        let r = Report {
            kind,
            col,
            row,
            ctrl: m.control,
            alt: m.alt,
            shift: m.shift,
        };
        match mouse::encode(mode, r) {
            Some(bytes) => {
                s.terminal.session.write(&bytes);
                s.last_cell = Some((col, row));
                true
            }
            None => false,
        }
    }

    fn on_scroll(&mut self, ev: &ScrollWheelEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let Some(layout) = self.layout() else { return };
        let lines = match ev.delta {
            ScrollDelta::Lines(p) => p.y * 3.0,
            ScrollDelta::Pixels(p) => f32::from(p.y) / f32::from(layout.lh),
        };
        let Some(acc) = self.lifecycle.scroll_acc_mut() else {
            return;
        };
        *acc += lines;
        let n = acc.trunc();
        *acc -= n;
        if n == 0.0 {
            return;
        }
        let count = n.abs() as usize;
        let up = n > 0.0;
        let mode = self.mode();
        match mouse::wheel_action(mode, ev.modifiers.shift) {
            Wheel::Report => {
                let kind = if up { Kind::WheelUp } else { Kind::WheelDown };
                for _ in 0..count {
                    self.send_report(kind, ev.position, &ev.modifiers);
                }
            }
            Wheel::Arrows { app_cursor } => {
                if let Some(s) = self.lifecycle.running() {
                    let seq = mouse::wheel_arrow(up, app_cursor);
                    for _ in 0..count {
                        s.terminal.session.write(seq);
                    }
                }
            }
            Wheel::Scrollback => {
                if let Some(t) = self.lifecycle.terminal() {
                    let mut term = t.term.lock();
                    term.scroll_display(Scroll::Delta(n as i32));
                    t.shared.bump_scroll(&term);
                    cx.notify();
                }
            }
        }
    }

    fn report_button(b: MouseButton) -> Option<Button> {
        match b {
            MouseButton::Left => Some(Button::Left),
            MouseButton::Middle => Some(Button::Middle),
            MouseButton::Right => Some(Button::Right),
            _ => None,
        }
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !crate::ui::focus::terminal_accepts_click(cx) {
            return;
        }
        // A click on the terminal: the user's own, within-layer focus move (ui/focus.rs rule 2).
        window.focus(&self.focus);
        let mode = self.mode();
        if self.lifecycle.running().is_some() && mouse::reporting(mode, ev.modifiers.shift) {
            if let Some(b) = Self::report_button(ev.button)
                && self.send_report(Kind::Press(b), ev.position, &ev.modifiers)
                && let Some(s) = self.lifecycle.running_mut()
            {
                s.reported = Some(b);
            }
            return;
        }
        if ev.button == MouseButton::Right {
            // With a mouse mode on, the press went to the program above; Shift brings it here.
            self.right_click(ev, cx);
            return;
        }
        if ev.button != MouseButton::Left {
            return;
        }
        let Some(l) = self.layout() else {
            return;
        };
        if let Some(b) = self.bounds
            && ev.position.x <= b.origin.x + px(PADDING + 1.0)
        {
            let (_, row, _) = l.cell_at(ev.position);
            if let Some(prompt_line) = self
                .frame
                .gutter
                .iter()
                .find(|g| g.row == row && g.finished)
                .map(|g| g.prompt_line)
                && self.select_block_output(prompt_line, cx)
            {
                if ev.click_count >= 2 || self.settings.copy_on_select {
                    let _ = self.copy_block_output(prompt_line, cx);
                }
                cx.stop_propagation();
                return;
            }
        }
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let ty = match ev.click_count {
            1 => SelectionType::Simple,
            2 => SelectionType::Semantic,
            _ => SelectionType::Lines,
        };
        let mut term = t.term.lock();
        let (p, side) = l.selection_point(ev.position, term.grid().display_offset());
        term.selection = Some(Selection::new(ty, p, side));
        t.shared.bump_selection(&term);
        drop(term);
        if let Some(sel) = self.lifecycle.selecting_mut() {
            sel.press();
        }
        cx.notify();
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let mode = self.mode();
        if let Some(s) = self.lifecycle.running()
            && mouse::reporting(mode, ev.modifiers.shift)
        {
            let Some(l) = self.layout() else { return };
            let (col, row, _) = l.cell_at(ev.position);
            if s.last_cell == Some((col, row)) {
                return;
            }
            let kind = match ev.pressed_button.and_then(Self::report_button) {
                // A drag is only reported for a button whose press the application saw.
                Some(b) if s.reported == Some(b) => Kind::Drag(b),
                Some(_) => return,
                None => Kind::Move,
            };
            self.send_report(kind, ev.position, &ev.modifiers);
            return;
        }
        if !self
            .lifecycle
            .selecting_mut()
            .is_some_and(|sel| sel.moved(ev.pressed_button == Some(MouseButton::Left)))
        {
            return;
        }
        let (Some(l), Some(t)) = (self.layout(), self.lifecycle.terminal()) else {
            return;
        };
        let mut term = t.term.lock();
        let (p, side) = l.selection_point(ev.position, term.grid().display_offset());
        if let Some(sel) = term.selection.as_mut() {
            sel.update(p, side);
            t.shared.bump_selection(&term);
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, _w: &mut Window, cx: &mut Context<Self>) {
        // Release goes to the application whenever it saw the press, even if Shift changed since.
        if let Some(b) = Self::report_button(ev.button)
            && self
                .lifecycle
                .running_mut()
                .is_some_and(|s| s.reported == Some(b))
        {
            if let Some(s) = self.lifecycle.running_mut() {
                s.reported = None;
            }
            self.send_report(Kind::Release(b), ev.position, &ev.modifiers);
            return;
        }
        if ev.button != MouseButton::Left {
            return;
        }
        // Only the release of a press that started a selection here ends a selection gesture.
        let started_here = self
            .lifecycle
            .selecting_mut()
            .is_some_and(SelectGesture::release);
        if !started_here {
            return;
        }
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let mut term = t.term.lock();
        if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
            term.selection = None;
            t.shared.bump_selection(&term);
            cx.notify();
            return;
        }
        let copy = release_copies(
            started_here,
            self.settings.copy_on_select,
            term.selection.is_some(),
        );
        drop(term);
        if copy {
            self.copy(cx);
        }
    }
}

/// A selection drag of the left button on this terminal, from press to release. Only the release
/// of an open gesture copies (copy on select). It ends when the button turns out not to be held
/// (the release went elsewhere: Ctrl+Tab or a dialog mid-drag) and when the view loses focus.
#[derive(Debug, Default)]
struct SelectGesture {
    open: bool,
}

impl SelectGesture {
    fn press(&mut self) {
        self.open = true;
    }

    /// The pointer moved; `left_held` is whether the left button is down. Does the move extend
    /// the selection?
    fn moved(&mut self, left_held: bool) -> bool {
        if !left_held {
            self.open = false;
        }
        self.open
    }

    fn focus_lost(&mut self) {
        self.open = false;
    }

    /// The left button was released: was it the end of an open gesture?
    fn release(&mut self) -> bool {
        std::mem::take(&mut self.open)
    }
}

/// Does a left-button release copy the selection (copy on select)? Only when the press that
/// started this gesture was a selection press on this terminal (`started_here`): a release after a
/// click on a tab, the sidebar or another pane must never copy a selection that was already there.
fn release_copies(started_here: bool, copy_on_select: bool, has_selection: bool) -> bool {
    started_here && copy_on_select && has_selection
}

/// Bytes to send for pasted text. Bracketed paste strips ESC so the pasted
/// text cannot terminate the bracket early; plain paste converts newlines to CR.
/// The text of a quick command as it is sent: line breaks and tabs stay, every other control
/// character is dropped. The store refuses such text, and the run checks again; this is the last
/// guard, so that a plain (non-bracketed) paste can never carry an interrupt or an escape.
pub fn quick_text_bytes(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// A session token no earlier one had (see [`TerminalView::session_token`]).
fn next_session_token() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Every line ending in pasted text (CR LF from Windows, LF, a lone CR) becomes one CR, the key a
/// terminal's Enter sends, in both modes: inside a bracketed paste a CR LF pair would otherwise
/// reach the program as two line breaks plus a stray CR (bash runs an empty line and sees `^M`).
fn normalize_paste_newlines(text: &str) -> String {
    text.replace("\r\n", "\r").replace('\n', "\r")
}

pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let text = normalize_paste_newlines(text);
    if bracketed {
        let mut v = b"\x1b[200~".to_vec();
        v.extend(text.replace('\x1b', "").as_bytes());
        v.extend(b"\x1b[201~");
        v
    } else {
        text.into_bytes()
    }
}

/// Length of a UTF-16 string in code units, for the IME ranges the platform speaks in.
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Terminal columns a piece of text covers.
pub fn display_cols(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// IME support. The terminal has no editable document: the only text it knows
/// is the composition (preedit) the input method is building, which is drawn
/// at the cursor and sent to the shell once committed.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let marked = self
            .lifecycle
            .running()
            .and_then(|s| s.marked.as_deref())
            .unwrap_or("");
        let units: Vec<u16> = marked.encode_utf16().collect();
        let end = range.end.min(units.len());
        let start = range.start.min(end);
        *adjusted_range = Some(start..end);
        Some(String::from_utf16_lossy(&units[start..end]))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self
            .lifecycle
            .running()
            .and_then(|s| s.marked.as_deref())
            .map_or(0, utf16_len);
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.lifecycle
            .running()
            .and_then(|s| s.marked.as_deref())
            .map(|m| 0..utf16_len(m))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // The platform accepts the composition as typed.
        if let Some(m) = self.lifecycle.running_mut().and_then(|s| s.marked.take()) {
            self.commit_text(&m, cx);
        }
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(s) = self.lifecycle.running_mut() {
            s.marked = None;
        }
        self.commit_text(text, cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let marked = (!new_text.is_empty() && crate::ui::focus::terminal_accepts_input(cx))
            .then(|| new_text.to_string());
        if let Some(s) = self.lifecycle.running_mut() {
            s.marked = marked;
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // The candidate window goes under the cursor cell.
        let l = self.layout()?;
        let c = self.frame.snap.cursor?;
        Some(Bounds::new(
            point(
                l.origin.x + l.cw * c.col as f32,
                l.origin.y + l.lh * c.row as f32,
            ),
            size(l.cw * c.cols as f32, l.lh),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self._subs.is_empty() {
            let focus = self.focus.clone();
            self._subs
                .push(cx.on_focus_in(&focus, window, |v, window, cx| v.sync_blink(window, cx)));
            self._subs
                .push(cx.on_focus_out(&focus, window, |v, _e, window, cx| {
                    // A release that never reaches this view (Ctrl+Tab or a dialog mid-drag) must not
                    // leave the gesture open for a later release to copy.
                    if let Some(sel) = v.lifecycle.selecting_mut() {
                        sel.focus_lost();
                    }
                    v.sync_blink(window, cx)
                }));
            self._subs.push(
                cx.observe_window_activation(window, |v, window, cx| v.sync_blink(window, cx)),
            );
        }
        let bg = with_alpha(hsla(self.theme.background), self.settings.bg_alpha);
        if let Some(err) = self.lifecycle.error() {
            return div()
                .id("terminal-error")
                .size_full()
                .bg(bg)
                .p_4()
                .text_color(hsla(self.theme.ansi[9]))
                .track_focus(&self.focus)
                .child(format!("Failed to start terminal session: {err}"))
                .into_any_element();
        }
        let entity = cx.entity();
        let prepaint_entity = entity.clone();
        let banner = self
            .lifecycle
            .ended()
            .filter(|_| self.restartable)
            .map(|end| {
                let color = if end.is_clean() {
                    self.theme.tab_text_dim
                } else {
                    self.theme.ansi[11]
                };
                let msg = format!(
                    "{}  Press Enter to restart, Ctrl+Shift+X to close this pane.",
                    status_line(end)
                );
                crate::banner::end_banner_sized(
                    &self.theme,
                    self.font.family.clone(),
                    self.font_size,
                    msg,
                    color,
                )
            });
        let sticky = self.render_sticky_prompt(cx);
        let mut root = div()
            .id("terminal")
            .overflow_hidden()
            .relative()
            .size_full()
            .track_focus(&self.focus)
            .key_context("Terminal")
            .on_key_down(cx.listener(Self::on_key_down))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        // The layout follows the real size of the element before anything is drawn.
                        prepaint_entity.update(cx, |v, _| v.set_bounds(bounds, window));
                    },
                    move |bounds, _, window, cx| paint_grid(&entity, bounds, window, cx),
                )
                .size_full(),
            );
        if let Some(sp) = sticky {
            root = root.child(sp);
        }
        if let Some(b) = banner {
            root = root.child(b);
        }
        if let Some(bar) = self.render_find_bar(window, cx) {
            root = root.child(bar);
        }
        root.into_any_element()
    }
}

fn sticky_prompt_allowed(find_open: bool, mode: TermMode) -> bool {
    !find_open && !mouse::reporting(mode, false)
}

impl TerminalView {
    fn render_sticky_prompt(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !sticky_prompt_allowed(self.find.is_some(), self.mode()) {
            return None;
        }
        let sp = self.current_sticky_prompt()?;
        let prompt_line = sp.prompt_line;
        let bg = with_alpha(hsla(self.theme.tab_bar_bg), 0.92);
        let border = with_alpha(hsla(self.theme.foreground), 0.14);
        let fg = hsla(self.theme.foreground);
        let dim = with_alpha(fg, 0.65);
        let status_color = if sp.failed {
            hsla(self.theme.indexed(9))
        } else if sp.finished {
            hsla(self.theme.indexed(10))
        } else {
            hsla(self.theme.indexed(11))
        };
        let status_text = if sp.failed {
            format!("\u{2717} {}", sp.exit.unwrap_or(1))
        } else if sp.finished {
            "\u{2713}".to_string()
        } else {
            "\u{25cf}".to_string()
        };
        let cmd = crate::ui::display::display_text(&sp.command, 160);
        let mut row = div()
            .id("sticky-prompt-header")
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .py(px(3.0))
            .bg(bg)
            .border_b_1()
            .border_color(border)
            .font(self.font.clone())
            .text_size(px((self.font_size - 1.5).max(10.0)))
            .text_color(fg)
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |v, _ev, _w, cx| {
                    v.jump_to_line(prompt_line, cx);
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(status_color)
                    .child(status_text),
            )
            .child(div().flex_1().min_w_0().truncate().child(cmd));
        if let Some(dur) = sp.duration {
            row = row.child(
                div()
                    .flex_none()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(3.0))
                    .bg(with_alpha(fg, 0.08))
                    .text_color(dim)
                    .child(dur),
            );
        }
        Some(
            row.child(div().flex_none().text_color(dim).child("\u{2191}"))
                .into_any_element(),
        )
    }
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

/// What `TerminalView::on_wake` should do for the current visibility and stream state.
/// When hidden, grid repaints and find rescans are deferred until visible again, except when
/// `stream_dirty` is set so `StreamView`'s `cx.observe` still processes login/session state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WakeNotify {
    notify: bool,
    follow_find: bool,
    defer_hidden: bool,
}

fn wake_notify(visible: bool, stream_dirty: bool) -> WakeNotify {
    if visible {
        WakeNotify {
            notify: true,
            follow_find: true,
            defer_hidden: false,
        }
    } else {
        WakeNotify {
            notify: stream_dirty,
            follow_find: false,
            defer_hidden: true,
        }
    }
}

fn can_coalesce_narrow(seg: &crate::runs::Segment) -> bool {
    seg.glyph_cols == 1 && !seg.natural && seg.text.is_ascii()
}

/// Apply trigger highlight spans to a snapshot row. Returns `None` when disabled or when no
/// trigger matched (keeping the zero-copy fast path for shaping).
fn apply_row_highlights(
    row: &crate::snapshot::RowView,
    triggers: &nekoterm_store::triggers::TriggerMatcher,
) -> Option<Vec<CellView>> {
    if !triggers.has_highlights() {
        return None;
    }
    let mut line = String::with_capacity(row.cells.len());
    let mut ranges: Vec<(usize, Range<usize>)> = Vec::with_capacity(row.cells.len());
    for (col, cell) in row.cells.iter().enumerate() {
        if cell.width == 0 {
            continue;
        }
        let start = line.len();
        line.push(cell.ch);
        line.extend(cell.zerowidth(&row.zw));
        let end = line.len();
        ranges.push((col, start..end));
    }
    let spans = triggers.highlight_spans(&line);
    if spans.is_empty() {
        return None;
    }
    let to_rgb = |c: nekoterm_store::Color| alacritty_terminal::vte::ansi::Rgb {
        r: c.r,
        g: c.g,
        b: c.b,
    };
    let mut cells = row.cells.clone();
    for span in spans {
        let fg = span.fg.map(to_rgb);
        let bg = span.bg.map(to_rgb);
        if fg.is_none() && bg.is_none() {
            continue;
        }
        for (col, range) in &ranges {
            if range.end > span.byte_start
                && range.start < span.byte_end
                && let Some(cell) = cells.get_mut(*col)
            {
                if let Some(fg) = fg {
                    cell.style.fg = fg;
                }
                if let Some(bg) = bg {
                    cell.bg = bg;
                    if cell.width == 2
                        && let Some(spacer) = cells.get_mut(*col + 1)
                        && spacer.width == 0
                    {
                        spacer.bg = bg;
                    }
                }
            }
        }
    }
    Some(cells)
}

/// Whether `text` contains at least one run of 2+ consecutive ASCII punctuation/symbol bytes
/// that programming font ligatures (`!=`, `->`, `=>`, `::`, `//`, `/*`, ...) can combine.
fn has_ascii_ligature_candidate(text: &str) -> bool {
    let mut run = 0usize;
    for b in text.bytes() {
        if b.is_ascii_punctuation() {
            run += 1;
            if run >= 2 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// Whether `force_width` should lock every glyph position in `seg` to `cw * glyph_cols`.
/// When programming ligatures are enabled on a single-column pure-ASCII segment containing at
/// least one 2+ char punctuation/symbol run, letting the shaper place glyphs naturally preserves
/// multi-cell ligature advances while keeping plain prose and identifiers strictly grid-locked.
pub(crate) fn segment_force_width(
    natural: bool,
    glyph_cols: u8,
    text: &str,
    cw: Pixels,
    ligatures: bool,
) -> Option<Pixels> {
    if natural
        || (ligatures && glyph_cols == 1 && text.is_ascii() && has_ascii_ligature_candidate(text))
    {
        None
    } else {
        Some(cw * f32::from(glyph_cols))
    }
}

/// Resolve per-segment `force_width` and OpenType font features so any segment with
/// `force_width.is_some()` never shapes with ligatures enabled.
pub(crate) fn segment_shaping(
    seg: &crate::runs::Segment,
    cw: Pixels,
    ligatures: bool,
    base_features: &gpui::FontFeatures,
) -> (Option<Pixels>, gpui::FontFeatures) {
    let force = segment_force_width(seg.natural, seg.glyph_cols, &seg.text, cw, ligatures);
    let features = if force.is_some() && ligatures {
        crate::ligatures::font_features(false)
    } else {
        base_features.clone()
    };
    (force, features)
}

/// Shape the text of one row (and its background spans) for painting.
#[allow(clippy::too_many_arguments)]
fn shape_row(
    ts: &gpui::WindowTextSystem,
    font: &Font,
    font_size: f32,
    theme: &Theme,
    cw: Pixels,
    ligatures: bool,
    row: &crate::snapshot::RowView,
    triggers: &nekoterm_store::triggers::TriggerMatcher,
    triggers_gen: u64,
) -> RowShape {
    let highlighted = apply_row_highlights(row, triggers);
    let cells = highlighted.as_deref().unwrap_or(&row.cells);
    let font_size = px(font_size);
    let mut segs: Vec<(usize, ShapedLine)> = Vec::new();
    let mut pending_col = 0usize;
    let mut pending_next_col = 0usize;
    let mut pending_text = String::new();
    let mut pending_runs: Vec<TextRun> = Vec::new();

    let flush_pending = |segs: &mut Vec<(usize, ShapedLine)>,
                         col: usize,
                         text: &mut String,
                         runs: &mut Vec<TextRun>| {
        if !text.is_empty() {
            let t = std::mem::take(text);
            let r = std::mem::take(runs);
            segs.push((col, ts.shape_line(t.into(), font_size, &r, Some(cw))));
        }
    };

    for seg in text_segments(cells, &row.zw) {
        let mut f = font.clone();
        if seg.style.bold {
            f.weight = FontWeight::BOLD;
        }
        if seg.style.italic {
            f.style = FontStyle::Italic;
        }
        let color = hsla(seg.style.fg);
        let underline = (seg.style.underline != Underline::None).then(|| UnderlineStyle {
            thickness: px(1.0),
            color: Some(seg.style.underline_color.map_or(color, hsla)),
            wavy: seg.style.underline == Underline::Curly,
        });
        let strikethrough = seg.style.strike.then(|| StrikethroughStyle {
            thickness: px(1.0),
            color: Some(color),
        });
        let (force, features) = segment_shaping(&seg, cw, ligatures, &font.features);
        f.features = features;
        let run = TextRun {
            len: seg.text.len(),
            font: f,
            color,
            background_color: None,
            underline,
            strikethrough,
        };
        if force == Some(cw) && can_coalesce_narrow(&seg) {
            let cols = seg.text.len();
            if !pending_text.is_empty() && seg.col == pending_next_col {
                pending_text.push_str(&seg.text);
                pending_runs.push(run);
                pending_next_col += cols;
            } else {
                flush_pending(&mut segs, pending_col, &mut pending_text, &mut pending_runs);
                pending_col = seg.col;
                pending_next_col = seg.col + cols;
                pending_text = seg.text;
                pending_runs.push(run);
            }
        } else {
            flush_pending(&mut segs, pending_col, &mut pending_text, &mut pending_runs);
            segs.push((
                seg.col,
                ts.shape_line(seg.text.into(), font_size, &[run], force),
            ));
        }
    }
    flush_pending(&mut segs, pending_col, &mut pending_text, &mut pending_runs);

    let bg = bg_spans(cells, theme.background)
        .into_iter()
        .map(|s| BgQuad {
            col: s.col,
            cols: s.cols,
            color: hsla(s.color),
        })
        .collect();
    RowShape {
        generation: row.generation,
        triggers_gen,
        bg,
        segs,
    }
}

fn cell_text(c: &CellView, pool: &[char]) -> String {
    let mut s = String::new();
    s.push(c.ch);
    s.extend(c.zerowidth(pool));
    s
}

fn paint_grid(
    view: &Entity<TerminalView>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    use std::sync::atomic::Ordering;
    stats::note_paint();
    let (bg_alpha, bg_image, terminal_graphics, triggers, triggers_gen, font_ligatures) = {
        let v = view.read(cx);
        (
            v.settings.bg_alpha,
            v.settings.bg_image.clone(),
            v.settings.terminal_graphics,
            v.settings.triggers.clone(),
            v.triggers_gen,
            v.settings.font_ligatures,
        )
    };
    let (
        font,
        font_size,
        theme,
        focus,
        term,
        shared,
        layout,
        marked,
        mut frame,
        blinking,
        blink_on,
    ) = view.update(cx, |v, _| {
        let (marked, blinking, blink_on) = match v.lifecycle.running() {
            Some(s) => (
                s.marked.clone(),
                s.blink_task.is_some(),
                s.blink.visible(true),
            ),
            None => (None, false, true),
        };
        (
            v.font.clone(),
            v.font_size,
            v.theme.clone(),
            v.focus.clone(),
            v.lifecycle.terminal().map(|t| t.term.clone()),
            v.lifecycle.terminal().map(|t| t.shared.clone()),
            v.layout(),
            marked,
            std::mem::take(&mut v.frame),
            blinking,
            blink_on,
        )
    });
    let theme_bg = hsla(theme.background);
    window.paint_quad(fill(bounds, with_alpha(theme_bg, bg_alpha)));
    if let Some(img) = &bg_image {
        crate::bg_image::paint(window, bounds, img, theme_bg);
    }
    for old in frame.stale_images.drain(..) {
        let _ = window.drop_image(old);
    }
    let (Some(term), Some(shared), Some(layout)) = (term, shared, layout) else {
        view.update(cx, |v, _| v.frame = frame);
        return;
    };
    let focused = focus.is_focused(window);
    if crate::ui::focus::terminal_accepts_input(cx) {
        window.handle_input(&focus, ElementInputHandler::new(bounds, view.clone()), cx);
    }

    // Copy what changed out of the emulator, then draw without the lock.
    let cur_content_gen = shared.content_gen.load(Ordering::Acquire);
    let cur_sel_gen = shared.selection_gen.load(Ordering::Acquire);
    let (expected_cols, expected_rows) = shared.size();
    if frame.snap_gen == cur_content_gen
        && frame.snap.cols == expected_cols
        && frame.snap.rows.len() == expected_rows
    {
        if frame.sel_gen != cur_sel_gen {
            let t = term.lock();
            frame.snap.sync_selection(&t);
            frame.sel_gen = shared.selection_gen.load(Ordering::Acquire);
        }
    } else {
        let (meta, rows, refreshed) = {
            let mut t = term.lock();
            let (cols, rows) = {
                use alacritty_terminal::grid::Dimensions;
                (t.columns(), t.screen_lines())
            };
            let locked_content_gen = shared.content_gen.load(Ordering::Acquire);
            let locked_grid_gen = shared.grid_gen.load(Ordering::Acquire);
            let locked_sel_gen = shared.selection_gen.load(Ordering::Acquire);
            let pure_scroll = frame.snap_gen != 0 && locked_grid_gen == frame.snap_grid_gen;
            let refreshed = frame
                .snap
                .update_incremental(&mut t, &theme, cols, rows, pure_scroll);
            frame.snap_gen = locked_content_gen;
            frame.snap_grid_gen = locked_grid_gen;
            frame.sel_gen = locked_sel_gen;
            (crate::shell_state::GridMeta::from_term(&t), rows, refreshed)
        };
        if refreshed.scroll_delta != 0 && frame.shapes.len() == rows {
            if refreshed.scroll_delta > 0 {
                frame.shapes.rotate_left(refreshed.scroll_delta as usize);
            } else {
                frame
                    .shapes
                    .rotate_right((-refreshed.scroll_delta) as usize);
            }
        }
        frame.gutter = shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .gutter_blocks_for(meta);
        let (gfx_gen, vis) = shared.graphics_visible(meta);
        if gfx_gen != frame.gfx_gen {
            frame.gfx_gen = gfx_gen;
            let dropped: Vec<Arc<RenderImage>> = {
                let g = shared
                    .graphics
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let gone: Vec<u64> = frame
                    .image_cache
                    .keys()
                    .copied()
                    .filter(|id| !g.contains_image(*id))
                    .collect();
                gone.into_iter()
                    .filter_map(|id| frame.image_cache.remove(&id))
                    .collect()
            };
            for old in dropped {
                let _ = window.drop_image(old);
            }
        }
        frame.gfx_placements = vis;
    }

    if terminal_graphics && !frame.gfx_placements.is_empty() {
        ensure_cached_render_images(&shared, &mut frame.image_cache, &frame.gfx_placements);
    }

    let marks = view.read(cx).find_marks(
        frame.snap.first_stable_row,
        frame.snap.rows.len(),
        frame.snap.cols,
    );
    let ts = window.text_system().clone();
    let (cw, lh, origin) = (layout.cw, layout.lh, layout.origin);
    if terminal_graphics && !frame.gfx_placements.is_empty() {
        paint_placements(
            window,
            bounds,
            &layout,
            frame.snap.first_stable_row,
            &frame.gfx_placements,
            &frame.image_cache,
            true,
        );
    }
    frame
        .shapes
        .resize_with(frame.snap.rows.len(), RowShape::default);
    for (row, shape) in frame.snap.rows.iter().zip(frame.shapes.iter_mut()) {
        if shape.generation != row.generation || shape.triggers_gen != triggers_gen {
            *shape = shape_row(
                &ts,
                &font,
                font_size,
                &theme,
                cw,
                font_ligatures,
                row,
                &triggers,
                triggers_gen,
            );
        }
    }

    let sel_color = hsla(theme.selection);
    let mark_cur_fill = with_alpha(hsla(theme.ansi[11]), 0.6);
    let mark_cur_outline = hsla(theme.foreground);
    let mark_fill = with_alpha(hsla(theme.ansi[3]), 0.35);
    let mut mark_idx = 0usize;

    for (r, (row, shape)) in frame.snap.rows.iter().zip(&frame.shapes).enumerate() {
        let y = origin.y + lh * r as f32;
        for span in &shape.bg {
            let b = Bounds::new(
                point(origin.x + cw * span.col as f32, y),
                size(cw * span.cols as f32, lh),
            );
            window.paint_quad(fill(b, span.color));
        }
        while mark_idx < marks.len() && marks[mark_idx].0 < r {
            mark_idx += 1;
        }
        while mark_idx < marks.len() && marks[mark_idx].0 == r {
            let (_, ref cols, current) = marks[mark_idx];
            let b = Bounds::new(
                point(origin.x + cw * *cols.start() as f32, y),
                size(cw * (cols.end() - cols.start() + 1) as f32, lh),
            );
            if current {
                window.paint_quad(fill(b, mark_cur_fill));
                window.paint_quad(outline(b, mark_cur_outline, gpui::BorderStyle::default()));
            } else {
                window.paint_quad(fill(b, mark_fill));
            }
            mark_idx += 1;
        }
        if let Some(sel) = &frame.snap.selection
            && let Some(cols) = selection_cols(sel, r, frame.snap.display_offset, &row.cells)
        {
            let b = Bounds::new(
                point(origin.x + cw * *cols.start() as f32, y),
                size(cw * (cols.end() - cols.start() + 1) as f32, lh),
            );
            window.paint_quad(fill(b, sel_color));
        }
        for (col, line) in &shape.segs {
            let _ = line.paint(point(origin.x + cw * *col as f32, y), lh, window, cx);
        }
    }

    if terminal_graphics && !frame.gfx_placements.is_empty() {
        paint_placements(
            window,
            bounds,
            &layout,
            frame.snap.first_stable_row,
            &frame.gfx_placements,
            &frame.image_cache,
            false,
        );
    }

    // A thin mark in the left margin at each prompt line (red when failed) plus optional
    // right-aligned duration + exit-status pill when >= 1.0s and non-obstructing.
    let gutter_failed_color = with_alpha(hsla(theme.indexed(9)), 0.95);
    let gutter_ok_color = with_alpha(hsla(theme.foreground), 0.4);
    let pill_font_size = px((font_size - 2.0).max(9.0));
    for gm in &frame.gutter {
        let row_y = origin.y + lh * gm.row as f32;
        let b = Bounds::new(
            point(bounds.origin.x, row_y + px(1.0)),
            size(px(2.0), (lh - px(2.0)).max(px(1.0))),
        );
        window.paint_quad(fill(
            b,
            if gm.failed {
                gutter_failed_color
            } else {
                gutter_ok_color
            },
        ));
        if let Some(dur) = &gm.duration_badge {
            let label = duration_pill_text(gm.failed, gm.exit, dur);
            let cols_needed = label.chars().count() + 1;
            if let Some(start_col) = can_place_duration_badge(
                frame.snap.rows.get(gm.row).map(|r| r.cells.as_slice()),
                frame.snap.cursor,
                gm.row,
                frame.snap.cols,
                cols_needed,
            ) {
                let pill_w = cw * (cols_needed as f32);
                let pill_x = origin.x + cw * (start_col as f32);
                let pill_bounds = Bounds::new(
                    point(pill_x, row_y + px(1.0)),
                    size(pill_w, (lh - px(2.0)).max(px(1.0))),
                );
                let pill_bg = if gm.failed {
                    with_alpha(hsla(theme.indexed(9)), 0.16)
                } else {
                    with_alpha(hsla(theme.foreground), 0.08)
                };
                let pill_fg = if gm.failed {
                    with_alpha(hsla(theme.indexed(9)), 0.92)
                } else {
                    with_alpha(hsla(theme.foreground), 0.6)
                };
                window.paint_quad(fill(pill_bounds, pill_bg));
                let run = TextRun {
                    len: label.len(),
                    font: font.clone(),
                    color: pill_fg,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = ts.shape_line(label.into(), pill_font_size, &[run], None);
                let text_x = pill_x + ((pill_w - shaped.width) * 0.5).max(px(2.0));
                let _ = shaped.paint(point(text_x, row_y + px(1.0)), lh, window, cx);
            }
        }
    }

    let cursor_shown = !blinking || blink_on;
    if let Some(c) = frame.snap.cursor.filter(|_| cursor_shown) {
        let x = origin.x + cw * c.col as f32;
        let y = origin.y + lh * c.row as f32;
        let full = Bounds::new(point(x, y), size(cw * c.cols as f32, lh));
        let color = hsla(theme.cursor);
        match (c.shape, focused) {
            (CursorShape::Block, true) => {
                // The whole cell, including the spacer of a wide character, then the glyph in the background colour.
                window.paint_quad(fill(full, color));
                if let Some(row) = frame.snap.rows.get(c.row)
                    && let Some(cell) = row.cells.get(c.col)
                    && !(cell.ch == ' ' && cell.zw_len == 0)
                {
                    let cursor_text_rgb = theme.cursor_text.unwrap_or(theme.background);
                    let font_size_bits = font_size.to_bits();
                    let hit = frame.cursor_glyph.as_ref().is_some_and(|cg| {
                        cg.row_gen == row.generation
                            && cg.col == c.col
                            && cg.font_size_bits == font_size_bits
                            && cg.color == cursor_text_rgb
                    });
                    if !hit {
                        let mut f = font.clone();
                        if cell.style.bold {
                            f.weight = FontWeight::BOLD;
                        }
                        if cell.style.italic {
                            f.style = FontStyle::Italic;
                        }
                        let text = cell_text(cell, &row.zw);
                        let run = TextRun {
                            len: text.len(),
                            font: f,
                            color: hsla(cursor_text_rgb),
                            background_color: None,
                            underline: None,
                            strikethrough: None,
                        };
                        let force = (cell.zw_len == 0).then(|| cw * f32::from(cell.width.max(1)));
                        let line = ts.shape_line(text.into(), px(font_size), &[run], force);
                        frame.cursor_glyph = Some(CursorGlyph {
                            row_gen: row.generation,
                            col: c.col,
                            font_size_bits,
                            color: cursor_text_rgb,
                            line,
                        });
                    }
                    if let Some(cg) = &frame.cursor_glyph {
                        let _ = cg.line.paint(point(x, y), lh, window, cx);
                    }
                }
            }
            (CursorShape::Block | CursorShape::HollowBlock, false)
            | (CursorShape::HollowBlock, true) => {
                window.paint_quad(outline(full, color, gpui::BorderStyle::default()));
            }
            (CursorShape::Underline, _) => {
                let b = Bounds::new(
                    point(x, y + lh - px(2.0)),
                    size(cw * c.cols as f32, px(2.0)),
                );
                window.paint_quad(fill(b, color));
            }
            (CursorShape::Beam, _) => {
                window.paint_quad(fill(Bounds::new(point(x, y), size(px(2.0), lh)), color));
            }
            _ => {}
        }

        // IME composition, drawn over the cursor cell onwards.
        if let Some(text) = marked.as_deref().filter(|m| !m.is_empty()) {
            let width = display_cols(text).max(1);
            let start = c.col.min(layout.cols.saturating_sub(width));
            let px_x = origin.x + cw * start as f32;
            let area = Bounds::new(point(px_x, y), size(cw * width as f32, lh));
            window.paint_quad(fill(area, hsla(theme.selection)));
            let fg = hsla(theme.foreground);
            let run = TextRun {
                len: text.len(),
                font: font.clone(),
                color: fg,
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.0),
                    color: Some(fg),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let force = (width == text.chars().count()).then_some(cw);
            let line = ts.shape_line(text.to_string().into(), px(font_size), &[run], force);
            let _ = line.paint(point(px_x, y), lh, window, cx);
        }
    }
    view.update(cx, |v, cx| {
        v.frame = frame;
        // The frame knows whether the cursor is visible now: start or stop the blink timer.
        v.sync_blink(window, cx);
    });
}

fn ensure_cached_render_images(
    shared: &crate::terminal::Shared,
    cache: &mut HashMap<u64, Arc<RenderImage>>,
    placements: &[(Placement, u32, u32)],
) {
    let missing: Vec<u64> = placements
        .iter()
        .map(|(p, _, _)| p.image_id)
        .filter(|id| !cache.contains_key(id))
        .collect();
    if missing.is_empty() {
        return;
    }
    let g = shared
        .graphics
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for id in missing {
        if cache.contains_key(&id) {
            continue;
        }
        if let Some(img) = g.image(id)
            && let Some(ri) = rgba_to_render_image(img.width, img.height, &img.rgba)
        {
            cache.insert(id, Arc::new(ri));
        }
    }
}

fn rgba_to_render_image(width: u32, height: u32, rgba: &[u8]) -> Option<RenderImage> {
    let mut bgra = rgba.to_vec();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let img = image::RgbaImage::from_raw(width, height, bgra)?;
    let frame = image::Frame::new(img);
    Some(RenderImage::new(vec![frame]))
}

fn paint_placements(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    layout: &GridLayout,
    first_stable_row: i64,
    placements: &[(Placement, u32, u32)],
    cache: &HashMap<u64, Arc<RenderImage>>,
    underlay: bool,
) {
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        for &(p, _, _) in placements {
            if (p.z_index < 0) != underlay {
                continue;
            }
            let Some(img) = cache.get(&p.image_id) else {
                continue;
            };
            let rel_row = p.anchor_line.saturating_sub(first_stable_row);
            let x = layout.origin.x + layout.cw * (p.anchor_col as f32) + px(f32::from(p.offset_x));
            let y = layout.origin.y + layout.lh * (rel_row as f32) + px(f32::from(p.offset_y));
            let w = layout.cw * f32::from(p.cols);
            let h = layout.lh * f32::from(p.rows);
            let b = Bounds::new(point(x, y), size(w, h));
            let _ = window.paint_image(b, Corners::default(), img.clone(), 0, false);
        }
    });
}

fn duration_pill_text(failed: bool, exit: Option<i32>, dur: &str) -> String {
    if failed {
        format!("\u{2717} {} \u{00b7} {dur}", exit.unwrap_or(1))
    } else {
        format!("\u{2713} {dur}")
    }
}

/// Returns the starting column for a right-aligned duration badge of `cols_needed` width on
/// `row` if it does not collide with non-blank terminal cells or the cursor.
fn can_place_duration_badge(
    cells: Option<&[CellView]>,
    cursor: Option<crate::snapshot::CursorView>,
    row: usize,
    total_cols: usize,
    cols_needed: usize,
) -> Option<usize> {
    let cells = cells?;
    if total_cols <= cols_needed + 2 {
        return None;
    }
    let start_col = total_cols - cols_needed;
    if let Some(c) = cursor
        && c.row == row
        && c.col + c.cols > start_col
    {
        return None;
    }
    let tail = cells.get(start_col..)?;
    if tail.iter().any(|c| c.ch != ' ' || c.zw_len != 0) {
        return None;
    }
    Some(start_col)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics() -> Metrics {
        Metrics {
            cw: px(8.0),
            lh: px(16.0),
        }
    }

    fn layout(w: f32, h: f32) -> GridLayout {
        GridLayout::compute(
            Bounds::new(point(px(10.0), px(30.0)), size(px(w), px(h))),
            metrics(),
        )
    }

    #[test]
    fn bracketed_paste_wraps_and_strips_escape() {
        assert_eq!(
            paste_bytes("a\x1b[201~b", true),
            b"\x1b[200~a[201~b\x1b[201~"
        );
    }

    #[test]
    fn windows_line_endings_are_one_enter_each_in_both_paste_modes() {
        // rc.1 testing: text copied on Windows (CR LF) and pasted into a Linux shell with
        // bracketed paste on arrived as CR LF, so every line ran an extra empty line and `^M`.
        let text = "ls -l\r\necho one\r\necho two\nlast\rend";
        assert_eq!(
            paste_bytes(text, false),
            b"ls -l\recho one\recho two\rlast\rend".to_vec()
        );
        assert_eq!(
            paste_bytes(text, true),
            b"\x1b[200~ls -l\recho one\recho two\rlast\rend\x1b[201~".to_vec()
        );
        for bracketed in [false, true] {
            let bytes = paste_bytes("a\r\n\r\nb\r\n", bracketed);
            assert!(!bytes.contains(&b'\n'), "{bytes:?}");
        }
    }

    #[test]
    fn a_quick_command_never_carries_control_characters_other_than_line_break_and_tab() {
        let hostile = "a\x03b\x1b[2Jc\x04d\x7fe\u{85}f\u{9b}g\rh\ti\nj";
        let clean = quick_text_bytes(hostile);
        assert_eq!(clean, "ab[2Jcdefgh\ti\nj");
        for bracketed in [false, true] {
            let bytes = paste_bytes(&clean, bracketed);
            let body = if bracketed {
                &bytes[6..bytes.len() - 6]
            } else {
                &bytes[..]
            };
            // Plain paste turns line breaks into CR; nothing else below 0x20 but tab.
            assert!(
                body.iter()
                    .all(|b| *b >= 0x20 && *b != 0x7f || matches!(b, b'\t' | b'\r' | b'\n')),
                "{body:?}"
            );
        }
        assert_eq!(quick_text_bytes("ls -l\n\tx"), "ls -l\n\tx");
    }

    #[test]
    fn plain_paste_uses_cr() {
        assert_eq!(paste_bytes("a\nb\r\nc", false), b"a\rb\rc");
    }

    #[test]
    fn font_pick_prefers_first_available() {
        let f = pick_font(&["Liberation Mono".into(), "DejaVu Sans Mono".into()]);
        assert_eq!(f.family.as_ref(), "DejaVu Sans Mono");
        let f = pick_font(&[]);
        assert_eq!(f.family.as_ref(), "monospace");
        let f = pick_font(&["Courier New".into(), "Cascadia Mono".into()]);
        assert_eq!(
            f.family.as_ref(),
            "Cascadia Mono",
            "Cascadia Mono comes before Courier New"
        );
    }

    #[test]
    fn layout_is_a_function_of_bounds_and_metrics() {
        // 804 x 424 with 4 px padding each side: 796 / 8 = 99 columns, 416 / 16 = 26 rows.
        let l = layout(804.0, 424.0);
        assert_eq!((l.cols, l.rows), (99, 26));
        assert_eq!((l.origin.x, l.origin.y), (px(14.0), px(34.0)));
        // A different size gives a different layout from the same inputs: nothing is remembered.
        let smaller = layout(404.0, 224.0);
        assert_eq!((smaller.cols, smaller.rows), (49, 13));
        assert_eq!(layout(804.0, 424.0), l);
        // Degenerate sizes still give a usable grid.
        let tiny = layout(1.0, 1.0);
        assert_eq!((tiny.cols, tiny.rows), (1, 1));
    }

    #[test]
    fn positions_map_to_cells_and_halves() {
        let l = layout(804.0, 424.0);
        // origin is (14, 34); cell (3, 2) starts at (14 + 24, 34 + 32) = (38, 66).
        assert_eq!(
            l.cell_at(point(px(38.0 + 1.0), px(66.0 + 1.0))),
            (3, 2, Side::Left)
        );
        assert_eq!(
            l.cell_at(point(px(38.0 + 5.0), px(66.0 + 15.0))),
            (3, 2, Side::Right)
        );
        // Outside the grid clamps to the nearest cell.
        assert_eq!(l.cell_at(point(px(-50.0), px(-50.0))).0, 0);
        assert_eq!(l.cell_at(point(px(-50.0), px(-50.0))).1, 0);
        assert_eq!(
            (
                l.cell_at(point(px(9999.0), px(9999.0))).0,
                l.cell_at(point(px(9999.0), px(9999.0))).1
            ),
            (98, 25)
        );
    }

    #[test]
    fn selection_points_follow_the_scrollback_offset() {
        let l = layout(804.0, 424.0);
        let pos = point(px(38.0 + 1.0), px(66.0 + 1.0)); // cell (3, 2)
        let (p, _) = l.selection_point(pos, 0);
        assert_eq!((p.line.0, p.column.0), (2, 3));
        // Scrolled back 10 lines: the same screen cell is 10 lines up in the grid.
        let (p, _) = l.selection_point(pos, 10);
        assert_eq!((p.line.0, p.column.0), (-8, 3));
    }

    #[test]
    fn a_title_reset_goes_back_to_the_default() {
        assert_eq!(resolve_title(Some("vim".into()), "bash"), "vim");
        assert_eq!(resolve_title(None, "bash"), "bash");
        // An OSC title is untrusted: no control or bidi characters, one line, capped.
        assert_eq!(
            resolve_title(Some("a\u{202e}b\nc\x1b".into()), "bash"),
            "ab c"
        );
        assert_eq!(resolve_title(Some("\u{202e}\n".into()), "bash"), "bash");
        assert_eq!(
            resolve_title(Some("x".repeat(10_000)), "bash")
                .chars()
                .count(),
            crate::ui::display::TITLE_MAX
        );
    }

    #[test]
    fn status_lines_name_the_status_or_the_signal() {
        assert_eq!(
            status_line(&SessionEnd::Exited(127)),
            "[process exited with status 127]"
        );
        assert_eq!(
            status_line(&SessionEnd::Exited(-1)),
            "[process exited with status -1]"
        );
        assert_eq!(
            status_line(&SessionEnd::Exited(-2146232797)),
            "[process exited with status -2146232797 (0x80131623, .NET fail-fast)]"
        );
        assert_eq!(
            status_line(&SessionEnd::Signaled("SEGV".into())),
            "[killed by signal SEGV]"
        );
    }

    #[test]
    fn blink_stops_after_the_idle_timeout() {
        assert!(!blink_timed_out(std::time::Duration::from_secs(9)));
        assert!(blink_timed_out(BLINK_TIMEOUT));
        assert!(blink_timed_out(std::time::Duration::from_secs(3600)));
    }

    #[test]
    fn blink_needs_every_condition() {
        assert!(blink_wanted(true, true, true, true, false));
        assert!(!blink_wanted(false, true, true, true, false), "setting off");
        assert!(
            !blink_wanted(true, false, true, true, false),
            "view not focused"
        );
        assert!(
            !blink_wanted(true, true, false, true, false),
            "window inactive"
        );
        assert!(
            !blink_wanted(true, true, true, false, false),
            "cursor hidden"
        );
        assert!(!blink_wanted(true, true, true, true, true), "session ended");
    }

    #[test]
    fn blink_phase_toggles_and_resets() {
        let mut p = BlinkPhase::default();
        assert!(p.visible(true));
        p.toggle();
        assert!(!p.visible(true));
        assert!(
            p.visible(false),
            "without a timer the cursor is always drawn"
        );
        p.reset();
        assert!(p.visible(true));
    }

    #[test]
    fn grid_estimate_follows_size_and_clamps() {
        // 804 x 424 content, 4 px padding: 796 / 8 = 99, 416 / 16 = 26.
        assert_eq!(grid_for(8.0, 16.0, 804.0, 424.0), (99, 26));
        // A larger cell gives a smaller grid.
        assert_eq!(grid_for(16.0, 32.0, 804.0, 424.0), (49, 13));
        assert_eq!(grid_for(8.0, 16.0, 10.0, 10.0), (20, 5));
        assert_eq!(grid_for(1.0, 1.0, 9999.0, 9999.0), (500, 200));
        assert_eq!(
            grid_for(0.0, 0.0, 100.0, 100.0),
            (92, 92),
            "zero cell size does not divide by zero"
        );
    }

    #[test]
    fn settings_map_to_emulator_options() {
        use alacritty_terminal::vte::ansi::CursorShape;
        use nekoterm_store::settings::CursorStyle as S;
        let mut s = TermSettings::default();
        assert_eq!(s.emu().cursor_shape, CursorShape::Block);
        s.cursor_style = S::Beam;
        s.scrollback_lines = 123;
        s.osc52 = crate::osc52::Osc52Mode::Off;
        assert_eq!(
            s.emu(),
            EmuOptions {
                scrollback_lines: 123,
                cursor_shape: CursorShape::Beam,
                osc52: crate::osc52::Osc52Mode::Off,
            }
        );
        assert_eq!(
            s.emu().config().osc52,
            alacritty_terminal::term::Osc52::Disabled
        );
        s.cursor_style = S::Underline;
        assert_eq!(s.emu().cursor_shape, CursorShape::Underline);
        // The scrollback is capped.
        assert_eq!(
            EmuOptions {
                scrollback_lines: usize::MAX,
                cursor_shape: CursorShape::Block,
                osc52: crate::osc52::Osc52Mode::Write,
            }
            .config()
            .scrolling_history,
            1_000_000
        );
    }

    #[test]
    fn a_selection_gesture_ends_when_its_release_went_elsewhere() {
        // Review of the rc.4 polish: Ctrl+Tab or a dialog mid-drag took the release away, the
        // gesture stayed open, and a later release anywhere copied the old selection.
        let mut g = SelectGesture::default();
        g.press();
        assert!(g.moved(true), "a drag extends the selection");
        assert!(g.release(), "its release copies");
        g.press();
        g.focus_lost();
        assert!(!g.release(), "focus went elsewhere mid-drag");
        g.press();
        assert!(!g.moved(false), "the button is up: the release was missed");
        assert!(!g.release());
        assert!(!g.release(), "a release with no press");
    }
    #[test]
    fn only_a_release_that_ends_the_users_own_selection_copies() {
        // rc.4 on-screen item 3: leaving a tab that still had a selection copied it again.
        assert!(release_copies(true, true, true));
        assert!(
            !release_copies(false, true, true),
            "a release after a press elsewhere copied"
        );
        assert!(!release_copies(true, false, true), "copy on select is off");
        assert!(!release_copies(true, true, false), "nothing selected");
    }

    #[test]
    fn composition_width_counts_columns() {
        assert_eq!(display_cols("abc"), 3);
        assert_eq!(display_cols("\u{65e5}\u{672c}"), 4);
        assert_eq!(display_cols("e\u{301}"), 1);
        assert_eq!(utf16_len("a\u{1f600}"), 3);
    }

    #[test]
    fn hidden_wake_notifies_only_when_stream_dirty() {
        assert_eq!(
            wake_notify(true, false),
            WakeNotify {
                notify: true,
                follow_find: true,
                defer_hidden: false,
            }
        );
        assert_eq!(
            wake_notify(false, false),
            WakeNotify {
                notify: false,
                follow_find: false,
                defer_hidden: true,
            }
        );
        assert_eq!(
            wake_notify(false, true),
            WakeNotify {
                notify: true,
                follow_find: false,
                defer_hidden: true,
            }
        );
    }

    #[test]
    fn coalescing_requires_narrow_non_natural_ascii() {
        use crate::runs::{Segment, TextStyle, Underline};
        use alacritty_terminal::vte::ansi::Rgb;
        let style = TextStyle {
            fg: Rgb {
                r: 255,
                g: 255,
                b: 255,
            },
            bold: false,
            italic: false,
            underline: Underline::None,
            underline_color: None,
            strike: false,
        };
        let ascii = Segment {
            col: 0,
            glyph_cols: 1,
            text: "abc".into(),
            style,
            natural: false,
        };
        let utf8 = Segment {
            col: 3,
            glyph_cols: 1,
            text: "café".into(),
            style,
            natural: false,
        };
        let wide = Segment {
            col: 7,
            glyph_cols: 2,
            text: "日".into(),
            style,
            natural: false,
        };
        let nat = Segment {
            col: 9,
            glyph_cols: 1,
            text: "e\u{301}".into(),
            style,
            natural: true,
        };
        assert!(can_coalesce_narrow(&ascii));
        assert!(!can_coalesce_narrow(&utf8));
        assert!(!can_coalesce_narrow(&wide));
        assert!(!can_coalesce_narrow(&nat));
    }

    #[test]
    fn evict_cached_shapes_clears_shapes_and_preserves_snapshot() {
        let mut frame = Frame::default();
        frame.snap.rows.push(crate::snapshot::RowView {
            cells: Vec::new(),
            zw: Vec::new(),
            generation: 7,
        });
        frame.shapes.push(RowShape {
            generation: 7,
            triggers_gen: 0,
            bg: Vec::new(),
            segs: Vec::new(),
        });
        frame.shapes.clear();
        assert!(frame.shapes.is_empty());
        assert_eq!(frame.snap.rows.len(), 1);
        assert_eq!(frame.snap.rows[0].generation, 7);
    }

    #[test]
    fn duration_pill_avoids_text_and_cursor_collision() {
        use crate::runs::{TextStyle, Underline};
        use crate::snapshot::CursorView;
        use alacritty_terminal::vte::ansi::{CursorShape, Rgb};
        let style = TextStyle {
            fg: Rgb {
                r: 255,
                g: 255,
                b: 255,
            },
            bold: false,
            italic: false,
            underline: Underline::None,
            underline_color: None,
            strike: false,
        };
        let blank = CellView::new(' ', 1, style, Rgb { r: 0, g: 0, b: 0 });
        let mut row = vec![blank; 40];
        assert_eq!(
            can_place_duration_badge(Some(&row), None, 0, 40, 8),
            Some(32)
        );
        // Cursor overlapping the pill area suppresses the badge.
        let cur = Some(CursorView {
            row: 0,
            col: 33,
            cols: 1,
            shape: CursorShape::Block,
        });
        assert_eq!(can_place_duration_badge(Some(&row), cur, 0, 40, 8), None);
        // Non-blank text in the right columns suppresses the badge.
        row[35].ch = 'x';
        assert_eq!(can_place_duration_badge(Some(&row), None, 0, 40, 8), None);
        assert_eq!(duration_pill_text(false, Some(0), "1.2s"), "✓ 1.2s");
        assert_eq!(duration_pill_text(true, Some(2), "3.4s"), "✗ 2 · 3.4s");
    }

    #[test]
    fn sticky_prompt_hides_when_find_open_or_mouse_reporting_active() {
        assert!(sticky_prompt_allowed(false, TermMode::NONE));
        assert!(!sticky_prompt_allowed(true, TermMode::NONE));
        assert!(!sticky_prompt_allowed(false, TermMode::MOUSE_REPORT_CLICK));
        assert!(!sticky_prompt_allowed(false, TermMode::MOUSE_DRAG));
        assert!(!sticky_prompt_allowed(false, TermMode::MOUSE_MOTION));
    }

    #[test]
    fn apply_row_highlights_colors_matching_cells_and_skips_when_empty() {
        use alacritty_terminal::vte::ansi::Rgb;
        use nekoterm_store::triggers::{TriggerMatcher, TriggerRule};

        let style = crate::runs::TextStyle {
            fg: Rgb {
                r: 200,
                g: 200,
                b: 200,
            },
            bold: false,
            italic: false,
            underline: Underline::None,
            underline_color: None,
            strike: false,
        };
        let bg = Rgb { r: 0, g: 0, b: 0 };
        let row = crate::snapshot::RowView {
            cells: "ok ERROR now"
                .chars()
                .map(|c| CellView::new(c, 1, style, bg))
                .collect(),
            zw: Vec::new(),
            generation: 1,
        };

        let empty = TriggerMatcher::default();
        assert!(apply_row_highlights(&row, &empty).is_none());

        let rules = vec![TriggerRule {
            id: "e1".into(),
            name: "Errors".into(),
            enabled: true,
            pattern: "ERROR".into(),
            is_regex: false,
            case_sensitive: true,
            highlight_fg: Some("#ff1122".into()),
            highlight_bg: Some("#331100".into()),
            notify: false,
            bell: false,
        }];
        let matcher = TriggerMatcher::compile(&rules);
        let colored = apply_row_highlights(&row, &matcher).expect("matched row");
        assert_eq!(colored[0].style.fg, style.fg);
        assert_eq!(
            colored[3].style.fg,
            Rgb {
                r: 0xff,
                g: 0x11,
                b: 0x22
            }
        );
        assert_eq!(
            colored[7].bg,
            Rgb {
                r: 0x33,
                g: 0x11,
                b: 0x00
            }
        );
        assert_eq!(colored[8].style.fg, style.fg);
    }

    #[test]
    fn trigger_rate_limiter_keys_by_rule_id_and_caps_burst_to_four() {
        let mut limiter = TriggerRateLimiter::default();
        let t0 = Instant::now();
        // Distinct rule_ids are allowed up to 4 per 2s window, even if they share a display name.
        assert!(limiter.allow("id-1", t0));
        assert!(!limiter.allow("id-1", t0 + std::time::Duration::from_millis(500)));
        assert!(limiter.allow("id-2", t0 + std::time::Duration::from_millis(10)));
        assert!(limiter.allow("id-3", t0 + std::time::Duration::from_millis(20)));
        assert!(limiter.allow("id-4", t0 + std::time::Duration::from_millis(30)));
        // 5th distinct rule within 2s is capped by the cross-rule burst limit.
        assert!(!limiter.allow("id-5", t0 + std::time::Duration::from_millis(40)));
        // After the 2s window passes, alerts are allowed again as older entries expire.
        assert!(limiter.allow("id-5", t0 + TRIGGER_ALERT_COOLDOWN));
        assert!(limiter.allow(
            "id-1",
            t0 + TRIGGER_ALERT_COOLDOWN + std::time::Duration::from_millis(10)
        ));
    }

    #[test]
    fn ligatures_allow_natural_shaping_only_for_ascii_single_width_ligature_runs() {
        let cw = px(8.0);
        // Ligatures off: force exact cell width on non-natural segments.
        assert_eq!(
            segment_force_width(false, 1, "a != b -> c", cw, false),
            Some(cw)
        );
        // Ligatures on + pure ASCII 1-col segment with a 2+ punctuation run: natural shaping.
        assert_eq!(segment_force_width(false, 1, "a != b -> c", cw, true), None);
        assert_eq!(segment_force_width(false, 1, "std::vec", cw, true), None);
        // Plain prose / identifiers stay strictly grid-locked even when ligatures are on.
        assert_eq!(
            segment_force_width(false, 1, "hello world", cw, true),
            Some(cw)
        );
        assert_eq!(
            segment_force_width(false, 1, "foo_bar.baz", cw, true),
            Some(cw)
        );
        // Non-ASCII / box drawing / wide / natural segments keep their grid constraints.
        assert_eq!(segment_force_width(false, 1, "─┼─", cw, true), Some(cw));
        assert_eq!(
            segment_force_width(false, 2, "日本", cw, true),
            Some(cw * 2.0)
        );
        assert_eq!(segment_force_width(true, 1, "e\u{301}", cw, true), None);
    }

    #[test]
    fn mixed_box_drawing_and_ligatures_never_enable_ligatures_with_force_width() {
        let cw = px(8.0);
        let style = crate::runs::TextStyle {
            fg: alacritty_terminal::vte::ansi::Rgb {
                r: 255,
                g: 255,
                b: 255,
            },
            bold: false,
            italic: false,
            underline: crate::runs::Underline::None,
            underline_color: None,
            strike: false,
        };
        let bg = alacritty_terminal::vte::ansi::Rgb { r: 0, g: 0, b: 0 };
        let row: Vec<CellView> = "│ a != b │"
            .chars()
            .map(|ch| CellView::new(ch, 1, style, bg))
            .collect();
        let segs = text_segments(&row, &[]);
        assert_eq!(segs.len(), 3);
        assert_eq!((segs[0].col, segs[0].text.as_str()), (0, "│"));
        assert_eq!((segs[1].col, segs[1].text.as_str()), (2, "a != b"));
        assert_eq!((segs[2].col, segs[2].text.as_str()), (9, "│"));

        let lig_on = crate::ligatures::font_features(true);
        let lig_off = crate::ligatures::font_features(false);

        let (f0, feat0) = segment_shaping(&segs[0], cw, true, &lig_on);
        assert_eq!(f0, Some(cw));
        assert_eq!(feat0, lig_off);

        let (f1, feat1) = segment_shaping(&segs[1], cw, true, &lig_on);
        assert_eq!(f1, None);
        assert_eq!(feat1, lig_on);

        let (f2, feat2) = segment_shaping(&segs[2], cw, true, &lig_on);
        assert_eq!(f2, Some(cw));
        assert_eq!(feat2, lig_off);

        // Plain prose with ligatures enabled is also grid-locked with ligatures disabled.
        let prose_row: Vec<CellView> = "│ hello_world │"
            .chars()
            .map(|ch| CellView::new(ch, 1, style, bg))
            .collect();
        for seg in text_segments(&prose_row, &[]) {
            let (force, feat) = segment_shaping(&seg, cw, true, &lig_on);
            assert_eq!(
                force,
                Some(cw),
                "segment {:?} should be grid-locked",
                seg.text
            );
            assert_eq!(
                feat, lig_off,
                "forced segment {:?} must disable ligatures",
                seg.text
            );
        }
    }
}
