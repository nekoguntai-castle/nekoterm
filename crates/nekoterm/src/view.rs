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
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::CursorShape;
use futures::StreamExt;
use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, Corners, DragMoveEvent, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, ExternalPaths, FocusHandle, Focusable, Font,
    FontFallbacks, FontStyle, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point,
    Render, RenderImage, ScrollDelta, ScrollWheelEvent, ShapedLine, Size,
    StatefulInteractiveElement, StrikethroughStyle, Styled, TextRun, UTF16Selection,
    UnderlineStyle, Window, canvas, div, fill, outline, point, px, size,
};
use nekoterm_core::shell::ShellKind;
use nekoterm_core::shell_integration::WorkingDir;
use nekoterm_core::shell_integration::marks::LineId;
use nekoterm_core::terminal::graphics::Placement;
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use unicode_width::UnicodeWidthChar;

#[cfg(all(test, not(windows)))]
mod copy_select_tests;
mod find_ui;
#[cfg(all(test, not(windows)))]
mod osc_tests;
#[cfg(all(test, not(windows)))]
mod ux_tests;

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

/// Visual bell flash duration.
pub const BELL_FLASH_DURATION: std::time::Duration = std::time::Duration::from_millis(150);
const ZOOM_PILL_DURATION: std::time::Duration = std::time::Duration::from_millis(1200);

/// Slim overlay scrollbar geometry constants (logical pixels).
pub const SCROLLBAR_WIDTH: f32 = 6.0;
pub const SCROLLBAR_MARGIN: f32 = 2.0;
pub const SCROLLBAR_HIT_WIDTH: f32 = 14.0;
pub const SCROLLBAR_MIN_THUMB: f32 = 20.0;
const SCROLLBAR_RECENT_WINDOW: std::time::Duration = std::time::Duration::from_millis(1200);

/// Generic `ui.*` key for the terminal bell setting.
pub const BELL_KEY: &str = "ui.bell";

/// What happens when the emulator emits `TermEvent::Bell`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BellMode {
    Off,
    #[default]
    Visual,
    Audible,
}

pub fn serialize_bell(mode: BellMode) -> &'static str {
    match mode {
        BellMode::Off => "off",
        BellMode::Visual => "visual",
        BellMode::Audible => "audible",
    }
}

pub fn parse_bell(s: &str) -> BellMode {
    match s {
        "off" => BellMode::Off,
        "audible" => BellMode::Audible,
        _ => BellMode::Visual,
    }
}

pub fn bell_chosen(s: &nekoterm_store::settings::AppSettings) -> BellMode {
    s.extra
        .get(BELL_KEY)
        .and_then(|v| v.as_str())
        .map_or(BellMode::Visual, parse_bell)
}

/// Overlay opacity (`0.0..=0.14`) for the visual bell flash at `elapsed` since the bell fired.
/// Returns `0.0` when reduced motion is active.
pub fn visual_bell_alpha(elapsed: Option<std::time::Duration>) -> f32 {
    visual_bell_alpha_for(elapsed, crate::ui::motion::reduced())
}

/// Pure helper for [`visual_bell_alpha`] with an explicit `reduced_motion` flag.
pub fn visual_bell_alpha_for(elapsed: Option<std::time::Duration>, reduced_motion: bool) -> f32 {
    if reduced_motion {
        return 0.0;
    }
    let Some(elapsed) = elapsed else {
        return 0.0;
    };
    if elapsed >= BELL_FLASH_DURATION {
        0.0
    } else {
        0.14
    }
}

/// Effective font size for a pane, combining its base size and ephemeral per-pane zoom delta.
pub fn effective_font_size(base_size: f32, zoom_delta: f32) -> f32 {
    let base = crate::appearance::clamp_font_size(base_size);
    let delta = if zoom_delta.is_finite() {
        zoom_delta
    } else {
        0.0
    };
    crate::appearance::clamp_font_size(base + delta)
}

const IS_MACOS: bool = cfg!(target_os = "macos");

/// Whether the link-click/hover modifier (`Ctrl`, or `Cmd` on macOS) is held without `Alt` for a
/// given OS flag.
pub fn link_modifier_for_os(is_macos: bool, ctrl: bool, platform: bool, alt: bool) -> bool {
    (ctrl || (is_macos && platform)) && !alt
}

/// Whether the link-click/hover modifier (`Ctrl`, or `Cmd` on macOS) is held without `Alt`.
pub fn link_modifier_held(ctrl: bool, platform: bool, alt: bool) -> bool {
    link_modifier_for_os(IS_MACOS, ctrl, platform, alt)
}

fn link_modifier_active(modifiers: &gpui::Modifiers) -> bool {
    link_modifier_held(modifiers.control, modifiers.platform, modifiers.alt)
}

/// What a hovered link was resolved against: the grid (`Shared::grid_gen`, which the parser raises
/// under the terminal lock every time it has changed the grid) and the viewport's place in the
/// history. Both are read under the same terminal lock as the grid cells. A link is good only for
/// the stamp it was resolved against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LinkStamp {
    grid_gen: u64,
    display_offset: usize,
}

/// The terminal mode the view acts on. While the session runs it is the program's own mode.
/// Once the session has ended nobody reads the mouse any more, so the mouse-reporting and
/// alternate-scroll bits the dead program left behind are masked: the wheel scrolls history, link
/// gestures and the scrollbar work, the sticky prompt shows. ALT_SCREEN is deliberately kept: the
/// grid still is the alternate screen, and `current_input` must keep refusing to read it.
fn effective_mode(mode: TermMode, ended: bool) -> TermMode {
    if ended {
        mode & !(TermMode::MOUSE_MODE | TermMode::ALTERNATE_SCROLL)
    } else {
        mode
    }
}

fn link_gesture_active(mode: TermMode, modifiers: &gpui::Modifiers) -> bool {
    link_modifier_active(modifiers)
        && (!mouse::reporting(mode, modifiers.shift) || (IS_MACOS && modifiers.platform))
}

/// Pure geometry of the terminal scrollback overlay thumb inside the viewport track.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarGeometry {
    pub thumb_top: f32,
    pub thumb_height: f32,
    pub track_height: f32,
}

/// Compute the scrollbar thumb position and size for a terminal with `history_size` scrollback
/// lines. `display_offset == 0` sits at the bottom of the track; `history_size` sits at the top.
pub fn scrollbar_geometry(
    viewport_height: f32,
    screen_lines: usize,
    history_size: usize,
    display_offset: usize,
) -> Option<ScrollbarGeometry> {
    if history_size == 0 || screen_lines == 0 || viewport_height <= 0.0 {
        return None;
    }
    let track_height = (viewport_height - SCROLLBAR_MARGIN * 2.0).max(1.0);
    let total = screen_lines.saturating_add(history_size);
    let thumb_height = (track_height * (screen_lines as f32 / total as f32))
        .max(SCROLLBAR_MIN_THUMB)
        .min(track_height);
    let travel = (track_height - thumb_height).max(0.0);
    let offset = display_offset.min(history_size);
    let frac_from_top = 1.0 - (offset as f32 / history_size as f32);
    let thumb_top = (frac_from_top * travel).clamp(0.0, travel);
    Some(ScrollbarGeometry {
        thumb_top,
        thumb_height,
        track_height,
    })
}

/// Map a thumb top offset (in track coordinates `0..=travel`) back to a clamped `display_offset`.
pub fn scrollbar_offset_for_thumb_top(
    geom: ScrollbarGeometry,
    history_size: usize,
    thumb_top: f32,
) -> usize {
    if history_size == 0 {
        return 0;
    }
    let travel = (geom.track_height - geom.thumb_height).max(0.0);
    if travel <= 0.0 {
        return 0;
    }
    let clamped_top = thumb_top.clamp(0.0, travel);
    let frac_from_top = clamped_top / travel;
    ((1.0 - frac_from_top) * history_size as f32)
        .round()
        .clamp(0.0, history_size as f32) as usize
}

/// Whether the slim overlay scrollbar should be shown.
pub fn scrollbar_visible(
    history_size: usize,
    display_offset: usize,
    hovered: bool,
    dragging: bool,
    recently_scrolled: bool,
) -> bool {
    history_size > 0 && (display_offset > 0 || hovered || dragging || recently_scrolled)
}

/// Overview tick category along the scrollbar track, ordered from lowest to highest visual
/// priority when multiple ticks coalesce into the same vertical pixel bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScrollbarTickKind {
    PromptOk,
    PromptFailed,
    TriggerAlert,
    FindMatch,
    FindCurrent,
}

/// One coalesced overview tick along the scrollbar track (`y` is relative to track top).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarTick {
    pub y: f32,
    pub height: f32,
    pub kind: ScrollbarTickKind,
}

/// Bucket height in logical pixels for coalescing scrollbar overview ticks.
const SCROLLBAR_TICK_BUCKET_PX: f32 = 2.0;
const SCROLLBAR_TICK_MAX_BUCKETS: usize = 2048;

/// Compute coalesced scrollbar overview ticks for find matches, OSC 133 prompt marks, and trigger
/// alerts across `oldest_stable_row..oldest_stable_row + total_lines`.
///
/// Multiple markers landing in the same 2 px vertical bucket coalesce by priority
/// (`FindCurrent > FindMatch > TriggerAlert > PromptFailed > PromptOk`), keeping painted quads
/// strictly bounded even for 10,000+ matches.
#[allow(clippy::too_many_arguments)]
pub fn compute_scrollbar_ticks(
    track_height: f32,
    oldest_stable_row: i64,
    total_lines: usize,
    alt_screen: bool,
    prompt_marks: &[crate::shell_state::ScrollbarPromptMark],
    alert_lines: &[i64],
    find_matches: &[nekoterm_term_core::find::Span],
    find_current: Option<usize>,
) -> Vec<ScrollbarTick> {
    if track_height <= 0.0 || !track_height.is_finite() || total_lines == 0 {
        return Vec::new();
    }
    let bucket_count = ((track_height / SCROLLBAR_TICK_BUCKET_PX).ceil() as usize)
        .clamp(1, SCROLLBAR_TICK_MAX_BUCKETS);
    let mut buckets: Vec<Option<ScrollbarTickKind>> = vec![None; bucket_count];
    let max_y = (track_height - SCROLLBAR_TICK_BUCKET_PX).max(0.0);
    let denom = (total_lines.saturating_sub(1)).max(1) as f32;

    let mut insert = |row: i64, kind: ScrollbarTickKind| {
        let Some(rel) = row.checked_sub(oldest_stable_row) else {
            return;
        };
        if rel < 0 || (rel as u64) >= (total_lines as u64) {
            return;
        }
        let frac = if total_lines <= 1 {
            0.0
        } else {
            (rel as f32 / denom).clamp(0.0, 1.0)
        };
        let y = (frac * max_y).clamp(0.0, max_y);
        let idx = ((y / SCROLLBAR_TICK_BUCKET_PX).floor() as usize).min(bucket_count - 1);
        if buckets[idx].is_none_or(|prev| kind > prev) {
            buckets[idx] = Some(kind);
        }
    };

    if !alt_screen {
        for pm in prompt_marks {
            let kind = if pm.failed {
                ScrollbarTickKind::PromptFailed
            } else {
                ScrollbarTickKind::PromptOk
            };
            insert(pm.prompt_line, kind);
        }
        for &line in alert_lines {
            insert(line, ScrollbarTickKind::TriggerAlert);
        }
    }
    for (idx, span) in find_matches.iter().enumerate() {
        let kind = if find_current == Some(idx) {
            ScrollbarTickKind::FindCurrent
        } else {
            ScrollbarTickKind::FindMatch
        };
        insert(span.start.row, kind);
    }

    let mut out = Vec::new();
    for (b, slot) in buckets.into_iter().enumerate() {
        if let Some(kind) = slot {
            let height = if kind == ScrollbarTickKind::FindCurrent {
                3.0_f32.min(track_height)
            } else {
                SCROLLBAR_TICK_BUCKET_PX.min(track_height)
            };
            let y = (b as f32 * SCROLLBAR_TICK_BUCKET_PX).min((track_height - height).max(0.0));
            out.push(ScrollbarTick { y, height, kind });
        }
    }
    out
}

/// Whether the cursor should blink: requires the user's `cursor_blink` setting AND the
/// emulator's resolved DECSCUSR / DEC private mode 12 blinking flag, and is disabled whenever
/// reduced motion is active.
pub fn cursor_blinking(setting_enabled: bool, emu_blinking: bool) -> bool {
    cursor_blinking_for(setting_enabled, emu_blinking, crate::ui::motion::reduced())
}

/// Pure helper for [`cursor_blinking`] with an explicit `reduced_motion` flag.
pub fn cursor_blinking_for(
    setting_enabled: bool,
    emu_blinking: bool,
    reduced_motion: bool,
) -> bool {
    !reduced_motion && setting_enabled && emu_blinking
}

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
    /// What the terminal bell does (`ui.bell`).
    pub bell: BellMode,
    /// Detect in-band file transfer signatures (`ui.inband_transfers`).
    pub inband_transfers: bool,
    /// Handling mode for `tmux -CC` control-mode sequences (`ui.tmux_cc_mode`).
    pub tmux_cc_mode: crate::tmux_ui::TmuxCcMode,
    /// Session logging of a tab started with these settings (`None`: not logging).
    pub log: Option<crate::streams::logging::LogSpec>,
    /// Opacity of the default background fill (below 1 only with a window backdrop on).
    pub bg_alpha: f32,
    /// The window tint in force (`bg_effect::applied_tint`): `None` while solid, with a picture or
    /// when none is set. The fill is painted from it; the theme gets it only for contrast
    /// (`contrast_window_tint`).
    pub window_tint: Option<alacritty_terminal::vte::ansi::Rgb>,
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
            bell: BellMode::Visual,
            inband_transfers: true,
            tmux_cc_mode: crate::tmux_ui::TmuxCcMode::Ask,
            log: None,
            bg_alpha: 1.0,
            window_tint: None,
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
            cursor_blink: self.cursor_blink,
            osc52: self.osc52,
        }
    }
}

/// `c` with its opacity set to `a` (a window backdrop lets the default background show through).
fn with_alpha(mut c: gpui::Hsla, a: f32) -> gpui::Hsla {
    c.a = a;
    c
}

/// The fill of a cell a program gave its own background colour (a tmux status line or theme, a
/// highlighted line): drawn at the same opacity as the default background, so a see-through
/// window stays see-through under a program that paints every cell. Selection, search marks and
/// the cursor are drawn separately and stay solid.
/// The stretches of one row between `left` and `right` that no coloured cell covers. `spans`
/// are (first column, columns), in column order and not overlapping, as `bg_spans` gives them.
fn fill_gaps(
    left: f32,
    right: f32,
    origin_x: f32,
    cw: f32,
    spans: impl Iterator<Item = (usize, usize)>,
) -> Vec<(f32, f32)> {
    let mut out = Vec::new();
    let mut x = left;
    for (col, cols) in spans {
        let s = (origin_x + cw * col as f32).clamp(left, right);
        let e = (origin_x + cw * (col + cols) as f32).clamp(left, right);
        if s > x {
            out.push((x, s));
        }
        x = x.max(e);
    }
    if right > x {
        out.push((x, right));
    }
    out
}

impl TermSettings {
    /// The fill of a pane that holds a terminal (SSH, telnet, serial): its theme background at the
    /// window opacity, and none behind a live terminal in a see-through window, which paints its
    /// own fill (a second layer would make the pane look solid).
    pub fn host_fill(&self, background: gpui::Hsla, has_terminal: bool) -> gpui::Hsla {
        let a = if has_terminal && self.bg_alpha < 1.0 {
            0.0
        } else {
            self.bg_alpha.clamp(0.0, 1.0)
        };
        // A see-through window is filled with the tint when there is one, as a terminal is.
        let ground = self.window_tint.map_or(background, hsla);
        with_alpha(ground, a)
    }

    /// The opacity minimum contrast assumes for coloured cells (`Theme::cell_bg_alpha`): the
    /// window opacity only when contrast is on and there is no picture, else 1. Kept at 1 when it
    /// does not matter, so moving the opacity slider does not restyle every row.
    pub fn contrast_bg_alpha(&self) -> f32 {
        if self.min_contrast > 1.0 && self.bg_image.is_none() && self.bg_alpha < 1.0 {
            self.bg_alpha
        } else {
            1.0
        }
    }

    /// The tint minimum contrast measures default cells against (`Theme::window_tint`): the
    /// window tint only when contrast is on, else `None`. The fill itself is painted from
    /// `window_tint`; kept out of the theme when contrast is off, so dragging the tint picker
    /// does not restyle every row.
    pub fn contrast_window_tint(&self) -> Option<alacritty_terminal::vte::ansi::Rgb> {
        self.window_tint.filter(|_| self.min_contrast > 1.0)
    }
}

fn cell_bg_fill(c: gpui::Hsla, bg_alpha: f32) -> gpui::Hsla {
    with_alpha(c, c.a.min(bg_alpha))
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

/// Snapshot taken right before writing a submit key to the PTY so fast local shells cannot
/// race ahead of `Root::typed_in` opening a Fleet Diff round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreSubmitSnapshot {
    pub session_token: u64,
    pub command_started_seq: u64,
    pub orphan_end_seq: u64,
    pub integration_seen: bool,
    pub command_seen: bool,
    pub hidden: bool,
    pub command_hint: Option<String>,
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
        /// Pre-submit Fleet Diff baseline snapshot captured right before writing a submit key.
        pre_submit: Option<PreSubmitSnapshot>,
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

/// A submit keystroke (`Enter`, `NumpadEnter`, `Ctrl+M`, `Ctrl+J`) held while Prod Shield asks
/// the user to confirm a destructive command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmitKey {
    pub key: String,
    pub key_char: Option<String>,
    pub mods: Mods,
}

pub enum ViewEvent {
    TitleChanged,
    /// The user typed this into the view and the view sent it on. Nothing acts on it unless
    /// broadcast typing is on.
    Typed(Typed),
    /// The user asked to paste this text (Ctrl+Shift+V, Shift+Insert); `hidden` as for
    /// [`Typed`]. The host answers with [`TerminalView::paste_text`] for this view and, when
    /// `broadcast` is true under broadcast typing, for the others.
    PasteRequested {
        text: String,
        hidden: bool,
        broadcast: bool,
    },
    /// A right click that opens the terminal menu (the host draws it and runs the answer).
    ContextMenu(crate::term_menu::MenuRequest),
    /// The user `Ctrl/Cmd+Click`ed an HTTP(S) link in the terminal (always confirmed first).
    OpenLink(String),
    /// The user `Ctrl/Cmd+Click`ed a local `file[:line[:col]]` link in a plain local shell pane.
    OpenFileLink(crate::term_menu::FileLink),
    /// The emulator emitted `TermEvent::Bell`.
    Bell,
    /// An ended local shell was started again.
    Restarted,
    /// A Mosh or Eternal Terminal session's link changed (`nekoterm_core::resilient::LinkPhase`).
    Link(nekoterm_core::resilient::LinkPhase),
    /// Something was dropped on this pane (from the desktop or the Files view): the user pointed
    /// at it, so the host makes it the active pane as for a click (`ui/focus.rs` rule 2), and
    /// Enter then runs what was pasted.
    Pointed,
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
    /// An alert trigger rule with `notify = true` matched newly arriving output (rate-limited):
    /// the rule's name and how many alerts were held back since the last one shown.
    TriggerAlert(String, usize),
    /// A sanitized terminal notification (`OSC 9`, `OSC 777`, `OSC 99`) allowed by `ui.notifications`.
    Notification {
        title: String,
        body: String,
    },
    /// User clicked "All tabs" in the pane's find bar to open cross-tab search pre-filled with
    /// the current query and options.
    SearchAllTabs {
        query: String,
        opts: nekoterm_term_core::find::FindOptions,
    },
    /// A program set the clipboard (`OSC 52`, `ui.osc52` = write). The text is not written yet: the
    /// host does it only when the pane is the focused one (`osc52::write_allowed`) and says so.
    ClipboardWrite(String),
    /// Writes of that kind that were dropped (too large, or too fast): the notice text. The host\n    /// shows it only for a pane whose writes it would accept, so it never blames another tab.
    ClipboardDropped(String),
    /// Scrollback offset (`scrollback_offset()`) changed since the previous check.
    ScrollChanged,
    /// Transient terminal overlay mode (Copy Mode / Quick-Select) changed.
    ModeChanged,
    /// Terminal grid dimensions (`cols×rows`) changed (font zoom, settings font change, or bounds resize).
    GridResized,
    /// An in-band transfer (ZMODEM/XMODEM/YMODEM/trzsz) started, progressed, or finished.
    InbandTransferChanged,
    /// Local OS file(s) were dropped onto a remote SSH terminal pane (`DropTargetKind::SshRemote`).
    ExternalDrop(Vec<PathBuf>),
    /// Server file(s) dragged out of a Files view onto an SSH terminal pane: the escaped absolute
    /// paths to paste, and the browser they came from (the pane owner compares hosts).
    RemoteDrop {
        origin: Option<gpui::WeakEntity<crate::files::FilesView>>,
        text: String,
    },
    /// Prod Shield pre-Enter command firewall intercepted a destructive command on a Production
    /// pane (or while broadcasting to a Production receiver).
    FirewallBlocked {
        line: String,
        hit: crate::prod_shield::FirewallHit,
        submit: SubmitKey,
        session_token: u64,
    },
    /// A submit key was pressed while broadcasting with at least one Production member and the
    /// active pane itself did not match (or was on alt-screen). `Root` inspects every participating
    /// Production receiver's prompt line before sending the submit key to any pane.
    BroadcastSubmit {
        submit: SubmitKey,
        hidden: bool,
        session_token: u64,
    },
    /// An OSC 133 shell-integration command mark captured while Fleet Diff capture was armed.
    FleetMark {
        session_token: u64,
        event: crate::ui::fleet_diff::FleetMarkEvent,
    },
    /// A command mark for the flight recorder.
    FlightMark {
        session_token: u64,
        mark: crate::flight_recorder::FlightMark,
    },
    /// A `tmux -CC` control-mode adapter event (offer, wire bytes, dismiss, or exit).
    Tmux(crate::tmux_ui::TmuxAdapterMsg),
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
    #[cfg(test)]
    pub fn compute(bounds: Bounds<Pixels>, m: Metrics) -> GridLayout {
        Self::compute_with_gutter(bounds, m, 0.0)
    }

    /// Compute grid layout with an optional left gutter (e.g. inline per-line timestamps on Serial
    /// tabs). Shifts `origin.x` right by `left_gutter_px` and shrinks `cols` accordingly, keeping
    /// mouse selection, hyperlinks, Quick-Select, Copy Mode, and IME coordinates pixel-accurate.
    pub fn compute_with_gutter(
        bounds: Bounds<Pixels>,
        m: Metrics,
        left_gutter_px: f32,
    ) -> GridLayout {
        let pad = px(PADDING);
        let gutter = px(left_gutter_px.max(0.0));
        let avail_w = (f32::from(bounds.size.width - pad * 2.0 - gutter)).max(0.0);
        let cols = (avail_w / f32::from(m.cw)).floor().max(1.0) as usize;
        let rows = (f32::from(bounds.size.height - pad * 2.0) / f32::from(m.lh))
            .floor()
            .max(1.0) as usize;
        GridLayout {
            origin: point(bounds.origin.x + pad + gutter, bounds.origin.y + pad),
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

/// Banner text shown on an ended local pane, naming the live `close_pane` binding if bound.
pub fn ended_banner_text(end: &SessionEnd, close_key: Option<&str>) -> String {
    match close_key {
        Some(k) if !k.is_empty() => {
            format!(
                "{}  Press Enter to restart, {k} to close this pane.",
                status_line(end)
            )
        }
        _ => format!("{}  Press Enter to restart.", status_line(end)),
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

const DURATION_PILL_CACHE_MAX: usize = 64;

#[inline]
fn f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else if v.is_nan() {
        f32::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

#[inline]
fn hsla_bits(c: gpui::Hsla) -> [u32; 4] {
    [f32_bits(c.h), f32_bits(c.s), f32_bits(c.l), f32_bits(c.a)]
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DurationPillStyleKey {
    font: Font,
    pill_font_size_bits: u32,
    pill_fg_ok_bits: [u32; 4],
    pill_fg_failed_bits: [u32; 4],
    scale_factor_bits: u32,
}

/// Bounded cache of shaped OSC 133 duration badges keyed by `(label, failed)` and cleared
/// whenever font, pill font size, theme pill foreground colours, or window scale factor changes.
#[derive(Default)]
struct DurationPillCache {
    style: Option<DurationPillStyleKey>,
    entries: HashMap<(String, bool), ShapedLine>,
    #[cfg(all(test, not(windows)))]
    shape_count: usize,
}

impl DurationPillCache {
    fn clear(&mut self) {
        self.style = None;
        self.entries.clear();
    }

    fn sync_style(&mut self, key: DurationPillStyleKey) {
        if self.style.as_ref() != Some(&key) {
            self.entries.clear();
            self.style = Some(key);
        }
    }

    fn get_or_shape(
        &mut self,
        label: String,
        failed: bool,
        shape_fn: impl FnOnce(&str) -> ShapedLine,
    ) -> &ShapedLine {
        use std::collections::hash_map::Entry;
        let key = (label, failed);
        if self.entries.len() >= DURATION_PILL_CACHE_MAX && !self.entries.contains_key(&key) {
            self.entries.clear();
        }
        match self.entries.entry(key) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let shaped = shape_fn(&e.key().0);
                #[cfg(all(test, not(windows)))]
                {
                    self.shape_count += 1;
                }
                e.insert(shaped)
            }
        }
    }
}

/// Everything painting keeps between frames.
#[derive(Default)]
struct Frame {
    snap: Snapshot,
    shapes: Vec<RowShape>,
    gutter: Vec<crate::shell_state::GutterMark>,
    scrollbar_marks: Vec<crate::shell_state::ScrollbarPromptMark>,
    scrollbar_alerts: Vec<i64>,
    line_timestamps: Vec<Option<crate::terminal::LineStamp>>,
    prev_line_mono_ns: Option<u64>,
    alt_screen: bool,
    snap_gen: u64,
    snap_grid_gen: u64,
    sel_gen: u64,
    cursor_glyph: Option<CursorGlyph>,
    duration_pills: DurationPillCache,
    gfx_gen: u64,
    gfx_placements: Vec<(Placement, u32, u32)>,
    image_cache: HashMap<u64, Arc<RenderImage>>,
    stale_images: Vec<Arc<RenderImage>>,
}

/// How dropping OS files (`gpui::ExternalPaths`) onto this terminal view behaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropTargetKind {
    /// Local shell: format dropped paths for this shell and paste them via the paste path.
    LocalShell,
    /// SSH terminal: forward the drop to `SshView` -> `Root` for upload confirmation (or paste).
    SshRemote,
    /// Telnet / Serial / other attached stream: paste POSIX-escaped paths, never upload.
    StreamPaste,
}

/// How a local tab starts its shell: builds the spawn spec for a grid size, and optionally
/// types a startup command once the shell is up.
#[derive(Clone)]
pub struct LocalLaunch {
    pub spec: Arc<dyn Fn(u16, u16) -> nekoterm_core::SpawnSpec + Send + Sync>,
    pub post_input: Option<String>,
    /// Known shell kind for path escaping on drag-and-drop (inferred from `spec.exec` when `None`).
    pub shell_kind: Option<ShellKind>,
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

    fn selecting(&self) -> Option<&SelectGesture> {
        match self {
            ViewLifecycle::Running(s) => Some(&s.selecting),
            ViewLifecycle::Ended(s) => Some(&s.selecting),
            ViewLifecycle::Empty | ViewLifecycle::Failed(_) => None,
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
    /// Active keyboard Vi / Copy Mode state (`Action::CopyMode`).
    copy_mode: Option<nekoterm_term_core::vi_mode::CopyModeState>,
    /// The last link phase told to the host, and whether the note about scrollback was shown.
    link_seen: Option<nekoterm_core::resilient::LinkPhase>,
    told_no_scrollback: bool,
    /// Active Quick-Select hints overlay (`Action::QuickSelect`).
    quick_select: Option<nekoterm_term_core::quick_select::QuickSelectState>,
    /// Per-line arrival timestamp gutter mode (Serial tabs; text/divider hidden on alt-screen
    /// without resizing the grid so primary-grid timestamps/marks/graphics stay intact).
    timestamp_mode: crate::terminal::TimestampMode,
    /// Grid generation and scroll offset captured under `term.lock()` when `quick_select` opened.
    quick_select_stamp: Option<LinkStamp>,
    /// In-band file transfer UI state (`inband_ui`).
    pub(crate) inband: crate::inband_ui::InbandUi,
    pub(crate) focus: FocusHandle,
    theme: Arc<Theme>,
    font: Font,
    font_size: f32,
    /// Ephemeral per-pane zoom offset in points (never persisted to `AppSettings`).
    zoom_delta: f32,
    zoom_pill: Option<String>,
    zoom_pill_task: Option<gpui::Task<()>>,
    pub(crate) settings: TermSettings,
    metrics: Option<Metrics>,
    /// The area the grid is drawn in (window coordinates). Set by paint, and by
    /// the window for tabs that are not shown.
    bounds: Option<Bounds<Pixels>>,
    frame: Frame,
    scrollbar_hover: bool,
    /// Grab offset inside the scrollbar thumb (`ev.position.y - thumb_top`), while dragging.
    scrollbar_drag: Option<f32>,
    scrollbar_recent: bool,
    scrollbar_recent_task: Option<gpui::Task<()>>,
    hovered_link: Option<crate::term_menu::ResolvedLink>,
    /// What `hovered_link` was resolved against (see [`LinkStamp`]). It means something only while
    /// `hovered_link` is `Some`; `update_hovered_link` is the one place that sets a link, and it
    /// sets both. A different stamp now means the link is stale, whether a paint or `on_wake`
    /// notices first.
    hovered_link_stamp: LinkStamp,
    /// Enable clickable `file[:line[:col]]` paths in output (ONLY on plain local shell panes;
    /// never on SSH, Telnet, Serial, containers, discovered hosts, or tmux virtual panes).
    local_file_links: bool,
    last_mouse_pos: Option<Point<Pixels>>,
    last_bell_seq: u64,
    bell_gen: u64,
    bell_at: Option<Instant>,
    bell_task: Option<gpui::Task<()>>,
    last_audible_bell: Option<Instant>,
    last_scroll_offset: usize,
    scroll_sync_pending: bool,
    grid_resize_pending: bool,
    default_title: String,
    pub title: String,
    /// A local shell that Enter can start again after it ended.
    restartable: bool,
    /// Broadcast typing is active on this window, so `on_key_down` reads `tcgetattr` and emits `ViewEvent::Typed`.
    broadcast_active: bool,
    /// Observe mode (read-only pane lock): blocks all input/paste/drop/mouse-report write paths.
    observe: bool,
    /// Rate-limiter for the "Observe mode is on" notice on blocked input.
    last_observe_notice: Option<Instant>,
    /// Prod Shield pre-Enter firewall is active for this pane (either it is a Production pane, or
    /// broadcast typing currently targets a Production receiver).
    prod_firewall: bool,
    /// User-defined case-insensitive command substrings for the Prod Shield firewall.
    prod_custom_rules: Arc<Vec<String>>,
    /// Whether this pane is currently on screen (not on a background tab or behind a zoom).
    visible: bool,
    /// How to start the local shell (default shell when `None`); used again on restart.
    local_launch: Option<LocalLaunch>,
    /// How dropping external OS files onto this pane behaves.
    drop_kind: DropTargetKind,
    /// Shell kind for local path escaping (inferred from `local_launch` when `None`).
    shell_kind: Option<ShellKind>,
    /// True while an external OS file drag (`ExternalPaths`) is hovering over this pane.
    external_drag_hover: crate::term_drop::Hover,
    /// Cached sticky prompt state keyed by `(content_gen, sticky_prompt_enabled)`.
    sticky_cache: Option<(u64, bool, Option<crate::shell_state::StickyPrompt>)>,
    /// Bumped whenever `settings.triggers` changes so cached `RowShape` entries re-shape.
    triggers_gen: u64,
    /// Per-rule + cross-rule rate limiter for `TriggerAlert` notifications.
    trigger_alerts: TriggerRateLimiter,
    /// The OS window whose focus/activation subscriptions are currently registered.
    bound_window: Option<gpui::WindowId>,
    /// Restore keyboard focus to the terminal on the next render after closing Find without `&mut Window`.
    find_restore_focus: bool,
    /// Bounded recent Fleet Diff marks drained on `on_wake` (cap 8) for race-free replay when
    /// fast local shells complete before `Root` finishes opening the round.
    recent_fleet_marks: std::collections::VecDeque<(u64, crate::ui::fleet_diff::FleetMarkEvent)>,
    _subs: Vec<gpui::Subscription>,
}

const TRIGGER_ALERT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(2);
const MAX_TRIGGER_ALERTS_PER_WINDOW: usize = 4;

#[derive(Default)]
struct TriggerRateLimiter {
    last_by_rule: std::collections::HashMap<String, Instant>,
    burst: std::collections::VecDeque<Instant>,
    /// Alerts refused since the last one let through: that one says "+N more".
    suppressed: usize,
}

impl TriggerRateLimiter {
    /// `Some(n)` when the alert may show, `n` being the alerts refused since the last one that
    /// did (shown as "+n more"); `None` when it is refused (and counted).
    fn allow(&mut self, rule_id: &str, now: Instant) -> Option<usize> {
        if self.permits(rule_id, now) {
            Some(std::mem::take(&mut self.suppressed))
        } else {
            self.suppressed += 1;
            None
        }
    }

    fn permits(&mut self, rule_id: &str, now: Instant) -> bool {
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

/// Extracted context for a failed OSC 133 command block (used by "Explain failed command with AI").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedCommandContext {
    pub command: Option<String>,
    pub exit_code: i32,
    pub output: String,
    pub truncated: bool,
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
            font_size: effective_font_size(settings.font_size, 0.0),
            zoom_delta: 0.0,
            zoom_pill: None,
            zoom_pill_task: None,
            settings,
            lifecycle: ViewLifecycle::Empty,
            find: None,
            copy_mode: None,
            quick_select: None,
            timestamp_mode: crate::terminal::TimestampMode::Off,
            quick_select_stamp: None,
            inband: crate::inband_ui::InbandUi::default(),
            focus: cx.focus_handle(),
            theme,
            metrics: None,
            bounds: None,
            frame: Frame::default(),
            scrollbar_hover: false,
            scrollbar_drag: None,
            scrollbar_recent: false,
            scrollbar_recent_task: None,
            hovered_link: None,
            hovered_link_stamp: LinkStamp::default(),
            local_file_links: false,
            last_mouse_pos: None,
            last_bell_seq: 0,
            link_seen: None,
            told_no_scrollback: false,
            bell_gen: 0,
            bell_at: None,
            bell_task: None,
            last_audible_bell: None,
            last_scroll_offset: 0,
            scroll_sync_pending: false,
            grid_resize_pending: false,
            default_title: title.clone(),
            title,
            restartable,
            broadcast_active: false,
            observe: false,
            last_observe_notice: None,
            prod_firewall: false,
            prod_custom_rules: Arc::new(Vec::new()),
            visible: true,
            local_launch: None,
            drop_kind: DropTargetKind::StreamPaste,
            shell_kind: None,
            external_drag_hover: crate::term_drop::Hover::NotOver,
            sticky_cache: None,
            triggers_gen: 0,
            trigger_alerts: TriggerRateLimiter::default(),
            bound_window: None,
            find_restore_focus: false,
            recent_fleet_marks: std::collections::VecDeque::new(),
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
        view.drop_kind = DropTargetKind::LocalShell;
        view.shell_kind = launch.shell_kind;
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

    /// Current terminal grid dimensions `(cols, rows)`, if a terminal is attached.
    pub fn grid_size(&self) -> Option<(u16, u16)> {
        self.lifecycle.terminal().map(Terminal::size)
    }

    /// How many lines above the live bottom the viewport is currently scrolled (`0` at bottom).
    pub fn scrollback_offset(&self) -> usize {
        self.lifecycle
            .terminal()
            .map_or(0, |t| t.term.lock().grid().display_offset())
    }

    /// Has the program sent a shell-integration prompt mark in this session (`shell_hint`)?
    pub fn shell_integration_seen(&self) -> bool {
        self.lifecycle.terminal().is_some_and(|t| {
            t.shared
                .shell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .integration_seen()
        })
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

    /// How many commands the shell has started in this terminal, as its prompt marks say; None
    /// when there is no session. It does not move without shell integration.
    pub fn command_started_seq(&self) -> Option<u64> {
        let s = self.lifecycle.running()?;
        Some(s.terminal.shared.fleet_snapshot_meta().0)
    }

    /// Shell integration says a command is running in this terminal (a command started and no
    /// new prompt followed). False without integration: an unmarked shell looks like an idle one.
    pub fn command_is_running(&self) -> bool {
        let Some(t) = self.lifecycle.terminal() else {
            return false;
        };
        t.shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .prompt_state()
            == crate::close_ask::Prompt::Busy
    }

    /// Closing this local pane needs the "still has a running session" question unless the OS
    /// says the shell is idle (`close_ask`): the shell in its own foreground (on Windows an answer
    /// up to 250 ms old, `win_foreground::CACHE_TTL`; elsewhere read now), no other program it
    /// started, and no command started according to the prompt marks.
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
                known_shell: self
                    .local_launch
                    .as_ref()
                    .is_some_and(|l| crate::close_ask::is_known_shell(&(l.spec)(80, 24).exec)),
            },
            None => LocalLook {
                foreground: Foreground::Unknown,
                prompt: Prompt::Unknown,
                others: crate::close_ask::Others::Unknown,
                known_shell: false,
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

    /// Exit code and duration of the most recently finished OSC 133 command in this terminal.
    pub fn last_finished_command(&self) -> Option<(Option<i32>, Option<std::time::Duration>)> {
        let t = self.lifecycle.terminal()?;
        let st = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.last_finished_command()
    }

    /// Configure how OS file drops (`ExternalPaths`) behave on this terminal view.
    pub fn set_drop_target(&mut self, kind: DropTargetKind) {
        self.drop_kind = kind;
    }

    /// The latest unmodified working directory reported by the terminal program via OSC 7 / 9;9.
    /// Untrusted server text — only used as an editable, user-confirmed suggestion in the SSH
    /// drop-upload dialog, never acted upon silently.
    pub fn reported_cwd(&self) -> Option<String> {
        self.reported_dir().map(|(_, p)| p)
    }

    /// Like [`Self::reported_cwd`], with the host the report named (untrusted too).
    pub fn reported_dir(&self) -> Option<(Option<String>, String)> {
        let s = self.lifecycle.running()?;
        let g = s
            .terminal
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let r = g.cwd.as_ref()?;
        if r.dir.altered {
            return None;
        }
        Some((r.dir.host.clone(), r.dir.path.clone()))
    }

    fn effective_shell_kind(&self) -> ShellKind {
        if let Some(kind) = self.shell_kind {
            return kind;
        }
        if let Some(launch) = &self.local_launch {
            let spec = (launch.spec)(80, 24);
            return crate::drop_escape::infer_shell_kind(&spec.exec);
        }
        ShellKind::Posix
    }

    fn on_external_drop(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if std::mem::take(&mut self.external_drag_hover) != crate::term_drop::Hover::NotOver {
            cx.notify();
        }
        if !crate::ui::focus::terminal_accepts_click(window, cx) {
            return;
        }
        // The user pointed at this pane: the host makes it the active one, as for a click.
        cx.emit(ViewEvent::Pointed);
        if self.observe {
            self.emit_observe_blocked_notice(cx);
            return;
        }
        self.drop_local_paths(paths.paths().to_vec(), cx);
    }

    /// Files dragged out of the app's own Files view (local or server side).
    fn on_files_drop(
        &mut self,
        data: &crate::files::rows::DragData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::term_drop::{self, Outcome};
        if std::mem::take(&mut self.external_drag_hover) != crate::term_drop::Hover::NotOver {
            cx.notify();
        }
        if !crate::ui::focus::terminal_accepts_click(window, cx) {
            return;
        }
        // As for a desktop drop: the keyboard leaves the Files view for this pane.
        cx.emit(ViewEvent::Pointed);
        if self.observe {
            self.emit_observe_blocked_notice(cx);
            return;
        }
        let resolved = data.resolve(cx).clone();
        if resolved.items.is_empty() {
            return;
        }
        match (
            &resolved.from,
            term_drop::outcome(
                matches!(resolved.from, crate::files::drag::Place::Remote(_)),
                self.drop_kind,
            ),
        ) {
            (crate::files::drag::Place::Local(dir), Outcome::AsDesktopDrop) => {
                let paths = term_drop::local_paths(dir, &resolved.items);
                self.drop_local_paths(paths, cx);
            }
            (_, Outcome::OnServerNotice) => {
                cx.emit(ViewEvent::Notice(term_drop::ON_SERVER_NOTICE.into()));
            }
            (crate::files::drag::Place::Remote(dir), Outcome::PasteRemotePaths) => {
                if !self.session_live() || self.inband_blocks_input() || self.tmux_blocks_input() {
                    return;
                }
                if self.input_hidden() {
                    cx.emit(ViewEvent::Notice(
                        "Did not paste dropped path(s) into a password prompt.".into(),
                    ));
                    return;
                }
                match term_drop::remote_paste_text(dir, &resolved.items) {
                    Ok(text) => cx.emit(ViewEvent::RemoteDrop {
                        origin: resolved.origin.clone(),
                        text,
                    }),
                    Err(n) => cx.emit(ViewEvent::Notice(n.into())),
                }
            }
            _ => {}
        }
    }

    /// Dropped local paths (from the desktop or the local file browser).
    fn drop_local_paths(&mut self, dropped: Vec<PathBuf>, cx: &mut Context<Self>) {
        if dropped.is_empty() {
            return;
        }
        if self.observe {
            self.emit_observe_blocked_notice(cx);
            return;
        }
        match self.drop_kind {
            DropTargetKind::SshRemote => {
                if !self.session_live() || self.inband_blocks_input() || self.tmux_blocks_input() {
                    return;
                }
                cx.emit(ViewEvent::ExternalDrop(dropped));
            }
            DropTargetKind::LocalShell | DropTargetKind::StreamPaste => {
                if !self.session_live() {
                    cx.emit(ViewEvent::Notice(
                        "Session is not running; dropped path(s) were not pasted.".into(),
                    ));
                    return;
                }
                if self.inband_blocks_input() || self.tmux_blocks_input() {
                    return;
                }
                if self.input_hidden() {
                    cx.emit(ViewEvent::Notice(
                        "Did not paste dropped path(s) into a password prompt.".into(),
                    ));
                    return;
                }
                let kind = match self.drop_kind {
                    DropTargetKind::LocalShell => self.effective_shell_kind(),
                    DropTargetKind::StreamPaste | DropTargetKind::SshRemote => ShellKind::Posix,
                };
                match crate::drop_escape::format_paths_for_shell(&dropped, kind) {
                    Some(formatted) => {
                        // Dropping onto a pane is spatially targeted to this pane only.
                        cx.emit(ViewEvent::PasteRequested {
                            text: formatted,
                            hidden: false,
                            broadcast: false,
                        });
                    }
                    None => {
                        cx.emit(ViewEvent::Notice(
                            "Could not paste dropped path(s): unsupported characters for this shell."
                                .into(),
                        ));
                    }
                }
            }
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
    pub fn broadcast_flag(&self) -> bool {
        self.broadcast_active
    }

    /// Set by `Root::derive_broadcast_flags` only.
    pub fn set_broadcast_active(&mut self, active: bool) {
        self.broadcast_active = active;
    }

    /// Scroll to the prompt of command `seq` of session `token`. False when that session or the
    /// command is not in this terminal any more.
    pub fn jump_to_command(&mut self, token: u64, seq: u64, cx: &mut Context<Self>) -> bool {
        let line = match &self.lifecycle {
            ViewLifecycle::Running(s) if s.token == token => s
                .terminal
                .shared
                .shell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .prompt_line_for_seq(seq),
            _ => None,
        };
        line.is_some_and(|line| self.jump_to_line(line, cx))
    }

    /// Arm or disarm zero-polling Fleet Diff OSC 133 capture on the live terminal.
    pub fn set_fleet_capture_armed(&mut self, armed: bool) {
        if let Some(s) = self.lifecycle.running() {
            s.terminal.shared.set_fleet_capture_armed(armed);
        }
        if !armed {
            self.recent_fleet_marks.clear();
        }
    }

    /// Snapshot sequence counters and optional command hint right before submitting a broadcast
    /// command. Never reads the grid when input is hidden or alternate screen is active.
    pub fn pre_submit_snapshot(&self, include_command_hint: bool) -> Option<PreSubmitSnapshot> {
        let s = self.lifecycle.running()?;
        let (command_started_seq, orphan_end_seq, integration_seen, command_seen) =
            s.terminal.shared.fleet_snapshot_meta();
        let hidden = self.input_hidden();
        let command_hint =
            if include_command_hint && !hidden && !self.mode().contains(TermMode::ALT_SCREEN) {
                self.current_input_line()
                    .map(|l| crate::ui::fleet_diff::sanitize_command_label(&l))
                    .filter(|l| !l.is_empty())
            } else {
                None
            };
        Some(PreSubmitSnapshot {
            session_token: s.token,
            command_started_seq,
            orphan_end_seq,
            integration_seen,
            command_seen,
            hidden,
            command_hint,
        })
    }

    /// Drain any unread Fleet Diff marks from `Shared` into `recent_fleet_marks` and return all
    /// recently buffered `(session_token, event)` items for idempotent replay on round open.
    pub fn take_replay_fleet_marks(&mut self) -> Vec<(u64, crate::ui::fleet_diff::FleetMarkEvent)> {
        if let Some(s) = self.lifecycle.running() {
            let token = s.token;
            let fresh = s.terminal.shared.take_fleet_marks();
            for ev in fresh {
                while self.recent_fleet_marks.len() >= 8 {
                    self.recent_fleet_marks.pop_front();
                }
                self.recent_fleet_marks.push_back((token, ev));
            }
        }
        self.recent_fleet_marks.iter().cloned().collect()
    }

    /// Whether Observe mode (read-only pane lock) is active.
    pub fn is_observe(&self) -> bool {
        self.observe
    }

    /// Turn Observe mode (read-only pane lock) on or off.
    pub fn set_observe(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.observe != on {
            self.observe = on;
            if !on {
                self.last_observe_notice = None;
            }
            cx.notify();
        }
    }

    pub(crate) fn emit_observe_blocked_notice(&mut self, cx: &mut Context<Self>) {
        const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(2);
        let now = Instant::now();
        if self
            .last_observe_notice
            .is_some_and(|t| now.saturating_duration_since(t) < COOLDOWN)
        {
            return;
        }
        self.last_observe_notice = Some(now);
        cx.emit(ViewEvent::Notice(crate::watch_only::INPUT_BLOCKED.into()));
    }

    /// Set by `Root::sync_prod_firewalls` only.
    pub fn set_prod_firewall(&mut self, active: bool, custom_rules: Arc<Vec<String>>) {
        self.prod_firewall = active;
        self.prod_custom_rules = custom_rules;
    }

    /// Read the current command line on the primary screen for Prod Shield pre-Enter inspection.
    ///
    /// Security invariant: NEVER reads the terminal grid when Observe mode is active, when
    /// `input_hidden()` is true (no-echo / password prompt), or when the alternate screen is active.
    pub fn current_input_line(&self) -> Option<String> {
        self.current_input()
            .map(|r| r.text)
            .filter(|t| !t.trim().is_empty())
    }

    /// [`current_input_line`](Self::current_input_line) with how it was read and every text the
    /// firewall must check (`crate::shell_state::InputRead`). Same security invariant.
    pub fn current_input(&self) -> Option<crate::shell_state::InputRead> {
        if self.observe || self.input_hidden() || self.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }
        let t = self.lifecycle.terminal()?;
        let term = t.term.lock();
        let read = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_input(&term, 4096);
        drop(term);
        read
    }

    /// The firewall's verdict on the command being typed: the text that hit and the hit. Checks
    /// every text of the read, so the join of continued rows never makes it look at less than the
    /// cursor's own line.
    pub fn firewall_hit(
        &self,
        custom_rules: &[String],
    ) -> Option<(String, crate::prod_shield::FirewallHit)> {
        let read = self.current_input();
        // What was typed but is not on the screen yet counts only where the screen was read: never
        // for hidden input or the alternate screen.
        let pending = if read.is_some() && !self.input_echo_off() {
            self.pending_input()
        } else {
            crate::prod_shield::Pending::Settled
        };
        crate::prod_shield::firewall_check(read.as_ref(), &pending, custom_rules)
    }

    /// What was typed on this line that the screen may not show yet.
    fn pending_input(&self) -> crate::prod_shield::Pending {
        self.lifecycle
            .terminal()
            .map_or(crate::prod_shield::Pending::Settled, |t| t.pending_input())
    }

    /// The text already typed on the current line, every way it can be read (the screen, and what
    /// was typed that the screen does not show yet). A paste with a line break runs together with
    /// it. Empty on the alternate screen and for hidden input.
    pub fn typed_prefixes(&self) -> Vec<String> {
        let Some(read) = self.current_input() else {
            return Vec::new();
        };
        let mut out = read.candidates;
        if !self.input_echo_off()
            && let crate::prod_shield::Pending::Text(typed) = self.pending_input()
        {
            out.push(typed);
        }
        out
    }

    /// A full-screen program (the alternate screen) owns the screen: what is typed is not read.
    pub fn on_alt_screen(&self) -> bool {
        self.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Did the last read of the command being typed place it by a prompt mark (true), or did the
    /// firewall have to guess where it starts from the screen (false: no marks, a nested shell
    /// that sends none, a command still running)? Says what THIS read did, not whether marks
    /// were ever seen. Drives the "limited" badge of a Production pane. When nothing can be read
    /// (alternate screen, hidden input) it falls back to whether marks were ever seen.
    pub fn input_marked(&self) -> bool {
        self.current_input()
            .map_or_else(|| self.shell_integration_seen(), |r| r.marked)
    }

    /// Send a submit keystroke that was held by Prod Shield and explicitly confirmed by the user.
    /// Re-verifies liveness, Observe mode, and `input_hidden()` right before writing.
    pub fn send_approved_submit(&mut self, submit: &SubmitKey, cx: &mut Context<Self>) -> bool {
        if !self.session_live()
            || self.inband_blocks_input()
            || self.tmux_blocks_input()
            || self.observe
            || self.input_hidden()
        {
            return false;
        }
        self.send_key(&submit.key, submit.key_char.as_deref(), submit.mods, cx)
    }

    /// Send a submit keystroke immediately after `Root::on_broadcast_submit` verified that no
    /// participating Production receiver had a destructive command on its prompt line.
    pub fn send_checked_broadcast_submit(
        &mut self,
        submit: &SubmitKey,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.session_live()
            || self.inband_blocks_input()
            || self.tmux_blocks_input()
            || self.observe
        {
            return false;
        }
        self.send_key(&submit.key, submit.key_char.as_deref(), submit.mods, cx)
    }

    /// Update whether this pane is visible on screen; flushes missed output notifications once
    /// when becoming visible again.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if !visible {
            self.cancel_quick_select(cx);
        }
        if visible {
            self.sync_scroll_event(cx);
        }
        let dirty = self
            .lifecycle
            .running_mut()
            .is_some_and(|s| std::mem::take(&mut s.hidden_dirty));
        if visible && dirty {
            self.find_follow_output(cx);
            cx.notify();
        }
    }

    /// Enable or disable clickable local `file[:line[:col]]` paths in this terminal view.
    pub fn set_local_file_links(&mut self, allow: bool) {
        self.local_file_links = allow;
    }

    /// PID of the local shell process backing this pane, if any.
    pub fn local_pid(&self) -> Option<u32> {
        self.lifecycle.terminal()?.session.local_pid()
    }

    /// Safe local OSC 7 working directory reported by the shell, as a fallback when OS foreground
    /// lookup is unavailable. Returns `None` if remote, altered, or rejected by `is_safe_local_cwd`.
    pub fn local_reported_cwd(&self) -> Option<std::path::PathBuf> {
        let t = self.lifecycle.terminal()?;
        let sh = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rep = sh.cwd.as_ref()?;
        if rep.dir.host.is_some()
            || rep.dir.altered
            || !nekoterm_store::layouts::is_safe_local_cwd(&rep.dir.path)
        {
            return None;
        }
        Some(std::path::PathBuf::from(&rep.dir.path))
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
            self.sync_scroll_event(cx);
            cx.notify();
        }
        moved
    }

    /// Emit `ViewEvent::ScrollChanged` only when `scrollback_offset()` actually changed.
    pub(super) fn sync_scroll_event(&mut self, cx: &mut Context<Self>) {
        self.scroll_sync_pending = false;
        let offset = self.scrollback_offset();
        if offset != self.last_scroll_offset {
            self.last_scroll_offset = offset;
            cx.emit(ViewEvent::ScrollChanged);
        }
    }

    /// The output of the last command that ended, to the clipboard. `Ok(truncated)` when
    /// something was copied; `Err` says why there was nothing.
    pub fn copy_last_output(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<bool, crate::shell_state::LastOutputMiss> {
        let (text, cut) = self.last_command_output_checked()?;
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        Ok(cut)
    }

    /// [`last_command_output`](Self::last_command_output) with the reason when there is none.
    pub fn last_command_output_checked(
        &self,
    ) -> Result<(String, bool), crate::shell_state::LastOutputMiss> {
        let t = self
            .lifecycle
            .terminal()
            .ok_or(crate::shell_state::LastOutputMiss::NoTerminal)?;
        let term = t.term.lock();
        let found = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_output_checked(&term);
        drop(term);
        found
    }

    /// Read the last finished command's output (if shell integration captured it) without touching
    /// the clipboard.
    pub fn last_command_output(&self) -> Option<(String, bool)> {
        self.last_command_output_checked().ok()
    }

    /// Exit code reported by OSC 133 for the most recently finished command in this pane, if any.
    pub fn last_command_exit_code(&self) -> Option<i32> {
        let t = self.lifecycle.terminal()?;
        let shell = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        shell
            .marks
            .records()
            .iter()
            .rev()
            .find(|r| r.finished())
            .and_then(|r| r.exit)
    }

    /// Read the last finished command's OSC 133 output and exit code for the live MCP bridge.
    ///
    /// Returns `(has_mark, exit_code, text, truncated)`.
    pub fn last_command_for_mcp(
        &self,
        max_bytes: usize,
        raw_ansi: bool,
    ) -> (bool, Option<i32>, String, bool) {
        if self.input_hidden() {
            return (false, None, String::new(), false);
        }
        let Some(t) = self.lifecycle.terminal() else {
            return (false, None, String::new(), false);
        };
        let term = t.term.lock();
        let mut shell = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        last_command_from_term(&term, &mut shell, max_bytes, raw_ansi)
    }

    /// Read up to `max_lines` trailing scrollback + visible screen lines (capped to `max_bytes` on
    /// a UTF-8 boundary) for the live MCP bridge.
    ///
    /// Returns `(text, truncated, lines_returned)`.
    pub fn read_bounded_output(
        &self,
        max_lines: usize,
        max_bytes: usize,
        raw_ansi: bool,
    ) -> (String, bool, usize) {
        if self.input_hidden() || max_lines == 0 || max_bytes == 0 {
            return (String::new(), false, 0);
        }
        let Some(t) = self.lifecycle.terminal() else {
            return (String::new(), false, 0);
        };
        let term = t.term.lock();
        read_bounded_grid_output(&term, max_lines, max_bytes, raw_ansi)
    }

    /// Read the visible screen rows (bounded to `max_bytes`) for opt-in AI context sharing; the
    /// flag says the start was cut to fit. Returns empty when no terminal exists or input is
    /// hidden (password prompt).
    pub fn visible_context_text(&self, max_bytes: usize) -> (String, bool) {
        if self.input_hidden() {
            return (String::new(), false);
        }
        let Some(t) = self.lifecycle.terminal() else {
            return (String::new(), false);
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
            (joined, false)
        } else {
            let mut start = joined.len() - max_bytes;
            while !joined.is_char_boundary(start) && start < joined.len() {
                start += 1;
            }
            (joined[start..].to_string(), true)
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
            self.sync_scroll_event(cx);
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

    /// Everything the pane shows and has scrolled, as the emulator joins it (`output::raw_text`).
    /// Only this copy happens under the terminal lock; the caller runs `output::tidy` on it away
    /// from the UI thread.
    pub fn output_raw(&self) -> Option<String> {
        let t = self.lifecycle.terminal()?;
        let term = t.term.lock();
        Some(nekoterm_term_core::output::raw_text(&term))
    }

    /// Drop this pane's scrollback (the screen stays). What the find bar had found is dropped
    /// with it; `None` when there is no terminal yet.
    pub fn clear_scrollback(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<nekoterm_term_core::output::Cleared> {
        let t = self.lifecycle.terminal()?;
        let out = {
            let mut term = t.term.lock();
            t.shared.clear_scrollback(&mut term)
        };
        if matches!(out, nekoterm_term_core::output::Cleared::Lines(_)) {
            self.sticky_cache = None;
            self.hovered_link = None;
            let mut mode_changed = false;
            if let Some(cm) = self.copy_mode.as_mut() {
                let prev_badge = cm.badge();
                cm.saved_display_offset = 0;
                cm.search_prompt = None;
                let mut term = t.term.lock();
                term.vi_mode_cursor.point =
                    nekoterm_term_core::vi_mode::clamp_point(&term, term.vi_mode_cursor.point);
                if cm.visual.is_some() && term.selection.is_none() {
                    cm.visual = None;
                }
                t.shared.sync_term_state(&term, false);
                t.shared.bump_selection(&term);
                mode_changed = cm.badge() != prev_badge;
            }
            self.cancel_quick_select(cx);
            if let Some(f) = self.find.as_mut() {
                f.finder.clear_matches();
            }
            self.find_mark_stale();
            self.sync_scroll_event(cx);
            if mode_changed {
                cx.emit(ViewEvent::ModeChanged);
            }
            cx.notify();
        }
        Some(out)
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

    /// Extract command, exit code, and bounded output for a failed OSC 133 command block.
    /// Returns `None` when input is hidden (password prompt) or the block did not fail.
    pub fn block_failure_info(
        &self,
        prompt_line: LineId,
        max_bytes: usize,
    ) -> Option<FailedCommandContext> {
        if self.input_hidden() {
            return None;
        }
        let t = self.lifecycle.terminal()?;
        let term = t.term.lock();
        let mut shell = t
            .shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (command, exit_code, start, end) = shell.block_failure_at_prompt(&term, prompt_line)?;
        let (raw_output, cut) = shell
            .block_output_text(&term, start, end)
            .unwrap_or_default();
        drop(shell);
        drop(term);
        let (output, capped) = if raw_output.len() > max_bytes {
            let mut slice_start = raw_output.len() - max_bytes;
            while slice_start < raw_output.len() && !raw_output.is_char_boundary(slice_start) {
                slice_start += 1;
            }
            (raw_output[slice_start..].to_string(), true)
        } else {
            (raw_output, false)
        };
        Some(FailedCommandContext {
            command,
            exit_code,
            output,
            truncated: cut || capped,
        })
    }

    fn block_at_pos(&self, pos: Point<Pixels>) -> Option<(LineId, bool)> {
        let (l, t) = (self.layout()?, self.lifecycle.terminal()?);
        let (_, row, _) = l.cell_at(pos);
        let line_id = self.frame.snap.first_stable_row.saturating_add(row as i64);
        let term = t.term.lock();
        t.shared
            .shell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .block_info_at_line(&term, line_id)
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
        let detect = self.settings.inband_transfers;
        let tmux_mode = self.settings.tmux_cc_mode;
        match &self.local_launch {
            Some(l) => {
                let c = LocalSession::spawn_spec_with((l.spec)(cols, rows), detect, tmux_mode)?;
                if let Some(p) = &l.post_input {
                    c.session.write(p.as_bytes());
                }
                Ok(c)
            }
            None => LocalSession::spawn_with(cols, rows, detect, tmux_mode),
        }
    }

    /// Return the attached `tmux -CC` stream adapter control handle, if any.
    pub fn tmux_control(&self) -> Option<crate::tmux_ui::TmuxAdapterControl> {
        self.lifecycle.terminal().and_then(|t| t.session.tmux())
    }

    /// True while `tmux -CC` control mode owns this terminal's byte stream (waiting for user
    /// confirmation in `Ask` mode or attached). Blocks direct user typing, IME, paste, mouse,
    /// drag-drop, and manual in-band transfers so raw input never corrupts control-mode stdin.
    pub fn tmux_blocks_input(&self) -> bool {
        self.tmux_control().is_some_and(|t| t.is_active())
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

    /// Effective font size currently used by this pane (base size plus ephemeral zoom delta).
    pub fn effective_font_size(&self) -> f32 {
        effective_font_size(self.settings.font_size, self.zoom_delta)
    }

    /// Ephemeral per-pane zoom delta in points (0.0 when unzoomed).
    #[cfg(all(test, not(windows)))]
    pub fn zoom_delta(&self) -> f32 {
        self.zoom_delta
    }

    /// Change this pane's ephemeral font zoom (`Ctrl+` / `Ctrl-` / `Ctrl+0`) without mutating
    /// global or profile `AppSettings`.
    pub fn zoom(
        &mut self,
        change: crate::actions::FontChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::actions::FontChange;
        let base = crate::appearance::clamp_font_size(self.settings.font_size);
        let (target, new_delta) = match change {
            FontChange::Increase => {
                let next = crate::appearance::step_font_size(self.effective_font_size(), 1.0);
                let delta = if (next - base).abs() < 0.01 {
                    0.0
                } else {
                    next - base
                };
                (next, delta)
            }
            FontChange::Decrease => {
                let next = crate::appearance::step_font_size(self.effective_font_size(), -1.0);
                let delta = if (next - base).abs() < 0.01 {
                    0.0
                } else {
                    next - base
                };
                (next, delta)
            }
            FontChange::Reset => (base, 0.0),
        };
        if (target - self.font_size).abs() > 0.001 || (new_delta - self.zoom_delta).abs() > 0.001 {
            self.zoom_delta = new_delta;
            self.font_size = target;
            self.metrics = None;
            self.ensure_metrics(window);
            if self.apply_size() {
                self.cancel_quick_select(cx);
                if self.reconcile_copy_mode_visual_flag() {
                    cx.emit(ViewEvent::ModeChanged);
                }
                self.sync_scroll_event(cx);
                self.grid_resize_pending = false;
                cx.emit(ViewEvent::GridResized);
            }
            self.reset_frame(Some(window));
            self.hovered_link = None;
        }
        let pill = if new_delta == 0.0 {
            format!("{target:.0} px (default)")
        } else {
            format!("{target:.0} px")
        };
        self.zoom_pill = Some(pill);
        self.zoom_pill_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ZOOM_PILL_DURATION).await;
            let _ = this.update(cx, |v, cx| {
                v.zoom_pill = None;
                v.zoom_pill_task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Change font, size, theme, scrollback, cursor and copy-on-select of a running view.
    pub fn apply(
        &mut self,
        settings: &TermSettings,
        theme: Arc<Theme>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_base = crate::appearance::clamp_font_size(settings.font_size);
        let new_effective = effective_font_size(new_base, self.zoom_delta);
        self.zoom_delta = new_effective - new_base;
        let font_changed = settings.font != self.font
            || (new_effective - self.font_size).abs() > 0.001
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
        let inband_changed = settings.inband_transfers != self.settings.inband_transfers;
        let tmux_changed = settings.tmux_cc_mode != self.settings.tmux_cc_mode;
        self.font = settings.font.clone();
        self.font_size = new_effective;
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
        if inband_changed {
            self.sync_inband_detection(settings.inband_transfers);
            if !settings.inband_transfers
                && let Some(id) = self.inband.state.decline_offer()
            {
                let had_field_focus = self.inband_field_has_focus(window, cx);
                self.inband.path_entry = None;
                self.inband.cancel_picker();
                if had_field_focus {
                    window.focus(&self.focus);
                }
                if let Some(ctl) = self.inband_control() {
                    ctl.decline(id, false);
                }
            }
        }
        if tmux_changed && let Some(ctl) = self.tmux_control() {
            ctl.set_mode(settings.tmux_cc_mode);
        }
        if theme_changed {
            self.theme = theme.clone();
            if let Some(t) = self.lifecycle.terminal() {
                t.set_theme(theme);
            }
        }
        if emu_changed && let Some(t) = self.lifecycle.terminal() {
            t.set_options(settings.emu());
            self.find_mark_stale();
            self.sync_scroll_event(cx);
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
            if self.apply_size() {
                self.cancel_quick_select(cx);
                if self.reconcile_copy_mode_visual_flag() {
                    cx.emit(ViewEvent::ModeChanged);
                }
                self.sync_scroll_event(cx);
                self.grid_resize_pending = false;
                cx.emit(ViewEvent::GridResized);
            }
            self.hovered_link = None;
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
    /// return. Also schedules off-thread scrollback compaction for this terminal.
    pub fn evict_cached_shapes(&mut self, cx: &mut Context<Self>) {
        use std::sync::atomic::Ordering;

        self.frame.shapes.clear();
        self.frame.duration_pills.clear();
        if let Some(t) = self.lifecycle.terminal() {
            if t.shared.compacting.swap(true, Ordering::AcqRel) {
                return;
            }
            let term = t.term.clone();
            let shared = t.shared.clone();
            cx.background_executor()
                .spawn(async move {
                    struct ResetOnDrop(Arc<crate::terminal::Shared>);
                    impl Drop for ResetOnDrop {
                        fn drop(&mut self) {
                            self.0.compacting.store(false, Ordering::Release);
                        }
                    }
                    let _reset = ResetOnDrop(shared);
                    let freed = crate::terminal::compact_scrollback_term(&term);
                    if freed >= crate::terminal::COMPACT_TRIM_THRESHOLD_BYTES {
                        crate::alloc_tuning::trim();
                    }
                })
                .detach();
        }
    }

    fn blink_enabled_now(&self) -> bool {
        if self.copy_mode.is_some() {
            return false;
        }
        let emu = self.frame.snap.cursor.is_some_and(|c| c.blinking);
        cursor_blinking(self.settings.cursor_blink, emu)
    }

    /// Start or stop the blink timer to match [`blink_wanted`]. Called on focus and window
    /// activation changes, on settings changes and after every paint (which knows whether
    /// the cursor is visible).
    fn sync_blink(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wanted = blink_wanted(
            self.blink_enabled_now(),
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
                            v.blink_enabled_now(),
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
                self.last_bell_seq = shared.bell_seq.load(std::sync::atomic::Ordering::SeqCst);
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
                self.recent_fleet_marks.clear();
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
                self.sync_inband_detection(self.settings.inband_transfers);
                if let Some(ctl) = self.tmux_control() {
                    ctl.set_mode(self.settings.tmux_cc_mode);
                }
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
            s.terminal.note_input(data);
        }
    }

    /// Enable arrival timestamp recording on the backing `Terminal::Shared` (used on Serial tabs
    /// so toggling Off -> WallClock -> Delta works retroactively with zero overhead elsewhere).
    pub fn enable_line_timestamps(&self) {
        if let Some(t) = self.lifecycle.terminal() {
            t.shared
                .track_line_timestamps
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn set_timestamp_mode(
        &mut self,
        mode: crate::terminal::TimestampMode,
        cx: &mut Context<Self>,
    ) {
        if self.timestamp_mode == mode {
            return;
        }
        self.timestamp_mode = mode;
        if mode != crate::terminal::TimestampMode::Off {
            self.enable_line_timestamps();
        }
        // Force a fresh snapshot so the gutter timestamps populate immediately even without new output.
        self.frame.snap_gen = 0;
        if self.apply_size() {
            cx.emit(ViewEvent::GridResized);
        }
        cx.notify();
    }

    /// The grid layout, derived from the current bounds and metrics.
    ///
    /// Note: `left_gutter_px` depends solely on `timestamp_mode` (not alt-screen) so entering or
    /// leaving an alternate-screen program never resizes `Term` cols or wipes primary-grid
    /// timestamps, marks, or graphics; `paint_grid` simply hides the gutter text on alt-screen.
    pub fn layout(&self) -> Option<GridLayout> {
        let bounds = self.bounds?;
        let m = self.metrics?;
        let gutter = if self.timestamp_mode != crate::terminal::TimestampMode::Off {
            // Fits `12:34:56.789` (12 chars) + right margin + 1px divider.
            f32::from(m.cw) * 13.5
        } else {
            0.0
        };
        Some(GridLayout::compute_with_gutter(bounds, m, gutter))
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
        if self.apply_size() {
            self.scroll_sync_pending = true;
            self.grid_resize_pending = true;
        }
    }

    fn set_bounds_cx(&mut self, bounds: Bounds<Pixels>, window: &Window, cx: &mut Context<Self>) {
        self.ensure_metrics(window);
        self.bounds = Some(bounds);
        let resized = self.apply_size();
        let cancelled_qs = resized && self.quick_select.take().is_some();
        if cancelled_qs {
            self.quick_select_stamp = None;
        }
        let reconciled_cm = self.reconcile_copy_mode_visual_flag();
        let need_scroll = resized || self.scroll_sync_pending;
        let need_grid = resized || self.grid_resize_pending;
        if need_scroll {
            self.scroll_sync_pending = false;
        }
        if need_grid {
            self.grid_resize_pending = false;
        }
        if need_scroll || need_grid || cancelled_qs || reconciled_cm {
            // `set_bounds_cx` runs inside `DrawPhase::Prepaint`, where synchronous `cx.notify()`
            // is suppressed by GPUI's window invalidator (`draw_phase != DrawPhase::None`); defer
            // emission until after the current frame so `StatusBarView` schedules a redraw.
            let weak = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = weak.update(cx, |this, cx| {
                    if need_scroll {
                        this.sync_scroll_event(cx);
                    }
                    if need_grid {
                        cx.emit(ViewEvent::GridResized);
                    }
                    if cancelled_qs || reconciled_cm {
                        cx.emit(ViewEvent::ModeChanged);
                        cx.notify();
                    }
                });
            });
        }
    }

    /// Resize to a content area of `size` (the window less the tab bar) without waiting for a paint.
    pub fn set_viewport(&mut self, size: Size<Pixels>, window: &Window) {
        let origin = self.bounds.map_or(point(px(0.0), px(0.0)), |b| b.origin);
        self.set_bounds(Bounds::new(origin, size), window);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn bound_window_for_test(&self) -> Option<gpui::WindowId> {
        self.bound_window
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn find_open_for_test(&self) -> bool {
        self.find.is_some()
    }

    fn apply_size(&mut self) -> bool {
        let Some(l) = self.layout() else {
            return false;
        };
        let mut resized = false;
        if let Some(t) = self.lifecycle.terminal_mut() {
            let before = t.size();
            t.resize(l.cols as u16, l.rows as u16);
            resized = t.size() != before;
        }
        // Lines were reflowed: the matches and hovered link have new places.
        if resized {
            self.find_mark_stale();
            self.hovered_link = None;
        }
        resized
    }

    fn on_wake(&mut self, cx: &mut Context<Self>) {
        // A wake-up can be late: for output the link was already resolved against. Only a grid
        // or viewport changed after the link was resolved makes it stale.
        if self.hovered_link_is_stale() {
            self.hovered_link = None;
        }
        if self.quick_select.is_some() && self.quick_select_is_stale() {
            self.cancel_quick_select(cx);
        }
        if self.reconcile_copy_mode_visual_flag() {
            cx.emit(ViewEvent::ModeChanged);
            cx.notify();
        }
        use std::sync::atomic::Ordering::SeqCst;
        let (
            title_changed,
            output,
            bell,
            bell_seq,
            shell_check,
            shell_status_changed,
            fresh_notices,
            fresh_alerts,
            fresh_clipboard,
            fresh_notifs,
            inband_items,
            tmux_items,
            fresh_fleet_marks,
            fresh_flight_marks,
            fleet_token,
            exited,
            stream_dirty,
            link_phase,
        ) = {
            let Some(s) = self.lifecycle.running_mut() else {
                return;
            };
            let t = &s.terminal;
            let fleet_token = s.token;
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
            let bell_seq = t.shared.bell_seq.load(SeqCst);
            let shell_check = t.shared.shell_dirty.load(SeqCst) || t.session.local_pid().is_some();
            let shell_status_changed = t.shared.shell_status_dirty.swap(false, SeqCst);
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
            let inband_items: Vec<_> = t
                .shared
                .inband_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
                .collect();
            let tmux_items: Vec<_> = t
                .shared
                .tmux_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
                .collect();
            let fresh_fleet_marks = t.shared.take_fleet_marks();
            let fresh_flight_marks = t.shared.take_flight_marks();
            (
                title_changed,
                output,
                bell,
                bell_seq,
                shell_check,
                shell_status_changed,
                fresh_notices,
                fresh_alerts,
                fresh_clipboard,
                fresh_notifs,
                inband_items,
                tmux_items,
                fresh_fleet_marks,
                fresh_flight_marks,
                fleet_token,
                exited,
                stream_dirty,
                t.shared
                    .stream
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .link_phase
                    .clone(),
            )
        };
        // Before an end is told: the host learns first that the server had answered.
        if link_phase != self.link_seen
            && let Some(p) = &link_phase
        {
            self.link_seen = link_phase.clone();
            cx.emit(ViewEvent::Link(p.clone()));
        }
        if !fresh_alerts.is_empty() {
            let now = Instant::now();
            for alert in fresh_alerts {
                if let Some(more) = self.trigger_alerts.allow(&alert.rule_id, now) {
                    cx.emit(ViewEvent::TriggerAlert(alert.rule_name, more));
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
        if shell_status_changed {
            cx.emit(ViewEvent::ModeChanged);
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
            cx.emit(ViewEvent::ClipboardWrite(text));
        }
        // Writes the program made that were dropped (too large, or too fast): one notice for a
        // flood, never the text itself. Read in every mode so an Off period leaves nothing to say later.
        if let Some(d) = self
            .lifecycle
            .terminal()
            .and_then(|t| t.shared.take_clipboard_dropped())
            && self.settings.osc52 == crate::osc52::Osc52Mode::Write
        {
            cx.emit(ViewEvent::ClipboardDropped(d.text()));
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
        for item in inband_items {
            match item {
                crate::terminal::SharedInband::Msg(msg) => self.handle_inband_msg(msg, cx),
                crate::terminal::SharedInband::Ask(req) => self.handle_inband_ask(req, cx),
            }
        }
        // Drain `tmux -CC` events BEFORE `if exited` so `%exit` or final wire bytes are never dropped.
        for msg in tmux_items {
            cx.emit(ViewEvent::Tmux(msg));
        }
        // If an in-band transfer/offer or tmux control mode just became active, dismiss any open
        // Copy Mode or Quick-Select overlay so it cannot be trapped behind the input gate.
        if self.inband_blocks_input() || self.tmux_blocks_input() {
            self.exit_copy_mode(false, cx);
            self.cancel_quick_select(cx);
        }
        // Drain Fleet Diff marks BEFORE `if exited` so a final command output arriving right
        // before process exit is never dropped.
        for event in fresh_fleet_marks {
            while self.recent_fleet_marks.len() >= 8 {
                self.recent_fleet_marks.pop_front();
            }
            self.recent_fleet_marks
                .push_back((fleet_token, event.clone()));
            cx.emit(ViewEvent::FleetMark {
                session_token: fleet_token,
                event,
            });
        }
        for mark in fresh_flight_marks {
            cx.emit(ViewEvent::FlightMark {
                session_token: fleet_token,
                mark,
            });
        }
        if exited {
            // Transition Running -> Ended once: drops live timers, wake task, IME preedit, and
            // mouse-reporting state automatically while preserving the terminal buffer for copy.
            if let ViewLifecycle::Running(s) =
                std::mem::replace(&mut self.lifecycle, ViewLifecycle::Empty)
            {
                s.terminal.shared.close_inband();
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
                self.on_inband_session_ended(cx);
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
            self.sync_scroll_event(cx);
            cx.notify();
        } else if self.scroll_sync_pending {
            self.sync_scroll_event(cx);
        }
        if bell_seq != self.last_bell_seq {
            self.last_bell_seq = bell_seq;
            self.on_bell(cx);
        }
    }

    fn on_bell(&mut self, cx: &mut Context<Self>) {
        match crate::bell::effect(self.settings.bell, crate::bell::HAS_SOUND) {
            crate::bell::Effect::None => {}
            crate::bell::Effect::Flash => {
                self.bell_gen = self.bell_gen.wrapping_add(1);
                let bell_gen = self.bell_gen;
                self.bell_at = Some(Instant::now());
                self.bell_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(BELL_FLASH_DURATION).await;
                    let _ = this.update(cx, |v, cx| {
                        if v.bell_gen == bell_gen {
                            v.bell_at = None;
                            v.bell_task = None;
                            cx.notify();
                        }
                    });
                }));
            }
            crate::bell::Effect::Sound => {
                let now = Instant::now();
                let due = self
                    .last_audible_bell
                    .is_none_or(|prev| now.duration_since(prev) >= BELL_FLASH_DURATION);
                if due {
                    self.last_audible_bell = Some(now);
                    crate::bell::ring();
                }
            }
        }
        cx.emit(ViewEvent::Bell);
    }

    /// Start the shell again in this tab (local tabs whose shell ended).
    pub(crate) fn restart(&mut self, cx: &mut Context<Self>) {
        if !self.restartable {
            return;
        }
        if let Some(t) = self.lifecycle.terminal() {
            t.shared.close_inband();
        }
        let _ = self.cancel_inband_for_close(cx);
        self.inband.reset_for_restart();
        let (cols, rows) = self.lifecycle.terminal().map_or((80, 24), Terminal::size);
        // Dropping the old lifecycle clears every per-session field (wake/blink/shell-flush
        // tasks, selection/mouse/scroll/IME state) by construction.
        self.lifecycle = ViewLifecycle::Empty;
        let had_mode = self.copy_mode.take().is_some() | self.quick_select.take().is_some();
        self.quick_select_stamp = None;
        self.reset_frame(None);
        self.sticky_cache = None;
        self.scrollbar_drag = None;
        self.scrollbar_hover = false;
        self.scrollbar_recent = false;
        self.scrollbar_recent_task = None;
        self.hovered_link = None;
        self.external_drag_hover = crate::term_drop::Hover::NotOver;
        self.bell_gen = self.bell_gen.wrapping_add(1);
        self.bell_at = None;
        self.bell_task = None;
        self.title = self.default_title.clone();
        let theme = self.theme.clone();
        let started = match self.spawn_local(cols, rows) {
            Ok(c) => self.start_term(c, cols, rows, theme, None),
            Err(e) => Err(e),
        };
        let up = started.is_ok();
        self.install(started, cx);
        if up {
            cx.emit(ViewEvent::Restarted);
        }
        // A new shell: what the bar found belongs to the old one.
        if let Some(f) = self.find.as_mut() {
            f.finder.clear_matches();
        }
        self.find_mark_stale();
        self.sync_scroll_event(cx);
        if had_mode {
            cx.emit(ViewEvent::ModeChanged);
        }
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

    /// The mode every reader in the view uses (`effective_mode`): the terminal's own while the
    /// session runs, without the dead program's mouse and alt-screen bits once it has ended.
    fn mode(&self) -> TermMode {
        let ended = self.lifecycle.is_ended();
        self.lifecycle
            .terminal()
            .map_or(TermMode::NONE, |t| effective_mode(Terminal::mode(t), ended))
    }

    fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let mut term = t.term.lock();
        if term.grid().display_offset() != 0 {
            term.scroll_display(Scroll::Bottom);
            t.shared.bump_scroll(&term);
            drop(term);
            self.sync_scroll_event(cx);
            cx.notify();
        }
    }

    /// Text the user committed (IME, dead keys): to the shell, like typing it.
    fn commit_text(&mut self, text: &str, window: &Window, cx: &mut Context<Self>) {
        if text.is_empty()
            || !self.session_live()
            || self.copy_mode.is_some()
            || self.quick_select.is_some()
            || self.inband_blocks_input()
            || self.tmux_blocks_input()
            || !crate::ui::focus::terminal_accepts_input(window, cx)
        {
            return;
        }
        if self.observe {
            self.emit_observe_blocked_notice(cx);
            return;
        }
        // Text that ends a line (dictation saying "new line", an on-screen keyboard) would run a
        // command that no Enter key ever submitted: it takes the paste's road, where Prod Shield
        // reads every line before anything is sent.
        if crate::prod_shield::commit_needs_check(self.prod_firewall, self.input_hidden(), text) {
            cx.emit(ViewEvent::PasteRequested {
                text: text.to_string(),
                hidden: false,
                broadcast: true,
            });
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
        let mut scrolled = false;
        if term.grid().display_offset() != 0 {
            term.scroll_display(Scroll::Bottom);
            t.shared.bump_scroll(&term);
            scrolled = true;
            changed = true;
        }
        if term.selection.take().is_some() {
            t.shared.bump_selection(&term);
            changed = true;
        }
        drop(term);
        if scrolled {
            self.sync_scroll_event(cx);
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
        if self.observe
            || !self.session_live()
            || self.inband_blocks_batch()
            || self.tmux_blocks_input()
        {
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
        if self.observe
            || !self.session_live()
            || self.inband_blocks_input()
            || self.tmux_blocks_input()
        {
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
        if self.observe
            || !self.session_live()
            || self.inband_blocks_batch()
            || self.tmux_blocks_input()
        {
            return;
        }
        self.paste_text(&quick_text_bytes(text), cx);
        if enter {
            self.send_key("enter", None, Mods::default(), cx);
        }
    }

    /// Safe input injection path for the live MCP bridge (`send_to_pane`).
    ///
    /// Enforces Observe mode, attached tmux control-mode gateway blocking, ended-session refusal,
    /// hidden-input (password prompt) refusal, and in-band transfer locks without bypassing any
    /// terminal guard. Sends normalized text via this pane's bracketed-paste mode, then Enter when
    /// requested.
    pub fn mcp_send_input(
        &mut self,
        text: &str,
        press_enter: bool,
        cx: &mut Context<Self>,
    ) -> Result<usize, nekoterm_ipc::mcp_bridge::BridgeError> {
        use nekoterm_ipc::mcp_bridge::{BridgeError, BridgeErrorCode};

        if self.observe {
            return Err(BridgeError::new(
                BridgeErrorCode::ObserveMode,
                "Target session is in Observe mode (read-only).",
            ));
        }
        if self.tmux_blocks_input() {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidTarget,
                "Pane is hosting an attached tmux control-mode gateway.",
            ));
        }
        if !self.session_live() {
            return Err(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "Target pane session has ended.",
            ));
        }
        if self.input_hidden() {
            return Err(BridgeError::new(
                BridgeErrorCode::HiddenInput,
                "Refusing input while pane is showing a password or hidden-input prompt.",
            ));
        }
        if self.inband_blocks_input() || self.inband_blocks_batch() {
            return Err(BridgeError::new(
                BridgeErrorCode::Busy,
                "Target pane is busy with an in-band file transfer.",
            ));
        }
        let normalized = nekoterm_core::mcp::normalize_mcp_pane_input(text, press_enter)
            .map_err(|why| BridgeError::new(BridgeErrorCode::InvalidParams, why))?;
        let mut bytes_sent = 0usize;
        if !normalized.is_empty() {
            if !self.paste_text(&normalized, cx) {
                return Err(BridgeError::new(
                    BridgeErrorCode::NotConnected,
                    "Target pane could not accept input.",
                ));
            }
            bytes_sent = bytes_sent.saturating_add(normalized.len());
        }
        if press_enter {
            self.send_key("enter", None, Mods::default(), cx);
            bytes_sent = bytes_sent.saturating_add(1);
        }
        Ok(bytes_sent)
    }

    /// Short uppercase badge for the status bar while Copy Mode or Quick-Select is active.
    pub fn mode_badge(&self) -> Option<&'static str> {
        if self.quick_select.is_some() {
            Some("HINTS")
        } else {
            self.copy_mode.as_ref().map(|c| c.badge())
        }
    }

    /// Toggle keyboard Vi / Copy Mode on or off (`Action::CopyMode`).
    pub fn toggle_copy_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.copy_mode.is_some() {
            self.exit_copy_mode(true, cx);
        } else {
            self.enter_copy_mode(window, cx);
        }
    }

    /// Enter keyboard Vi / Copy Mode on this terminal view (works on ended and observe panes).
    pub fn enter_copy_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inband_blocks_input() || self.tmux_blocks_input() {
            return;
        }
        if self.copy_mode.is_some() {
            window.focus(&self.focus);
            cx.notify();
            return;
        }
        if self.lifecycle.terminal().is_none() {
            return;
        }
        self.close_find(window, cx);
        self.cancel_quick_select(cx);
        if let Some(s) = self.lifecycle.running_mut() {
            s.marked = None;
            s.reported = None;
        }
        self.hovered_link = None;
        window.focus(&self.focus);
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let state = {
            let mut term = t.term.lock();
            let state = nekoterm_term_core::vi_mode::CopyModeState::enter(&mut term);
            t.shared.sync_term_state(&term, false);
            t.shared.bump_selection(&term);
            state
        };
        self.copy_mode = Some(state);
        self.sync_scroll_event(cx);
        self.sync_blink(window, cx);
        cx.emit(ViewEvent::ModeChanged);
        cx.notify();
    }

    /// Exit keyboard Vi / Copy Mode, optionally restoring the pre-entry scroll offset.
    pub fn exit_copy_mode(&mut self, restore_scroll: bool, cx: &mut Context<Self>) {
        let Some(state) = self.copy_mode.take() else {
            return;
        };
        if let Some(t) = self.lifecycle.terminal() {
            let mut term = t.term.lock();
            state.exit(&mut term, restore_scroll);
            t.shared.sync_term_state(&term, false);
            t.shared.bump_selection(&term);
        }
        self.sync_scroll_event(cx);
        cx.emit(ViewEvent::ModeChanged);
        cx.notify();
    }

    /// Toggle Quick-Select Hints Overlay on or off (`Action::QuickSelect`).
    pub fn toggle_quick_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quick_select.is_some() {
            self.cancel_quick_select(cx);
        } else {
            self.enter_quick_select(window, cx);
        }
    }

    /// Scan the visible viewport and open the Quick-Select Hints Overlay.
    pub fn enter_quick_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inband_blocks_input() || self.tmux_blocks_input() {
            return;
        }
        if self.lifecycle.terminal().is_none() {
            return;
        }
        self.close_find(window, cx);
        self.exit_copy_mode(false, cx);
        if let Some(s) = self.lifecycle.running_mut() {
            s.marked = None;
            s.reported = None;
        }
        self.hovered_link = None;
        window.focus(&self.focus);
        let (rows, stamp) = {
            let Some(t) = self.lifecycle.terminal() else {
                return;
            };
            let term = t.term.lock();
            let grid = term.grid();
            let screen_lines = term.screen_lines();
            let grid_cols = grid.columns();
            let display_offset = grid.display_offset();
            let stamp = LinkStamp {
                grid_gen: t.shared.grid_gen.load(std::sync::atomic::Ordering::Acquire),
                display_offset,
            };
            let offset = display_offset as i32;
            let mut out = Vec::with_capacity(screen_lines);
            for r in 0..screen_lines {
                let line = alacritty_terminal::index::Line(r as i32 - offset);
                out.push(grid_link_row(&grid[line], grid_cols));
            }
            (out, stamp)
        };
        let hints = nekoterm_term_core::quick_select::scan_viewport(&rows);
        if hints.is_empty() {
            cx.emit(ViewEvent::Notice("No selectable items on screen.".into()));
            return;
        }
        self.quick_select = Some(nekoterm_term_core::quick_select::QuickSelectState::new(
            hints,
        ));
        self.quick_select_stamp = Some(stamp);
        cx.emit(ViewEvent::ModeChanged);
        cx.notify();
    }

    /// Close the Quick-Select overlay if open.
    pub fn cancel_quick_select(&mut self, cx: &mut Context<Self>) {
        self.quick_select_stamp = None;
        if self.quick_select.take().is_some() {
            cx.emit(ViewEvent::ModeChanged);
            cx.notify();
        }
    }

    /// True if the grid or scroll offset mutated since Quick-Select scanned the viewport.
    fn quick_select_is_stale(&self) -> bool {
        let Some(stamp) = self.quick_select_stamp else {
            return false;
        };
        let Some(t) = self.lifecycle.terminal() else {
            return true;
        };
        let cur_grid_gen = t.shared.grid_gen.load(std::sync::atomic::Ordering::Acquire);
        if cur_grid_gen != stamp.grid_gen {
            return true;
        }
        t.term.lock().grid().display_offset() != stamp.display_offset
    }

    /// Clear `copy_mode.visual` if the underlying `term.selection` was cleared externally (e.g.
    /// grid mutation, alt-screen swap, or resize reflow). Returns `true` if the badge changed.
    fn reconcile_copy_mode_visual_flag(&mut self) -> bool {
        let Some(cm) = self.copy_mode.as_mut() else {
            return false;
        };
        if cm.visual.is_none() {
            return false;
        }
        let has_sel = self.lifecycle.terminal().is_some_and(|t| {
            t.shared
                .has_selection
                .load(std::sync::atomic::Ordering::Relaxed)
        });
        if !has_sel {
            cm.visual = None;
            return true;
        }
        false
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn copy_mode_active_for_test(&self) -> bool {
        self.copy_mode.is_some()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn quick_select_hints_for_test(
        &self,
    ) -> Option<&[nekoterm_term_core::quick_select::QuickSelectHint]> {
        self.quick_select.as_ref().map(|q| q.hints.as_slice())
    }

    fn handle_copy_mode_key(&mut self, ks: &gpui::Keystroke, m: Mods, cx: &mut Context<Self>) {
        if ks.modifiers.platform {
            #[cfg(target_os = "macos")]
            if !m.ctrl && !m.alt && !m.shift && ks.key.eq_ignore_ascii_case("c") {
                if self.selection_text().is_some() {
                    self.copy(cx);
                    cx.emit(ViewEvent::Notice("Copied to clipboard.".into()));
                }
            }
            return;
        }
        // Ctrl+Shift+C copies the active visual selection without exiting Copy Mode or clearing it.
        if m.ctrl && m.shift && !m.alt && ks.key.eq_ignore_ascii_case("c") {
            if self.selection_text().is_some() {
                self.copy(cx);
                cx.emit(ViewEvent::Notice("Copied to clipboard.".into()));
            }
            return;
        }
        let Some(mut state) = self.copy_mode.take() else {
            return;
        };
        let prev_badge = state.badge();
        let cmd = nekoterm_term_core::vi_mode::decode_key(
            &ks.key,
            ks.key_char.as_deref(),
            m.ctrl,
            m.alt,
            m.shift,
            &state,
        );
        let outcome = if let Some(t) = self.lifecycle.terminal() {
            let mut term = t.term.lock();
            let out = nekoterm_term_core::vi_mode::apply_command(&mut state, &mut term, cmd);
            t.shared.sync_term_state(&term, false);
            t.shared.bump_selection(&term);
            out
        } else {
            nekoterm_term_core::vi_mode::CopyModeOutcome::Exit
        };
        match outcome {
            nekoterm_term_core::vi_mode::CopyModeOutcome::Continue => {
                let new_badge = state.badge();
                self.copy_mode = Some(state);
                if new_badge != prev_badge {
                    cx.emit(ViewEvent::ModeChanged);
                }
            }
            nekoterm_term_core::vi_mode::CopyModeOutcome::Exit => {
                cx.emit(ViewEvent::ModeChanged);
            }
            nekoterm_term_core::vi_mode::CopyModeOutcome::Yanked(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                cx.emit(ViewEvent::Notice("Copied to clipboard.".into()));
                cx.emit(ViewEvent::ModeChanged);
            }
        }
        self.hovered_link = None;
        self.sync_scroll_event(cx);
        cx.notify();
    }

    fn handle_quick_select_key(&mut self, ks: &gpui::Keystroke, m: Mods, cx: &mut Context<Self>) {
        if ks.modifiers.platform {
            return;
        }
        if self.quick_select_is_stale() {
            self.cancel_quick_select(cx);
            return;
        }
        let Some(qs) = self.quick_select.as_mut() else {
            return;
        };
        let outcome = qs.handle_key(&ks.key, ks.key_char.as_deref(), m.ctrl, m.alt, m.shift);
        match outcome {
            nekoterm_term_core::quick_select::QuickSelectOutcome::Filtered => {
                cx.notify();
            }
            nekoterm_term_core::quick_select::QuickSelectOutcome::Rejected => {}
            nekoterm_term_core::quick_select::QuickSelectOutcome::Cancelled => {
                self.cancel_quick_select(cx);
            }
            nekoterm_term_core::quick_select::QuickSelectOutcome::Selected { value, paste } => {
                self.quick_select = None;
                self.quick_select_stamp = None;
                cx.emit(ViewEvent::ModeChanged);
                cx.notify();
                if !paste {
                    cx.write_to_clipboard(ClipboardItem::new_string(value));
                    cx.emit(ViewEvent::Notice("Copied to clipboard.".into()));
                } else if self.observe {
                    self.emit_observe_blocked_notice(cx);
                } else if self.inband_blocks_input() || self.tmux_blocks_input() {
                    // Input is owned by an active transfer or tmux control mode; do not paste.
                } else if !self.session_live() {
                    cx.emit(ViewEvent::Notice("Session has ended.".into()));
                } else {
                    cx.emit(ViewEvent::PasteRequested {
                        text: value,
                        hidden: self.input_hidden(),
                        broadcast: false,
                    });
                }
            }
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        // Focus invariant (ui/focus.rs rule 3): a terminal never handles a key while a dialog,
        // menu, palette or prompt owns the keyboard, whatever gpui focus says at this instant.
        if !crate::ui::focus::terminal_accepts_input(w, cx) {
            return;
        }
        // A key that bubbles up from the find field or an in-band path field belongs to that field.
        if self.find_has_focus(w, cx) || self.inband_field_has_focus(w, cx) {
            return;
        }
        let ks = &ev.keystroke;
        let m = Self::mods(ks);
        let plain_esc =
            ks.key == "escape" && !m.ctrl && !m.alt && !m.shift && !ks.modifiers.platform;
        // While an in-band transfer or manual picker is active, terminal keyboard input is gated:
        // Esc closes the picker or cancels the transfer so no keystroke can leak into the session.
        if self.inband_blocks_input() {
            if plain_esc {
                match self.inband_phase() {
                    crate::inband_ui::InbandPhase::ManualPicker(_) => {
                        self.close_inband_picker(w, cx);
                    }
                    crate::inband_ui::InbandPhase::Starting(_)
                    | crate::inband_ui::InbandPhase::Transferring(_) => {
                        self.cancel_inband(cx);
                    }
                    _ => {}
                }
            }
            cx.stop_propagation();
            return;
        }
        if self.tmux_blocks_input() {
            cx.stop_propagation();
            return;
        }
        // A transfer result is on screen (a failure stays until it is dismissed): Esc puts it
        // away. With no result showing, Esc reaches the shell as always.
        if plain_esc && matches!(self.inband_phase(), crate::inband_ui::InbandPhase::Done(_)) {
            self.dismiss_inband_done(cx);
            cx.stop_propagation();
            return;
        }
        if plain_esc
            && matches!(
                self.inband_phase(),
                crate::inband_ui::InbandPhase::Offered(_)
            )
        {
            self.decline_inband(cx);
            cx.stop_propagation();
            return;
        }
        // Quick-Select and Copy Mode intercept keyboard input before ended/observe/firewall/PTY
        // paths so both work on ended & Observe panes and never leak bytes to the session.
        if self.quick_select.is_some() {
            self.handle_quick_select_key(ks, m, cx);
            cx.stop_propagation();
            return;
        }
        if self.copy_mode.is_some() {
            self.handle_copy_mode_key(ks, m, cx);
            cx.stop_propagation();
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
        if ks.modifiers.platform {
            #[cfg(target_os = "macos")]
            if !self.lifecycle.is_ended() && !m.ctrl && !m.alt && !m.shift {
                match ks.key.as_str() {
                    "c" => {
                        self.copy(cx);
                        cx.stop_propagation();
                    }
                    "v" => {
                        self.paste(cx);
                        cx.stop_propagation();
                    }
                    "a" => {
                        self.select_all(cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }
            return;
        }
        if self.lifecycle.is_ended() {
            if !self.observe
                && self.restartable
                && ks.key == "enter"
                && !m.ctrl
                && !m.alt
                && !m.shift
            {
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
                self.hovered_link = None;
                drop(term);
                self.sync_scroll_event(cx);
                cx.notify();
                return;
            }
        }
        if self.observe {
            if key_to_bytes_with_mode(&ks.key, ks.key_char.as_deref(), m, self.mode()).is_some() {
                self.emit_observe_blocked_notice(cx);
                cx.stop_propagation();
            }
            return;
        }
        if self.prod_firewall
            && crate::prod_shield::is_submit_key(&ks.key, ks.key_char.as_deref(), m, self.mode())
        {
            if !self.input_hidden()
                && !self.mode().contains(TermMode::ALT_SCREEN)
                && let Some((line, hit)) = self.firewall_hit(&self.prod_custom_rules)
            {
                cx.stop_propagation();
                cx.emit(ViewEvent::FirewallBlocked {
                    line,
                    hit,
                    submit: SubmitKey {
                        key: ks.key.clone(),
                        key_char: ks.key_char.clone(),
                        mods: m,
                    },
                    session_token: self.session_token(),
                });
                return;
            }
            // While broadcasting to at least one Production receiver, let Root inspect each
            // participating Production receiver's prompt line before sending Enter to any pane
            // (even when the active pane is non-Production or on the alternate screen). When echo
            // is off here, only echo-off receivers receive Enter (no prompt lines are ever read).
            if self.broadcast_active && !self.input_echo_off() {
                cx.stop_propagation();
                cx.emit(ViewEvent::BroadcastSubmit {
                    submit: SubmitKey {
                        key: ks.key.clone(),
                        key_char: ks.key_char.clone(),
                        mods: m,
                    },
                    hidden: false,
                    session_token: self.session_token(),
                });
                return;
            }
        }
        if self.broadcast_active {
            // Asked before the key is sent: the key itself can change the answer (Enter ends a prompt).
            let hidden = self.input_echo_off();
            let pre_submit =
                crate::prod_shield::is_submit_key(&ks.key, ks.key_char.as_deref(), m, self.mode())
                    .then(|| self.pre_submit_snapshot(true))
                    .flatten();
            if self.send_key(&ks.key, ks.key_char.as_deref(), m, cx) {
                cx.emit(ViewEvent::Typed(Typed::Key {
                    key: ks.key.clone(),
                    key_char: ks.key_char.clone(),
                    mods: m,
                    hidden,
                    pre_submit,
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
        self.exit_copy_mode(false, cx);
        self.cancel_quick_select(cx);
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

    /// Resolve an OSC 8 hyperlink or (possibly soft-wrapped) plain HTTP(S) URL at `pos`, reading
    /// `±MAX_WRAP_ROWS` from `term.grid()` so links crossing viewport edges still resolve their
    /// full `href`, while projecting `spans` back onto visible viewport rows `0..screen_lines`.
    fn link_at_grid(&self, pos: Point<Pixels>) -> Option<crate::term_menu::ResolvedLink> {
        self.link_at_grid_stamped(pos).map(|(link, _)| link)
    }

    /// The link at `pos` and what it was resolved against, read under the same lock as the grid.
    fn link_at_grid_stamped(
        &self,
        pos: Point<Pixels>,
    ) -> Option<(crate::term_menu::ResolvedLink, LinkStamp)> {
        let bounds = self.bounds?;
        if !bounds.contains(&pos) {
            return None;
        }
        let (l, t) = (self.layout()?, self.lifecycle.terminal()?);
        let (col, row, _) = l.cell_at(pos);
        let term = t.term.lock();
        let grid = term.grid();
        let display_offset = grid.display_offset();
        let stamp = LinkStamp {
            grid_gen: t.shared.grid_gen.load(std::sync::atomic::Ordering::Acquire),
            display_offset,
        };
        let screen_lines = grid.screen_lines();
        let p = grid_point(0, row, display_offset);
        if p.line < grid.topmost_line() || p.line > grid.bottommost_line() {
            return None;
        }
        let max_wrap = crate::term_menu::MAX_WRAP_ROWS as i32;
        let min_line =
            alacritty_terminal::index::Line((p.line.0 - max_wrap).max(grid.topmost_line().0));
        let max_line =
            alacritty_terminal::index::Line((p.line.0 + max_wrap).min(grid.bottommost_line().0));
        let grid_cols = grid.columns();
        let mut rows = Vec::with_capacity((max_line.0 - min_line.0 + 1) as usize);
        let mut target_row_idx = 0usize;
        for line_idx in min_line.0..=max_line.0 {
            let line = alacritty_terminal::index::Line(line_idx);
            if line == p.line {
                target_row_idx = rows.len();
            }
            rows.push(grid_link_row(&grid[line], grid_cols));
        }
        let mut resolved = crate::term_menu::link_at_with_files(
            &rows,
            target_row_idx,
            col,
            self.local_file_links,
        )?;
        resolved.spans = resolved
            .spans
            .into_iter()
            .filter_map(|(r_idx, cols)| {
                let line_idx = min_line.0 + r_idx as i32;
                let vp_row = line_idx + display_offset as i32;
                if vp_row >= 0 && (vp_row as usize) < screen_lines {
                    Some((vp_row as usize, cols))
                } else {
                    None
                }
            })
            .collect();
        (!resolved.spans.is_empty()).then_some((resolved, stamp))
    }

    /// The resolved link (URL or local file path) at `pos`, if valid.
    fn link_target_at(&self, pos: Point<Pixels>) -> Option<crate::term_menu::LinkTarget> {
        self.link_at_grid(pos).map(|r| r.target)
    }

    fn scrollbar_state(&self) -> Option<(Bounds<Pixels>, usize, ScrollbarGeometry)> {
        let bounds = self.bounds?;
        let history = self.frame.snap.history_size;
        let screen_lines = self.frame.snap.rows.len();
        let geom = scrollbar_geometry(
            f32::from(bounds.size.height),
            screen_lines,
            history,
            self.frame.snap.display_offset,
        )?;
        Some((bounds, history, geom))
    }

    fn mark_scrolled_recently(&mut self, cx: &mut Context<Self>) {
        self.scrollbar_recent = true;
        self.scrollbar_recent_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(SCROLLBAR_RECENT_WINDOW)
                .await;
            let _ = this.update(cx, |v, cx| {
                v.scrollbar_recent = false;
                v.scrollbar_recent_task = None;
                cx.notify();
            });
        }));
    }

    /// Jump scrollback to `target_offset` lines above the live bottom (clamped to `0..=history_size`).
    pub fn scroll_to_offset(&mut self, target_offset: usize, cx: &mut Context<Self>) {
        self.cancel_quick_select(cx);
        let Some(t) = self.lifecycle.terminal() else {
            return;
        };
        let mut term = t.term.lock();
        let history = term.grid().history_size();
        let target = target_offset.min(history);
        let cur = term.grid().display_offset();
        if target != cur {
            if target == 0 {
                term.scroll_display(Scroll::Bottom);
            } else if target == history {
                term.scroll_display(Scroll::Top);
            } else {
                let delta = (target as isize - cur as isize)
                    .clamp(i32::MIN as isize, i32::MAX as isize) as i32;
                term.scroll_display(Scroll::Delta(delta));
            }
            t.shared.bump_scroll(&term);
        }
        drop(term);
        self.hovered_link = None;
        if history > 0 {
            self.mark_scrolled_recently(cx);
        }
        self.sync_scroll_event(cx);
        cx.notify();
    }

    fn update_hovered_link(
        &mut self,
        pos: Option<Point<Pixels>>,
        modifiers: &gpui::Modifiers,
        cx: &mut Context<Self>,
    ) {
        let mode = self.mode();
        let selecting_open = self.lifecycle.selecting().is_some_and(|s| s.open);
        let next = if link_gesture_active(mode, modifiers)
            && self.scrollbar_drag.is_none()
            && !selecting_open
            && let Some(pos) = pos
        {
            self.link_at_grid_stamped(pos)
        } else {
            None
        };
        let (next, stamp) = match next {
            Some((link, stamp)) => (Some(link), stamp),
            None => (None, LinkStamp::default()),
        };
        // A fresh look is a fresh stamp, also when it found the same link again.
        self.hovered_link_stamp = stamp;
        if next != self.hovered_link {
            self.hovered_link = next;
            cx.notify();
        }
    }

    /// The grid or the viewport changed after the hovered link was resolved: the link may be
    /// gone or elsewhere.
    fn hovered_link_is_stale(&self) -> bool {
        self.hovered_link.is_some()
            && self.lifecycle.terminal().is_none_or(|t| {
                let term = t.term.lock();
                let now = LinkStamp {
                    grid_gen: t.shared.grid_gen.load(std::sync::atomic::Ordering::Acquire),
                    display_offset: term.grid().display_offset(),
                };
                now != self.hovered_link_stamp
            })
    }

    /// A right click that the program does not get: the menu, a copy or a paste (the setting).
    fn right_click(&mut self, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        use crate::term_menu::{
            Decision, LinkTarget, MenuRequest, as_http_url, decide, parse_file_link,
        };
        let selection = self.selection_text();
        match decide(self.settings.right_click, selection.is_some(), false) {
            Decision::Report => {}
            Decision::OpenMenu => {
                let (url, file_link) = if let Some(sel) = selection.as_deref() {
                    let url = as_http_url(sel);
                    let file_link = (url.is_none() && self.local_file_links)
                        .then(|| parse_file_link(sel))
                        .flatten();
                    (url, file_link)
                } else {
                    match self.link_target_at(ev.position) {
                        Some(LinkTarget::Url(l)) => (Some(l.href), None),
                        Some(LinkTarget::File(f)) => (None, Some(f)),
                        None => (None, None),
                    }
                };
                let (block_prompt_line, block_failed) = if selection.is_none() {
                    match self.block_at_pos(ev.position) {
                        Some((line, failed)) => (Some(line), failed),
                        None => (None, false),
                    }
                } else {
                    (None, false)
                };
                cx.emit(ViewEvent::ContextMenu(MenuRequest {
                    at: ev.position,
                    selection,
                    url,
                    file_link,
                    block_prompt_line,
                    block_failed,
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
        self.exit_copy_mode(false, cx);
        self.cancel_quick_select(cx);
        if self.observe {
            self.emit_observe_blocked_notice(cx);
            return;
        }
        if !self.session_live() || self.inband_blocks_input() || self.tmux_blocks_input() {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else {
            return;
        };
        // The host decides who receives it (this pane, or all panes of a broadcast).
        let hidden = self.input_hidden();
        cx.emit(ViewEvent::PasteRequested {
            text,
            hidden,
            broadcast: true,
        });
    }

    /// Send one mouse report to the application. Returns whether anything was sent.
    fn send_report(&mut self, kind: Kind, pos: Point<Pixels>, m: &gpui::Modifiers) -> bool {
        if self.observe || self.inband_blocks_input() || self.tmux_blocks_input() {
            return false;
        }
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
        if self.hovered_link.take().is_some() {
            cx.notify();
        }
        self.cancel_quick_select(cx);
        let count = n.abs() as usize;
        let up = n > 0.0;
        let mode = self.mode();
        let wheel_action = if self.copy_mode.is_some() {
            Wheel::Scrollback
        } else {
            mouse::wheel_action(mode, ev.modifiers.shift)
        };
        match wheel_action {
            Wheel::Report => {
                let kind = if up { Kind::WheelUp } else { Kind::WheelDown };
                for _ in 0..count {
                    self.send_report(kind, ev.position, &ev.modifiers);
                }
            }
            Wheel::Arrows { app_cursor } => {
                if !self.observe
                    && !self.inband_blocks_input()
                    && !self.tmux_blocks_input()
                    && let Some(s) = self.lifecycle.running()
                {
                    let seq = mouse::wheel_arrow(up, app_cursor);
                    for _ in 0..count {
                        s.terminal.session.write(seq);
                    }
                }
            }
            Wheel::Scrollback => {
                if !self.told_no_scrollback
                    && self.lifecycle.terminal().is_some_and(|t| t.screen_only())
                {
                    self.told_no_scrollback = true;
                    cx.emit(ViewEvent::Notice(NO_SCROLLBACK.into()));
                }
                if let Some(t) = self.lifecycle.terminal() {
                    let mut term = t.term.lock();
                    term.scroll_display(Scroll::Delta(n as i32));
                    t.shared.bump_scroll(&term);
                    let has_history = term.grid().history_size() > 0;
                    drop(term);
                    if has_history {
                        self.mark_scrolled_recently(cx);
                    }
                    self.sync_scroll_event(cx);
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

    fn in_scrollbar_hit_strip(bounds: Bounds<Pixels>, pos: Point<Pixels>) -> bool {
        pos.x >= bounds.right() - px(SCROLLBAR_HIT_WIDTH)
            && pos.x <= bounds.right()
            && pos.y >= bounds.top()
            && pos.y <= bounds.bottom()
    }

    fn on_mouse_leave(&mut self, cx: &mut Context<Self>) {
        self.last_mouse_pos = None;
        let changed = std::mem::take(&mut self.scrollbar_hover)
            | self.hovered_link.take().is_some()
            | (std::mem::take(&mut self.external_drag_hover) != crate::term_drop::Hover::NotOver);
        if changed {
            cx.notify();
        }
    }

    fn clear_pointer_state(&mut self, cx: &mut Context<Self>) {
        self.last_mouse_pos = None;
        let changed = self.scrollbar_drag.take().is_some()
            | std::mem::take(&mut self.scrollbar_hover)
            | self.hovered_link.take().is_some()
            | (std::mem::take(&mut self.external_drag_hover) != crate::term_drop::Hover::NotOver);
        if changed {
            cx.notify();
        }
    }

    fn drag_scrollbar(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) -> bool {
        let Some(grab) = self.scrollbar_drag else {
            return false;
        };
        if ev.pressed_button == Some(MouseButton::Left)
            && let Some((bounds, history, geom)) = self.scrollbar_state()
        {
            let track_y = f32::from(ev.position.y - bounds.top()) - SCROLLBAR_MARGIN;
            let travel = (geom.track_height - geom.thumb_height).max(0.0);
            let new_top = (track_y - grab).clamp(0.0, travel);
            let target = scrollbar_offset_for_thumb_top(geom, history, new_top);
            self.scroll_to_offset(target, cx);
            true
        } else {
            self.scrollbar_drag = None;
            cx.notify();
            false
        }
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !crate::ui::focus::terminal_accepts_click(window, cx) {
            return;
        }
        // A click on the terminal: the user's own, within-layer focus move (ui/focus.rs rule 2).
        window.focus(&self.focus);
        if self.quick_select.is_some() {
            self.cancel_quick_select(cx);
            cx.stop_propagation();
            return;
        }
        let mode = self.mode();
        let link_mod = link_modifier_active(&ev.modifiers);
        let reporting_live = self.lifecycle.running().is_some()
            && self.copy_mode.is_none()
            && mouse::reporting(mode, ev.modifiers.shift)
            && self.frame.snap.display_offset == 0;
        if ev.button == MouseButton::Left
            && ev.click_count == 1
            && !link_mod
            && !reporting_live
            && let Some((bounds, history, geom)) = self.scrollbar_state()
            && scrollbar_visible(
                history,
                self.frame.snap.display_offset,
                self.scrollbar_hover,
                self.scrollbar_drag.is_some(),
                self.scrollbar_recent,
            )
            && Self::in_scrollbar_hit_strip(bounds, ev.position)
        {
            let track_y = f32::from(ev.position.y - bounds.top()) - SCROLLBAR_MARGIN;
            if track_y >= geom.thumb_top && track_y <= geom.thumb_top + geom.thumb_height {
                self.scrollbar_drag = Some(track_y - geom.thumb_top);
            } else {
                let grab = geom.thumb_height / 2.0;
                let travel = (geom.track_height - geom.thumb_height).max(0.0);
                let new_top = (track_y - grab).clamp(0.0, travel);
                let target = scrollbar_offset_for_thumb_top(geom, history, new_top);
                self.scrollbar_drag = Some(grab);
                self.scroll_to_offset(target, cx);
            }
            cx.notify();
            return;
        }
        if ev.button == MouseButton::Left
            && ev.click_count == 1
            && link_gesture_active(mode, &ev.modifiers)
            && let Some(resolved) = self.link_at_grid(ev.position)
        {
            self.hovered_link = None;
            cx.notify();
            match resolved.target {
                crate::term_menu::LinkTarget::Url(link) => cx.emit(ViewEvent::OpenLink(link.href)),
                crate::term_menu::LinkTarget::File(file) => cx.emit(ViewEvent::OpenFileLink(file)),
            }
            return;
        }
        if self.lifecycle.running().is_some()
            && self.copy_mode.is_none()
            && mouse::reporting(mode, ev.modifiers.shift)
        {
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
        if self.copy_mode.is_some() {
            self.exit_copy_mode(false, cx);
        }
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
        self.hovered_link = None;
        cx.notify();
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _w: &mut Window, cx: &mut Context<Self>) {
        self.last_mouse_pos = Some(ev.position);
        if self.drag_scrollbar(ev, cx) {
            return;
        }
        let mode = self.mode();
        let reporting_live = self.lifecycle.running().is_some()
            && self.copy_mode.is_none()
            && self.quick_select.is_none()
            && mouse::reporting(mode, ev.modifiers.shift)
            && self.frame.snap.display_offset == 0;
        let new_hover = !reporting_live
            && self.bounds.is_some_and(|b| {
                self.frame.snap.history_size > 0 && Self::in_scrollbar_hit_strip(b, ev.position)
            });
        if new_hover != self.scrollbar_hover {
            self.scrollbar_hover = new_hover;
            cx.notify();
        }
        if self.lifecycle.running().is_some()
            && self.copy_mode.is_none()
            && self.quick_select.is_none()
            && mouse::reporting(mode, ev.modifiers.shift)
        {
            self.update_hovered_link(Some(ev.position), &ev.modifiers, cx);
            let Some(s) = self.lifecycle.running() else {
                return;
            };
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
            self.update_hovered_link(Some(ev.position), &ev.modifiers, cx);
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

    fn on_modifiers_changed(
        &mut self,
        ev: &gpui::ModifiersChangedEvent,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_hovered_link(self.last_mouse_pos, &ev.modifiers, cx);
    }

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, _w: &mut Window, cx: &mut Context<Self>) {
        if ev.button == MouseButton::Left && self.scrollbar_drag.take().is_some() {
            cx.notify();
            return;
        }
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

/// One grid row as the link resolver reads it, taken while the terminal lock is held.
fn grid_link_row(
    src: &alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell>,
    grid_cols: usize,
) -> GridLinkRow {
    let wrapped = grid_cols > 0
        && src[alacritty_terminal::index::Column(grid_cols - 1)]
            .flags
            .contains(alacritty_terminal::term::cell::Flags::WRAPLINE);
    let mut chars = Vec::with_capacity(grid_cols);
    let mut links = Vec::with_capacity(grid_cols);
    for c in 0..grid_cols {
        let cell = &src[alacritty_terminal::index::Column(c)];
        if cell
            .flags
            .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
        {
            chars.push('\0');
        } else {
            chars.push(cell.c);
        }
        links.push(cell.hyperlink());
    }
    GridLinkRow {
        chars,
        links,
        wrapped,
    }
}

struct GridLinkRow {
    chars: Vec<char>,
    links: Vec<Option<alacritty_terminal::term::cell::Hyperlink>>,
    wrapped: bool,
}

impl crate::term_menu::LinkRowSource for GridLinkRow {
    fn cols(&self) -> usize {
        self.chars.len()
    }

    fn wrapped(&self) -> bool {
        self.wrapped
    }

    fn cell_char(&self, col: usize) -> char {
        self.chars.get(col).copied().unwrap_or(' ')
    }

    fn cell_hyperlink(&self, col: usize) -> Option<&str> {
        let own = self
            .links
            .get(col)
            .and_then(|h| h.as_ref().map(|h| h.uri()));
        if own.is_some() {
            return own;
        }
        if self.chars.get(col) == Some(&'\0') && col > 0 {
            return self
                .links
                .get(col - 1)
                .and_then(|h| h.as_ref().map(|h| h.uri()));
        }
        None
    }
}

impl nekoterm_term_core::quick_select::ViewportRow for GridLinkRow {
    fn cols(&self) -> usize {
        self.chars.len()
    }

    fn wrapped(&self) -> bool {
        self.wrapped
    }

    fn cell_char(&self, col: usize) -> char {
        self.chars.get(col).copied().unwrap_or(' ')
    }

    fn cell_hyperlink(&self, col: usize) -> Option<&str> {
        <Self as crate::term_menu::LinkRowSource>::cell_hyperlink(self, col)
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

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The platform accepts the composition as typed.
        if let Some(m) = self.lifecycle.running_mut().and_then(|s| s.marked.take()) {
            self.commit_text(&m, window, cx);
        }
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(s) = self.lifecycle.running_mut() {
            s.marked = None;
        }
        self.commit_text(text, window, cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.observe || self.copy_mode.is_some() || self.quick_select.is_some() {
            if let Some(s) = self.lifecycle.running_mut() {
                s.marked = None;
            }
            return;
        }
        let marked = (!new_text.is_empty()
            && !self.inband_blocks_input()
            && !self.tmux_blocks_input()
            && crate::ui::focus::terminal_accepts_input(window, cx))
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
        if self.find_restore_focus {
            self.find_restore_focus = false;
            window.focus(&self.focus);
        }
        let wid = window.window_handle().window_id();
        if self.bound_window != Some(wid) {
            self.bound_window = Some(wid);
            self._subs.clear();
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
                    v.cancel_quick_select(cx);
                    v.clear_pointer_state(cx);
                    v.sync_blink(window, cx)
                }));
            self._subs
                .push(cx.observe_window_activation(window, |v, window, cx| {
                    if !window.is_window_active() {
                        if let Some(sel) = v.lifecycle.selecting_mut() {
                            sel.focus_lost();
                        }
                        v.cancel_quick_select(cx);
                        v.clear_pointer_state(cx);
                    }
                    v.sync_blink(window, cx)
                }));
            if let Some(s) = self.lifecycle.running_mut() {
                // Cancel any blink timer bound to the previous window so it restarts on this window.
                s.blink_task = None;
                s.blink_restart = true;
            }
            self.sync_blink(window, cx);
        }
        if !link_modifier_active(&window.modifiers()) {
            self.hovered_link = None;
        }
        if self.external_drag_hover != crate::term_drop::Hover::NotOver && !cx.has_active_drag() {
            self.external_drag_hover = crate::term_drop::Hover::NotOver;
        }
        let bg = with_alpha(
            hsla(self.settings.window_tint.unwrap_or(self.theme.background)),
            self.settings.bg_alpha,
        );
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
        let close_key = cx
            .try_global::<crate::app::KeymapGlobal>()
            .and_then(|k| k.0.label(&crate::actions::Action::ClosePane));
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
                let msg = ended_banner_text(end, close_key.as_deref());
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
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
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
            .on_hover(cx.listener(|v, hovered: &bool, _w, cx| {
                if !*hovered {
                    v.on_mouse_leave(cx);
                }
            }))
            .on_drop::<ExternalPaths>(cx.listener(Self::on_external_drop))
            .on_drop::<crate::files::rows::DragData>(cx.listener(Self::on_files_drop))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        // The layout follows the real size of the element before anything is drawn.
                        prepaint_entity.update(cx, |v, cx| v.set_bounds_cx(bounds, window, cx));
                    },
                    move |bounds, _, window, cx| paint_grid(&entity, bounds, window, cx),
                )
                .size_full(),
            );
        let can_drop_external = self.session_live()
            && !self.inband_blocks_input()
            && !self.tmux_blocks_input()
            && crate::ui::focus::terminal_accepts_click(window, cx);
        if !can_drop_external {
            self.external_drag_hover = crate::term_drop::Hover::NotOver;
        }
        if can_drop_external {
            let p = crate::ui::palette::current(cx);
            let accent = crate::ui::palette::hsla(p.accent);
            let drop_kind = self.drop_kind;
            root = root
                .drag_over::<ExternalPaths>(move |s, _, _, _| s.border_2().border_color(accent))
                .drag_over::<crate::files::rows::DragData>(move |s, d, _w, cx| {
                    let h = hover_of_files_drag(d, cx);
                    if crate::term_drop::badge(h, drop_kind).is_some() {
                        s.border_2().border_color(accent)
                    } else {
                        s
                    }
                })
                .on_drag_move::<crate::files::rows::DragData>(cx.listener(
                    |v, ev: &DragMoveEvent<crate::files::rows::DragData>, w, cx| {
                        let over = crate::ui::focus::terminal_accepts_click(w, cx)
                            && ev.bounds.contains(&ev.event.position);
                        let h = if over {
                            hover_of_files_drag(ev.drag(cx), cx)
                        } else {
                            crate::term_drop::Hover::NotOver
                        };
                        if v.external_drag_hover != h {
                            v.external_drag_hover = h;
                            cx.notify();
                        }
                    },
                ))
                .on_drag_move::<ExternalPaths>(cx.listener(
                    |v, ev: &DragMoveEvent<ExternalPaths>, w, cx| {
                        let inside = crate::ui::focus::terminal_accepts_click(w, cx)
                            && ev.bounds.contains(&ev.event.position);
                        let h = if inside {
                            crate::term_drop::Hover::Desktop
                        } else {
                            crate::term_drop::Hover::NotOver
                        };
                        if v.external_drag_hover != h {
                            v.external_drag_hover = h;
                            cx.notify();
                        }
                    },
                ));
            if let Some(badge_text) =
                crate::term_drop::badge(self.external_drag_hover, self.drop_kind)
            {
                root = root.child(
                    div()
                        .absolute()
                        .bottom(px(14.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px(px(12.0))
                                .py(px(5.0))
                                .rounded_full()
                                .bg(with_alpha(hsla(self.theme.tab_bar_bg), 0.94))
                                .border_1()
                                .border_color(accent)
                                .text_size(px(T_SMALL))
                                .text_color(hsla(self.theme.tab_text))
                                .child(badge_text),
                        ),
                );
            }
        }
        if let Some(sp) = sticky {
            root = root.child(sp);
        }
        if self.hovered_link.is_some() {
            root = root.cursor(gpui::CursorStyle::PointingHand);
        }
        if let Some(qs) = &self.quick_select {
            let text = if qs.input.is_empty() && !qs.paste_mode {
                "QUICK SELECT \u{00b7} lowercase copy \u{00b7} UPPERCASE paste \u{00b7} Esc cancel"
                    .to_string()
            } else {
                let verb = if qs.paste_mode { "PASTE" } else { "COPY" };
                format!(
                    "QUICK SELECT ({verb}) \u{00b7} {} \u{00b7} Esc cancel",
                    qs.input
                )
            };
            let accent = hsla(if qs.paste_mode {
                self.theme.ansi[14]
            } else {
                self.theme.ansi[11]
            });
            root = root.child(
                div()
                    .id("quick-select-pill")
                    .absolute()
                    .top(px(8.0))
                    .right(px(14.0))
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(R_CONTROL))
                    .bg(with_alpha(hsla(self.theme.tab_bar_bg), 0.94))
                    .border_1()
                    .border_color(accent)
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(self.theme.tab_text))
                    .child(text),
            );
        } else if let Some(cm) = &self.copy_mode {
            let accent_rgb = self.theme.ansi[11];
            let accent = hsla(accent_rgb);
            let badge_fg = crate::ui::palette::text_on(nekoterm_store::Color::new(
                accent_rgb.r,
                accent_rgb.g,
                accent_rgb.b,
            ));
            let detail = if let Some(sp) = &cm.search_prompt {
                format!("{}{}\u{2588}", sp.dir.prefix(), sp.query)
            } else if cm.pending_g {
                "g...".to_string()
            } else {
                "hjkl move \u{00b7} v/V/Ctrl+V select \u{00b7} y copy \u{00b7} / search \u{00b7} Esc exit"
                    .to_string()
            };
            root = root.child(
                div()
                    .id("copy-mode-pill")
                    .absolute()
                    .top(px(8.0))
                    .right(px(14.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(R_CONTROL))
                    .bg(with_alpha(hsla(self.theme.tab_bar_bg), 0.94))
                    .border_1()
                    .border_color(accent)
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(self.theme.tab_text))
                    .child(
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(R_CONTROL))
                            .bg(accent)
                            .text_color(crate::ui::palette::hsla(badge_fg))
                            .child(cm.badge()),
                    )
                    .child(detail),
            );
        } else if let Some(pill) = &self.zoom_pill {
            root = root.child(
                div()
                    .absolute()
                    .top(px(8.0))
                    .right(px(14.0))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(R_CONTROL))
                    .bg(with_alpha(hsla(self.theme.tab_bar_bg), 0.88))
                    .border_1()
                    .border_color(with_alpha(hsla(self.theme.tab_text_dim), 0.35))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(self.theme.tab_text))
                    .child(pill.clone()),
            );
        }
        if let Some(b) = banner {
            root = root.child(b);
        }
        if let Some(bar) = self.render_find_bar(window, cx) {
            root = root.child(bar);
        }
        if let Some(ib) = self.render_inband_banner(&crate::ui::palette::current(cx), cx) {
            root = root.child(ib);
        }
        root.into_any_element()
    }
}

fn sticky_prompt_allowed(find_open: bool, mode: TermMode) -> bool {
    !find_open && !mouse::reporting(mode, false)
}

impl TerminalView {
    fn render_sticky_prompt(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !sticky_prompt_allowed(
            self.find.is_some() || self.quick_select.is_some(),
            self.mode(),
        ) {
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
                    .rounded(px(R_CONTROL))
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

/// Said at the first turn of the wheel in a Mosh session.
pub const NO_SCROLLBACK: &str = "Mosh keeps no scrollback. Use tmux or less on the server.";

impl TerminalView {
    /// Type what a session starts with, once its server answered.
    pub fn send_first_input(&self, data: &[u8]) {
        if let Some(t) = self.lifecycle.terminal() {
            t.session.write(data);
        }
    }

    #[cfg(all(test, not(windows)))]
    pub fn screen_only_for_test(&self) -> bool {
        self.lifecycle.terminal().is_some_and(|t| t.screen_only())
    }
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        if let Some(t) = self.lifecycle.terminal() {
            t.shared.close_inband();
        }
        if let Some(id) = self.inband.state.begin_cancel()
            && let Some(ctl) = self.inband_control()
        {
            ctl.cancel(id);
        }
        if let Some((store, entry)) = self.inband.take_cancelled_ledger_entry(&self.title) {
            let store_bg = store.clone();
            let entry_bg = entry.clone();
            if nekoterm_core::ssh::runtime::spawn(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    crate::lasting_status::ledger_write(store_bg.upsert_transfer(&entry_bg));
                })
                .await;
            })
            .is_err()
            {
                crate::lasting_status::ledger_write(store.upsert_transfer(&entry));
            }
        }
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

/// 256 ASCII spaces used for zero-allocation trigger matching on all-blank rows.
const BLANK_SPACES: &str = "                                                                                                                                                                                                                                                                ";

/// Apply trigger highlight spans to a snapshot row. Returns `None` when disabled or when no
/// trigger matched (keeping the zero-copy fast path for shaping).
fn apply_row_highlights(
    row: &crate::snapshot::RowView,
    triggers: &nekoterm_store::triggers::TriggerMatcher,
) -> Option<Vec<CellView>> {
    if !triggers.has_highlights() || row.cells.is_empty() {
        return None;
    }
    let to_rgb = |c: nekoterm_store::Color| alacritty_terminal::vte::ansi::Rgb {
        r: c.r,
        g: c.g,
        b: c.b,
    };

    // Fast path for all-blank rows (common below the prompt): match against static spaces with
    // zero heap allocation while preserving exact semantics for whitespace-matching regexes.
    if row.cells.len() <= BLANK_SPACES.len()
        && row
            .cells
            .iter()
            .all(|c| c.ch == ' ' && c.width == 1 && c.zw_len == 0)
    {
        let spans = triggers.highlight_spans(&BLANK_SPACES[..row.cells.len()]);
        if spans.is_empty() {
            return None;
        }
        let mut cells = row.cells.clone();
        for span in spans {
            let fg = span.fg.map(to_rgb);
            let bg = span.bg.map(to_rgb);
            if fg.is_none() && bg.is_none() {
                continue;
            }
            let end = span.byte_end.min(cells.len());
            for cell in cells.get_mut(span.byte_start..end).into_iter().flatten() {
                if let Some(fg) = fg {
                    cell.style.fg = fg;
                }
                if let Some(bg) = bg {
                    cell.bg = bg;
                }
            }
        }
        return Some(cells);
    }

    let mut line = String::with_capacity(row.cells.len());
    let mut is_ascii_1to1 = true;
    for cell in &row.cells {
        if cell.width == 0 {
            is_ascii_1to1 = false;
            continue;
        }
        if !cell.ch.is_ascii() || cell.zw_len != 0 || cell.width != 1 {
            is_ascii_1to1 = false;
        }
        line.push(cell.ch);
        if cell.zw_len != 0 {
            line.extend(cell.zerowidth(&row.zw));
        }
    }
    let spans = triggers.highlight_spans(&line);
    if spans.is_empty() {
        return None;
    }

    let mut cells = row.cells.clone();
    if is_ascii_1to1 {
        // Every cell is a single ASCII byte with width == 1 and no spacers/combining marks, so
        // byte index == column index; skip `ranges` allocation and index matched columns directly.
        for span in spans {
            let fg = span.fg.map(to_rgb);
            let bg = span.bg.map(to_rgb);
            if fg.is_none() && bg.is_none() {
                continue;
            }
            let end = span.byte_end.min(cells.len());
            for cell in cells.get_mut(span.byte_start..end).into_iter().flatten() {
                if let Some(fg) = fg {
                    cell.style.fg = fg;
                }
                if let Some(bg) = bg {
                    cell.bg = bg;
                }
            }
        }
        return Some(cells);
    }

    // Non-ASCII / wide / combining row with at least one match: map byte offsets to columns once
    // and locate each span via binary search (`O(log(cols) + span_cols)`).
    let mut ranges: Vec<(usize, Range<usize>)> = Vec::with_capacity(row.cells.len());
    let mut byte_off = 0usize;
    for (col, cell) in row.cells.iter().enumerate() {
        if cell.width == 0 {
            continue;
        }
        let start = byte_off;
        byte_off += cell.ch.len_utf8();
        if cell.zw_len != 0 {
            for z in cell.zerowidth(&row.zw) {
                byte_off += z.len_utf8();
            }
        }
        ranges.push((col, start..byte_off));
    }
    for span in spans {
        let fg = span.fg.map(to_rgb);
        let bg = span.bg.map(to_rgb);
        if fg.is_none() && bg.is_none() {
            continue;
        }
        let first = ranges.partition_point(|(_, r)| r.end <= span.byte_start);
        for (col, range) in &ranges[first..] {
            if range.start >= span.byte_end {
                break;
            }
            if let Some(cell) = cells.get_mut(*col) {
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
    let (bg_alpha, bg_image, terminal_graphics, triggers, triggers_gen, font_ligatures, tint) = {
        let v = view.read(cx);
        (
            v.settings.bg_alpha,
            v.settings.bg_image.clone(),
            v.settings.terminal_graphics,
            v.settings.triggers.clone(),
            v.triggers_gen,
            v.settings.font_ligatures,
            v.settings.window_tint,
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
        hovered_link,
        hovered_link_stamp,
        scrollbar_hover,
        scrollbar_dragging,
        scrollbar_recent,
        bell_at,
        copy_mode_active,
        quick_select,
        timestamp_mode,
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
            v.hovered_link.clone(),
            v.hovered_link_stamp,
            v.scrollbar_hover,
            v.scrollbar_drag.is_some(),
            v.scrollbar_recent,
            v.bell_at,
            v.copy_mode.is_some(),
            v.quick_select.clone(),
            v.timestamp_mode,
        )
    });
    let theme_bg = hsla(theme.background);
    // The window tint, when one is drawn (see-through, no picture), else the theme's colour.
    let default_fill = with_alpha(hsla(tint.unwrap_or(theme.background)), bg_alpha);
    // See-through without a picture: the window fill goes only where no cell has its own
    // background, so a coloured cell is one layer at the window opacity, not a second layer over
    // the fill (two layers at 80% show as 96%, which looks solid).
    let fill_around_cells = bg_image.is_none() && bg_alpha < 1.0;
    if !fill_around_cells {
        window.paint_quad(fill(bounds, default_fill));
    }
    if let Some(img) = &bg_image {
        crate::bg_image::paint(window, bounds, img, theme_bg);
    }
    for old in frame.stale_images.drain(..) {
        let _ = window.drop_image(old);
    }
    let (Some(term), Some(shared), Some(layout)) = (term, shared, layout) else {
        if fill_around_cells {
            window.paint_quad(fill(bounds, default_fill));
        }
        view.update(cx, |v, _| v.frame = frame);
        return;
    };
    let focused = focus.is_focused(window);
    if crate::ui::focus::terminal_accepts_input(window, cx) {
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
        {
            let sh = shared
                .shell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            frame.gutter = sh.gutter_blocks_for(meta);
            frame.scrollbar_marks = sh.scrollbar_marks_for(meta);
        }
        frame.scrollbar_alerts = shared.scrollbar_alerts_for(meta);
        if timestamp_mode != crate::terminal::TimestampMode::Off && !meta.alt_screen {
            let (stamps, prev_mono) = shared.line_timestamps_for(meta);
            frame.line_timestamps = stamps;
            frame.prev_line_mono_ns = prev_mono;
        } else {
            frame.line_timestamps.clear();
            frame.prev_line_mono_ns = None;
        }
        frame.alt_screen = meta.alt_screen;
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

    if fill_around_cells {
        let rows_bottom = origin.y + lh * frame.snap.rows.len() as f32;
        let (top, bottom) = (bounds.top(), bounds.bottom());
        if origin.y > top {
            window.paint_quad(fill(
                Bounds::new(bounds.origin, size(bounds.size.width, origin.y - top)),
                default_fill,
            ));
        }
        if rows_bottom < bottom {
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.origin.x, rows_bottom),
                    size(bounds.size.width, bottom - rows_bottom),
                ),
                default_fill,
            ));
        }
    }
    if fill_around_cells {
        let left = f32::from(bounds.left());
        let right = f32::from(bounds.right());
        for (r, shape) in frame.shapes.iter().enumerate() {
            let y = origin.y + lh * r as f32;
            let spans = shape.bg.iter().map(|q| (q.col, q.cols));
            for (x0, x1) in fill_gaps(left, right, f32::from(origin.x), f32::from(cw), spans) {
                window.paint_quad(fill(
                    Bounds::new(point(px(x0), y), size(px(x1 - x0), lh)),
                    default_fill,
                ));
            }
        }
    }
    // Images placed under the text go over the window fill (painted just above), as before.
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
    for (r, (row, shape)) in frame.snap.rows.iter().zip(&frame.shapes).enumerate() {
        let y = origin.y + lh * r as f32;
        for span in &shape.bg {
            let b = Bounds::new(
                point(origin.x + cw * span.col as f32, y),
                size(cw * span.cols as f32, lh),
            );
            window.paint_quad(fill(b, cell_bg_fill(span.color, bg_alpha)));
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

    // Non-destructive per-line timestamp gutter (Serial tabs; hidden on alt-screen).
    if timestamp_mode != crate::terminal::TimestampMode::Off
        && !frame.alt_screen
        && origin.x > bounds.origin.x + px(PADDING)
    {
        let sep_x = origin.x - px(4.0);
        let sep_color = with_alpha(hsla(theme.foreground), 0.16);
        window.paint_quad(fill(
            Bounds::new(
                point(sep_x, bounds.origin.y),
                size(px(1.0), bounds.size.height),
            ),
            sep_color,
        ));
        let ts_color = with_alpha(hsla(theme.foreground), 0.52);
        let ts_size = px((font_size - 1.5).max(9.0));
        let mut prev_mono = frame.prev_line_mono_ns;
        let text_x = bounds.origin.x + px(PADDING);
        for (r, stamp_opt) in frame.line_timestamps.iter().enumerate() {
            let Some(stamp) = *stamp_opt else {
                continue;
            };
            let label =
                crate::streams::pro::format_timestamp_gutter(timestamp_mode, stamp, prev_mono);
            prev_mono = Some(stamp.mono_ns);
            if label.is_empty() {
                continue;
            }
            let run = TextRun {
                len: label.len(),
                font: font.clone(),
                color: ts_color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let shaped = ts.shape_line(label.into(), ts_size, &[run], None);
            let y = origin.y + lh * r as f32 + ((lh - ts_size) * 0.15).max(px(0.0));
            let _ = shaped.paint(point(text_x, y), lh, window, cx);
        }
    }

    // A thin mark in the left margin at each prompt line (red when failed) plus optional
    // right-aligned duration + exit-status pill when >= 1.0s and non-obstructing.
    let gutter_failed_color = with_alpha(hsla(theme.indexed(9)), 0.95);
    let gutter_ok_color = with_alpha(hsla(theme.foreground), 0.4);
    let pill_font_size = px((font_size - 2.0).max(9.0));
    let pill_bg_failed = with_alpha(hsla(theme.indexed(9)), 0.16);
    let pill_bg_ok = with_alpha(hsla(theme.foreground), 0.08);
    let pill_fg_failed = with_alpha(hsla(theme.indexed(9)), 0.92);
    let pill_fg_ok = with_alpha(hsla(theme.foreground), 0.6);
    let mut pill_style_synced = false;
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
                if !pill_style_synced {
                    frame.duration_pills.sync_style(DurationPillStyleKey {
                        font: font.clone(),
                        pill_font_size_bits: f32_bits(f32::from(pill_font_size)),
                        pill_fg_ok_bits: hsla_bits(pill_fg_ok),
                        pill_fg_failed_bits: hsla_bits(pill_fg_failed),
                        scale_factor_bits: f32_bits(window.scale_factor()),
                    });
                    pill_style_synced = true;
                }
                let pill_w = cw * (cols_needed as f32);
                let pill_x = origin.x + cw * (start_col as f32);
                let pill_bounds = Bounds::new(
                    point(pill_x, row_y + px(1.0)),
                    size(pill_w, (lh - px(2.0)).max(px(1.0))),
                );
                let pill_bg = if gm.failed {
                    pill_bg_failed
                } else {
                    pill_bg_ok
                };
                let pill_fg = if gm.failed {
                    pill_fg_failed
                } else {
                    pill_fg_ok
                };
                window.paint_quad(fill(pill_bounds, pill_bg));
                let shaped = frame.duration_pills.get_or_shape(label, gm.failed, |lbl| {
                    let run = TextRun {
                        len: lbl.len(),
                        font: font.clone(),
                        color: pill_fg,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    ts.shape_line(lbl.to_string().into(), pill_font_size, &[run], None)
                });
                let text_x = pill_x + ((pill_w - shaped.width) * 0.5).max(px(2.0));
                let _ = shaped.paint(point(text_x, row_y + px(1.0)), lh, window, cx);
            }
        }
    }

    let cursor_shown = copy_mode_active || !blinking || blink_on;
    if let Some(c) = frame.snap.cursor.filter(|_| cursor_shown) {
        let x = origin.x + cw * c.col as f32;
        let y = origin.y + lh * c.row as f32;
        let full = Bounds::new(point(x, y), size(cw * c.cols as f32, lh));
        let (color, effective_shape, effective_focused, cursor_text_override) = if copy_mode_active
        {
            let copy_rgb = theme.ansi[11];
            let fg_col = crate::ui::palette::text_on(nekoterm_store::Color::new(
                copy_rgb.r, copy_rgb.g, copy_rgb.b,
            ));
            let fg_rgb = alacritty_terminal::vte::ansi::Rgb {
                r: fg_col.r,
                g: fg_col.g,
                b: fg_col.b,
            };
            (hsla(copy_rgb), CursorShape::Block, true, Some(fg_rgb))
        } else {
            (hsla(theme.cursor), c.shape, focused, None)
        };
        match (effective_shape, effective_focused) {
            (CursorShape::Block, true) => {
                // The whole cell, including the spacer of a wide character, then the glyph in the background colour.
                window.paint_quad(fill(full, color));
                if let Some(row) = frame.snap.rows.get(c.row)
                    && let Some(cell) = row.cells.get(c.col)
                    && !(cell.ch == ' ' && cell.zw_len == 0)
                {
                    let cursor_text_rgb = cursor_text_override
                        .unwrap_or_else(|| theme.cursor_text.unwrap_or(theme.background));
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

    // Quick-Select hints overlay: translucent span highlight + bottom underline + high-contrast
    // hint badge pill clamped within `bounds.right()`.
    if let Some(qs) = &quick_select {
        let accent_rgb = if qs.paste_mode {
            theme.ansi[14]
        } else {
            theme.ansi[11]
        };
        let accent = hsla(accent_rgb);
        let span_fill = with_alpha(accent, 0.22);
        let span_underline = with_alpha(accent, 0.85);
        let badge_fg_col = crate::ui::palette::text_on(nekoterm_store::Color::new(
            accent_rgb.r,
            accent_rgb.g,
            accent_rgb.b,
        ));
        let badge_fg = crate::ui::palette::hsla(badge_fg_col);
        let badge_fg_dim = with_alpha(badge_fg, 0.35);
        let mut badge_font = font.clone();
        badge_font.weight = FontWeight::BOLD;
        let badge_font_size = px((font_size - 1.5).max(10.0));
        let prefix_len = qs.input.len();

        for hint in qs.matching_hints() {
            for sp in &hint.spans {
                if sp.row >= frame.snap.rows.len() {
                    continue;
                }
                let x = origin.x + cw * sp.start_col as f32;
                let y = origin.y + lh * sp.row as f32;
                let w = cw * (sp.end_col.saturating_sub(sp.start_col) + 1) as f32;
                window.paint_quad(fill(Bounds::new(point(x, y), size(w, lh)), span_fill));
                window.paint_quad(fill(
                    Bounds::new(point(x, y + lh - px(1.5)), size(w, px(1.5))),
                    span_underline,
                ));
            }
            if let Some(first) = hint.spans.first()
                && first.row < frame.snap.rows.len()
            {
                let mut runs = Vec::new();
                if prefix_len > 0 && prefix_len < hint.label.len() {
                    runs.push(TextRun {
                        len: prefix_len,
                        font: badge_font.clone(),
                        color: badge_fg_dim,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    });
                    runs.push(TextRun {
                        len: hint.label.len() - prefix_len,
                        font: badge_font.clone(),
                        color: badge_fg,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    });
                } else {
                    runs.push(TextRun {
                        len: hint.label.len(),
                        font: badge_font.clone(),
                        color: badge_fg,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    });
                }
                let shaped = ts.shape_line(hint.label.clone().into(), badge_font_size, &runs, None);
                let pad_x = px(4.0);
                let badge_w = (shaped.width + pad_x * 2.0).max(cw);
                let badge_h = (lh - px(1.0)).max(px(12.0));
                let raw_x = origin.x + cw * first.start_col as f32;
                let max_x = (bounds.right() - badge_w - px(2.0)).max(bounds.left());
                let badge_x = raw_x.min(max_x);
                let badge_y = origin.y + lh * first.row as f32;
                window.paint_quad(
                    fill(
                        Bounds::new(point(badge_x, badge_y), size(badge_w, badge_h)),
                        accent,
                    )
                    .corner_radii(px(3.0)),
                );
                let _ = shaped.paint(point(badge_x + pad_x, badge_y), badge_h, window, cx);
            }
        }
    }

    // Hovered link underline (Ctrl/Cmd + hover over OSC 8 or plain/wrapped URL).
    let link_mod = link_modifier_active(&window.modifiers());
    // The frame being painted shows the viewport at `frame.snap.display_offset`.
    let output_arrived = hovered_link.is_some()
        && LinkStamp {
            grid_gen: shared.grid_gen.load(std::sync::atomic::Ordering::Acquire),
            display_offset: frame.snap.display_offset,
        } != hovered_link_stamp;
    if let Some(hl) = hovered_link
        .as_ref()
        .filter(|_| link_mod && !output_arrived)
    {
        for (r, cols) in &hl.spans {
            if let Some(row) = frame.snap.rows.get(*r) {
                let fg = row
                    .cells
                    .get(*cols.start())
                    .map_or(theme.foreground, |c| c.style.fg);
                let b = Bounds::new(
                    point(
                        origin.x + cw * *cols.start() as f32,
                        origin.y + lh * *r as f32 + lh - px(1.5),
                    ),
                    size(cw * (cols.end() - cols.start() + 1) as f32, px(1.0)),
                );
                window.paint_quad(fill(b, hsla(fg)));
            }
        }
    }

    // Slim overlay scrollbar and overview ticks (find matches, OSC 133 marks, trigger alerts)
    // on the right edge when scrollback exists.
    if frame.snap.history_size > 0
        && let Some(geom) = scrollbar_geometry(
            f32::from(bounds.size.height),
            frame.snap.rows.len(),
            frame.snap.history_size,
            frame.snap.display_offset,
        )
    {
        let show_thumb = scrollbar_visible(
            frame.snap.history_size,
            frame.snap.display_offset,
            scrollbar_hover,
            scrollbar_dragging,
            scrollbar_recent,
        );
        let oldest_stable_row = frame
            .snap
            .first_stable_row
            .saturating_add(frame.snap.display_offset as i64)
            .saturating_sub(frame.snap.history_size as i64);
        let total_lines = frame
            .snap
            .history_size
            .saturating_add(frame.snap.rows.len());
        let ticks = {
            let v = view.read(cx);
            let (find_matches, find_current) = v.find_scrollbar_spans();
            compute_scrollbar_ticks(
                geom.track_height,
                oldest_stable_row,
                total_lines,
                frame.alt_screen,
                &frame.scrollbar_marks,
                &frame.scrollbar_alerts,
                find_matches,
                find_current,
            )
        };
        if show_thumb || !ticks.is_empty() {
            let track_x = bounds.right() - px(SCROLLBAR_WIDTH) - px(SCROLLBAR_MARGIN);
            let track_top = bounds.top() + px(SCROLLBAR_MARGIN);
            if show_thumb && (scrollbar_hover || scrollbar_dragging) {
                let track_b = Bounds::new(
                    point(track_x, track_top),
                    size(px(SCROLLBAR_WIDTH), px(geom.track_height)),
                );
                window.paint_quad(
                    fill(track_b, with_alpha(hsla(theme.foreground), 0.08))
                        .corner_radii(px(SCROLLBAR_WIDTH / 2.0)),
                );
            }
            // Overview ticks sit underneath the semi-transparent thumb.
            for tick in &ticks {
                let tick_color = match tick.kind {
                    ScrollbarTickKind::PromptOk => with_alpha(hsla(theme.foreground), 0.30),
                    ScrollbarTickKind::PromptFailed => with_alpha(hsla(theme.indexed(9)), 0.85),
                    ScrollbarTickKind::TriggerAlert => with_alpha(hsla(theme.indexed(13)), 0.85),
                    ScrollbarTickKind::FindMatch => with_alpha(hsla(theme.indexed(3)), 0.80),
                    ScrollbarTickKind::FindCurrent => with_alpha(hsla(theme.indexed(11)), 0.95),
                };
                let tick_b = Bounds::new(
                    point(track_x, track_top + px(tick.y)),
                    size(px(SCROLLBAR_WIDTH), px(tick.height)),
                );
                window.paint_quad(fill(tick_b, tick_color));
            }
            if show_thumb {
                let thumb_alpha = if scrollbar_dragging {
                    0.65
                } else if scrollbar_hover {
                    0.50
                } else {
                    0.30
                };
                let thumb_b = Bounds::new(
                    point(track_x, track_top + px(geom.thumb_top)),
                    size(px(SCROLLBAR_WIDTH), px(geom.thumb_height)),
                );
                window.paint_quad(
                    fill(thumb_b, with_alpha(hsla(theme.foreground), thumb_alpha))
                        .corner_radii(px(SCROLLBAR_WIDTH / 2.0)),
                );
            }
        }
    }

    // Visual bell flash overlay (~150 ms).
    let bell_alpha = visual_bell_alpha(bell_at.map(|at| at.elapsed()));
    if bell_alpha > 0.0 {
        window.paint_quad(fill(bounds, with_alpha(hsla(theme.foreground), bell_alpha)));
    }

    if scrollbar_dragging {
        let move_view = view.clone();
        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _window, cx| {
            if phase != gpui::DispatchPhase::Capture {
                return;
            }
            let handled = move_view.update(cx, |v, cx| {
                if v.scrollbar_drag.is_none() {
                    return false;
                }
                v.drag_scrollbar(ev, cx)
            });
            if handled {
                cx.stop_propagation();
            }
        });
        let up_view = view.clone();
        window.on_mouse_event(move |ev: &MouseUpEvent, phase, _window, cx| {
            if phase != gpui::DispatchPhase::Capture || ev.button != MouseButton::Left {
                return;
            }
            let handled = up_view.update(cx, |v, cx| {
                if v.scrollbar_drag.take().is_some() {
                    cx.notify();
                    true
                } else {
                    false
                }
            });
            if handled {
                cx.stop_propagation();
            }
        });
    }

    view.update(cx, |v, cx| {
        if frame.snap.history_size == 0 {
            v.scrollbar_drag = None;
            v.scrollbar_hover = false;
        }
        if !link_mod || output_arrived {
            v.hovered_link = None;
        }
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

/// What dragging in-app files over a terminal means for the highlight (from the cached
/// resolution of the drag, so it costs nothing per mouse move).
fn hover_of_files_drag(d: &crate::files::rows::DragData, cx: &App) -> crate::term_drop::Hover {
    use crate::term_drop::Hover;
    match d.resolve(cx).from {
        crate::files::drag::Place::Local(_) => Hover::LocalItems,
        crate::files::drag::Place::Remote(_) => Hover::RemoteItems,
    }
}

/// Maximum blank rows scanned backwards when probing whether earlier scrollback content exists
/// above `max_lines`. Bounds worst-case work on large sparse scrollbacks.
const MCP_EMPTY_LOOKBACK_LIMIT: usize = 256;

/// Pure grid-level implementation of [`TerminalView::last_command_for_mcp`].
///
/// Decoded terminal cells never contain raw ANSI SGR escapes; dangerous C0/C1 controls and Unicode
/// BiDi/invisible formatting characters are always stripped regardless of `_raw_ansi`.
fn last_command_from_term<T>(
    term: &alacritty_terminal::term::Term<T>,
    shell: &mut crate::shell_state::ShellState,
    max_bytes: usize,
    _raw_ansi: bool,
) -> (bool, Option<i32>, String, bool) {
    let exit_code = shell
        .marks
        .records()
        .iter()
        .rev()
        .find(|r| r.finished())
        .and_then(|r| r.exit);
    let res = shell.last_output_checked(term);
    match res {
        Ok((raw, pre_cut)) => {
            let sanitized = nekoterm_core::mcp::strip_ansi_and_sanitize(&raw);
            let (capped, bytes_cut) = nekoterm_core::mcp::cap_utf8_tail(&sanitized, max_bytes);
            (true, exit_code, capped.to_string(), pre_cut || bytes_cut)
        }
        Err(crate::shell_state::LastOutputMiss::Empty) => (true, exit_code, String::new(), false),
        Err(crate::shell_state::LastOutputMiss::ScrolledOut) => {
            (true, exit_code, String::new(), true)
        }
        Err(_) => (false, None, String::new(), false),
    }
}

/// Pure grid-level implementation of [`TerminalView::read_bounded_output`].
///
/// Scans row emptiness without heap allocation, reconstructs combining characters via
/// `cell.zerowidth()`, bounds empty-row lookback for large sparse scrollbacks, and always strips
/// dangerous control and BiDi/invisible formatting characters regardless of `_raw_ansi`.
fn read_bounded_grid_output<T>(
    term: &alacritty_terminal::term::Term<T>,
    max_lines: usize,
    max_bytes: usize,
    _raw_ansi: bool,
) -> (String, bool, usize) {
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::term::cell::Flags;

    if max_lines == 0 || max_bytes == 0 {
        return (String::new(), false, 0);
    }
    let grid = term.grid();
    let cols = grid.columns();
    let top = grid.topmost_line().0;
    let bottom = grid.bottommost_line().0;

    let row_has_content = |line_idx: i32| -> bool {
        let line = Line(line_idx);
        for c in 0..cols {
            let cell = &grid[line][Column(c)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            if cell.c != ' ' && cell.c != '\0' {
                return true;
            }
            if cell.zerowidth().is_some_and(|zw| !zw.is_empty()) {
                return true;
            }
        }
        false
    };

    let read_row = |line_idx: i32| -> String {
        let line = Line(line_idx);
        let mut row = String::with_capacity(cols);
        for c in 0..cols {
            let cell = &grid[line][Column(c)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            row.push(cell.c);
            if let Some(zw) = cell.zerowidth() {
                for &zc in zw {
                    row.push(zc);
                }
            }
        }
        row.trim_end().to_string()
    };

    // Scan backwards without allocating to skip trailing blank screen rows.
    let mut last_non_empty: Option<i32> = None;
    let mut idx = bottom;
    while idx >= top {
        if row_has_content(idx) {
            last_non_empty = Some(idx);
            break;
        }
        if idx == top {
            break;
        }
        idx -= 1;
    }
    let Some(end_row) = last_non_empty else {
        return (String::new(), false, 0);
    };

    let mut rev_lines: Vec<String> = Vec::with_capacity(max_lines.min(256));
    let mut cur = end_row;
    let mut earlier_row: Option<i32> = None;
    loop {
        rev_lines.push(read_row(cur));
        if cur == top {
            break;
        }
        cur -= 1;
        if rev_lines.len() >= max_lines {
            earlier_row = Some(cur);
            break;
        }
    }

    let mut lines_truncated = false;
    if let Some(mut probe) = earlier_row {
        let mut checked = 0usize;
        loop {
            if row_has_content(probe) {
                lines_truncated = true;
                break;
            }
            checked += 1;
            if probe == top {
                break;
            }
            if checked >= MCP_EMPTY_LOOKBACK_LIMIT {
                // Bounded lookback reached with older scrollback rows remaining above `probe`.
                lines_truncated = true;
                break;
            }
            probe -= 1;
        }
    }

    rev_lines.reverse();
    let joined = rev_lines.join("\n");
    let sanitized = nekoterm_core::mcp::strip_ansi_and_sanitize(&joined);
    let (capped, bytes_truncated) = nekoterm_core::mcp::cap_utf8_tail(&sanitized, max_bytes);
    let lines_returned = if capped.is_empty() {
        0
    } else {
        capped.lines().count()
    };
    (
        capped.to_string(),
        lines_truncated || bytes_truncated,
        lines_returned,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_pane_adds_no_second_fill_behind_a_see_through_terminal() {
        let bg = gpui::hsla(0.6, 0.2, 0.15, 1.0);
        let mut s = TermSettings {
            bg_alpha: 0.8,
            ..TermSettings::default()
        };
        assert_eq!(
            s.host_fill(bg, true).a,
            0.0,
            "the terminal paints its own fill"
        );
        assert_eq!(
            s.host_fill(bg, false).a,
            0.8,
            "connecting: the pane itself is see-through"
        );
        s.bg_alpha = 1.0;
        assert_eq!(s.host_fill(bg, true).a, 1.0);
    }

    #[test]
    fn a_connecting_pane_is_filled_with_the_window_tint_like_a_terminal() {
        let bg = crate::theme::hsla(alacritty_terminal::vte::ansi::Rgb {
            r: 10,
            g: 20,
            b: 30,
        });
        let tint = alacritty_terminal::vte::ansi::Rgb {
            r: 200,
            g: 40,
            b: 40,
        };
        let s = TermSettings {
            bg_alpha: 0.6,
            window_tint: Some(tint),
            ..TermSettings::default()
        };
        let want = crate::theme::hsla(tint);
        let got = s.host_fill(bg, false);
        assert_eq!((got.h, got.s, got.l), (want.h, want.s, want.l));
        assert_eq!(got.a, 0.6);
        let none = TermSettings {
            bg_alpha: 0.6,
            ..TermSettings::default()
        };
        let got = none.host_fill(bg, false);
        assert_eq!((got.h, got.s, got.l), (bg.h, bg.s, bg.l), "no tint: theme");
    }

    #[test]
    fn contrast_assumes_the_window_opacity_only_when_it_matters() {
        let mut s = TermSettings {
            bg_alpha: 0.5,
            ..TermSettings::default()
        };
        assert_eq!(
            s.contrast_bg_alpha(),
            1.0,
            "contrast off: opacity changes restyle nothing"
        );
        s.min_contrast = 4.5;
        assert_eq!(s.contrast_bg_alpha(), 0.5);
        s.bg_alpha = 1.0;
        assert_eq!(s.contrast_bg_alpha(), 1.0);
    }

    #[test]
    fn the_theme_carries_the_tint_only_when_contrast_measures_against_it() {
        use alacritty_terminal::vte::ansi::Rgb;
        let tint = Rgb {
            r: 0xf5,
            g: 0xf5,
            b: 0xf4,
        };
        let mut s = TermSettings {
            bg_alpha: 0.8,
            window_tint: Some(tint),
            ..TermSettings::default()
        };
        assert_eq!(s.contrast_window_tint(), None, "contrast off");
        s.min_contrast = 4.5;
        assert_eq!(s.contrast_window_tint(), Some(tint));
        s.window_tint = None;
        assert_eq!(s.contrast_window_tint(), None);
    }

    #[test]
    fn the_window_fill_leaves_out_coloured_cells() {
        // Padding 4, cells 10 wide, row from 0 to 100: coloured columns 1..3 and 5.
        let gaps = fill_gaps(0.0, 100.0, 4.0, 10.0, [(1, 2), (5, 1)].into_iter());
        assert_eq!(gaps, vec![(0.0, 14.0), (34.0, 54.0), (64.0, 100.0)]);
        // No coloured cells: the whole row; a row all coloured past the edges: nothing.
        assert_eq!(
            fill_gaps(0.0, 100.0, 4.0, 10.0, std::iter::empty()),
            vec![(0.0, 100.0)]
        );
        assert!(fill_gaps(0.0, 100.0, 0.0, 10.0, [(0, 12)].into_iter()).is_empty());
    }

    struct DummySize {
        cols: usize,
        rows: usize,
    }
    impl alacritty_terminal::grid::Dimensions for DummySize {
        fn total_lines(&self) -> usize {
            self.rows
        }
        fn screen_lines(&self) -> usize {
            self.rows
        }
        fn columns(&self) -> usize {
            self.cols
        }
    }

    fn make_test_term(
        cols: usize,
        rows: usize,
        scrollback: usize,
    ) -> alacritty_terminal::term::Term<alacritty_terminal::event::VoidListener> {
        let cfg = alacritty_terminal::term::Config {
            scrolling_history: scrollback,
            ..Default::default()
        };
        alacritty_terminal::term::Term::new(
            cfg,
            &DummySize { cols, rows },
            alacritty_terminal::event::VoidListener,
        )
    }

    #[test]
    fn mcp_read_bounded_grid_output_handles_caps_combining_marks_and_bidi_stripping() {
        let mut term = make_test_term(40, 6, 100);
        let mut proc = alacritty_terminal::vte::ansi::Processor::<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        >::new();
        // Line 1: combining mark (e + acute accent); Line 2: Bidi RLO; Line 3: plain.
        let data = "cafe\u{0301}\r\nab\u{202E}cd\r\nlast-line";
        proc.advance(&mut term, data.as_bytes());

        // Full read: combining mark preserved, Bidi stripped even with raw_ansi = true.
        let (text, truncated, lines) = read_bounded_grid_output(&term, 10, 4096, true);
        assert!(!truncated);
        assert_eq!(lines, 3);
        assert!(
            text.contains("cafe\u{0301}"),
            "combining mark kept: {text:?}"
        );
        assert!(
            !text.contains('\u{202E}'),
            "bidi must be stripped: {text:?}"
        );
        assert!(text.contains("abcd"), "{text:?}");
        assert!(text.ends_with("last-line"), "{text:?}");

        // Line cap truncates from top and sets truncated = true.
        let (tail_text, truncated_lines, line_count) =
            read_bounded_grid_output(&term, 2, 4096, false);
        assert!(truncated_lines);
        assert_eq!(line_count, 2);
        assert_eq!(tail_text, "abcd\nlast-line");

        // Byte cap truncates safely on UTF-8 boundary and sets truncated = true.
        let (byte_text, truncated_bytes, _) = read_bounded_grid_output(&term, 10, 9, false);
        assert!(truncated_bytes);
        assert_eq!(byte_text, "last-line");
    }

    #[test]
    fn mcp_read_bounded_grid_output_handles_large_sparse_scrollback_bounded() {
        let mut term = make_test_term(40, 10, 2000);
        let mut proc = alacritty_terminal::vte::ansi::Processor::<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        >::new();
        proc.advance(&mut term, b"first-row\r\n");
        for _ in 0..1500 {
            proc.advance(&mut term, b"\r\n");
        }
        proc.advance(&mut term, b"bottom-row");

        let started = std::time::Instant::now();
        let (text, truncated, lines) = read_bounded_grid_output(&term, 5, 4096, false);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "sparse scan must be fast: {:?}",
            started.elapsed()
        );
        assert!(truncated, "earlier scrollback exists above max_lines");
        assert!(text.ends_with("bottom-row"), "{text:?}");
        assert!(lines <= 5);
    }

    #[test]
    fn mcp_last_command_from_term_reports_osc133_marks_exit_code_and_no_mark_fallback() {
        let mut term = make_test_term(80, 10, 100);
        let mut shell = crate::shell_state::ShellState::default();

        // No marks yet -> has_mark = false.
        let (has_mark, exit_code, text, truncated) =
            last_command_from_term(&term, &mut shell, 4096, false);
        assert!(!has_mark);
        assert_eq!(exit_code, None);
        assert!(text.is_empty());
        assert!(!truncated);

        // Feed a complete OSC 133 command block with exit code 42 and Bidi text.
        let mut proc = alacritty_terminal::vte::ansi::Processor::<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        >::new();
        let mut scanner = nekoterm_core::shell_integration::OscScanner::new("localhost");
        let stream = concat!(
            "\x1b]133;A\x07$ ",
            "\x1b]133;B\x07fail-cmd\r\n",
            "\x1b]133;C\x07out\u{202E}put-line\r\n",
            "\x1b]133;D;42\x07",
            "\x1b]133;A\x07$ ",
        );
        crate::shell_state::feed(
            &mut proc,
            &mut scanner,
            &mut term,
            stream.as_bytes(),
            |t, ev| {
                if let nekoterm_core::shell_integration::ShellEvent::Mark { kind, exit } = ev {
                    shell.mark(t, kind, exit);
                }
            },
        );

        let (has_mark, exit_code, text, truncated) =
            last_command_from_term(&term, &mut shell, 4096, true);
        assert!(has_mark);
        assert_eq!(exit_code, Some(42));
        assert!(
            !text.contains('\u{202E}'),
            "bidi must be stripped: {text:?}"
        );
        assert!(text.contains("output-line"), "{text:?}");
        assert!(!truncated);
    }

    #[test]
    fn coloured_cell_backgrounds_follow_the_window_opacity() {
        // Seen under tmux: cells with their own background stayed solid in a see-through window.
        let c = gpui::hsla(0.3, 0.5, 0.2, 1.0);
        assert_eq!(cell_bg_fill(c, 0.6).a, 0.6);
        assert_eq!(
            cell_bg_fill(c, 1.0).a,
            1.0,
            "a solid window keeps them solid"
        );
        let faint = gpui::hsla(0.3, 0.5, 0.2, 0.4);
        assert_eq!(
            cell_bg_fill(faint, 0.6).a,
            0.4,
            "never more opaque than the colour itself"
        );
        assert_eq!(cell_bg_fill(c, 0.6).h, c.h);
    }

    /// D-3: the row snapshot taken under the terminal lock shares the hyperlink text of the
    /// cells; it does not copy the URI of every linked cell on screen.
    #[test]
    fn link_row_snapshot_does_not_copy_uris_under_the_lock() {
        use alacritty_terminal::term::cell::{Cell, Hyperlink};
        let link = Hyperlink::new(Some("id"), "https://example.com/a".to_string());
        let mut row = alacritty_terminal::grid::Row::<Cell>::new(8);
        for c in 0..8 {
            row[alacritty_terminal::index::Column(c)].set_hyperlink(Some(link.clone()));
        }
        let snap = grid_link_row(&row, 8);
        let src = link.uri().as_ptr();
        for c in 0..8 {
            use crate::term_menu::LinkRowSource;
            let got = snap.cell_hyperlink(c).expect("linked");
            assert_eq!(got, link.uri());
            assert_eq!(got.as_ptr(), src, "cell {c} copied the URI");
        }
    }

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
    fn ended_banner_uses_custom_close_pane_binding_and_omits_when_unbound() {
        let mut o = std::collections::BTreeMap::new();
        o.insert("close_pane".to_string(), "ctrl-alt-k".to_string());
        let custom = crate::actions::Keymap::from_overrides(&o);
        let key = custom.label(&crate::actions::Action::ClosePane);
        let msg = ended_banner_text(&SessionEnd::Exited(1), key.as_deref());
        assert!(msg.contains("Ctrl+Alt+K to close this pane."), "{msg}");
        assert!(!msg.contains("Ctrl+Shift+X"), "{msg}");

        let plain = ended_banner_text(&SessionEnd::Exited(1), None);
        assert_eq!(
            plain,
            "[process exited with status 1]  Press Enter to restart."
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
        s.cursor_blink = true;
        s.scrollback_lines = 123;
        s.osc52 = crate::osc52::Osc52Mode::Off;
        assert_eq!(
            s.emu(),
            EmuOptions {
                scrollback_lines: 123,
                cursor_shape: CursorShape::Beam,
                cursor_blink: true,
                osc52: crate::osc52::Osc52Mode::Off,
            }
        );
        assert_eq!(
            s.emu().config().osc52,
            alacritty_terminal::term::Osc52::Disabled
        );
        s.cursor_style = S::Underline;
        assert_eq!(s.emu().cursor_shape, CursorShape::Underline);
        assert!(s.emu().config().default_cursor_style.blinking);
        // The scrollback is capped.
        assert_eq!(
            EmuOptions {
                scrollback_lines: usize::MAX,
                cursor_shape: CursorShape::Block,
                cursor_blink: false,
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
            links: Vec::new(),
            wrapped: false,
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
            blinking: false,
        });
        assert_eq!(can_place_duration_badge(Some(&row), cur, 0, 40, 8), None);
        // Non-blank text in the right columns suppresses the badge.
        row[35].ch = 'x';
        assert_eq!(can_place_duration_badge(Some(&row), None, 0, 40, 8), None);
        assert_eq!(duration_pill_text(false, Some(0), "1.2s"), "✓ 1.2s");
        assert_eq!(duration_pill_text(true, Some(2), "3.4s"), "✗ 2 · 3.4s");
    }

    #[test]
    fn wheel_scrolls_history_on_an_ended_pane_left_in_mouse_mode() {
        // A program that died in mouse-reporting / alternate-scroll mode leaves those bits set.
        let left = TermMode::MOUSE_REPORT_CLICK
            | TermMode::SGR_MOUSE
            | TermMode::ALT_SCREEN
            | TermMode::ALTERNATE_SCROLL;
        assert_eq!(
            mouse::wheel_action(effective_mode(left, false), false),
            Wheel::Report,
            "while running the program owns the wheel"
        );
        let ended = effective_mode(left, true);
        assert_eq!(mouse::wheel_action(ended, false), Wheel::Scrollback);
        assert!(!mouse::reporting(ended, false));
        assert!(sticky_prompt_allowed(false, ended));
        let ctrl = gpui::Modifiers {
            control: true,
            ..Default::default()
        };
        assert_eq!(
            link_gesture_active(ended, &ctrl),
            link_modifier_active(&ctrl)
        );
        // Bits that are not the dead program's keep their meaning.
        let kept = effective_mode(
            left | TermMode::APP_CURSOR | TermMode::BRACKETED_PASTE,
            true,
        );
        assert!(kept.contains(TermMode::APP_CURSOR | TermMode::BRACKETED_PASTE));
        // The alternate screen stays: the grid is still the dead program's screen.
        assert!(ended.contains(TermMode::ALT_SCREEN));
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
            links: Vec::new(),
            wrapped: false,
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
    fn apply_row_highlights_blank_ascii_and_wide_combining_parity() {
        use alacritty_terminal::vte::ansi::Rgb;
        use nekoterm_store::triggers::{TriggerMatcher, TriggerRule};

        assert_eq!(BLANK_SPACES.len(), 256);

        let base_fg = Rgb {
            r: 200,
            g: 200,
            b: 200,
        };
        let base_bg = Rgb { r: 0, g: 0, b: 0 };
        let style = crate::runs::TextStyle {
            fg: base_fg,
            bold: false,
            italic: false,
            underline: Underline::None,
            underline_color: None,
            strike: false,
        };

        // Reference O(matches * cols) implementation for parity checks.
        let reference =
            |row: &crate::snapshot::RowView, triggers: &TriggerMatcher| -> Option<Vec<CellView>> {
                if !triggers.has_highlights() {
                    return None;
                }
                let mut line = String::new();
                let mut ranges = Vec::new();
                for (col, cell) in row.cells.iter().enumerate() {
                    if cell.width == 0 {
                        continue;
                    }
                    let start = line.len();
                    line.push(cell.ch);
                    line.extend(cell.zerowidth(&row.zw));
                    ranges.push((col, start..line.len()));
                }
                let spans = triggers.highlight_spans(&line);
                if spans.is_empty() {
                    return None;
                }
                let to_rgb = |c: nekoterm_store::Color| Rgb {
                    r: c.r,
                    g: c.g,
                    b: c.b,
                };
                let mut cells = row.cells.clone();
                for span in spans {
                    let fg = span.fg.map(to_rgb);
                    let bg = span.bg.map(to_rgb);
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
            };

        let rules = vec![
            TriggerRule {
                id: "r1".into(),
                name: "Err".into(),
                enabled: true,
                pattern: "ERROR".into(),
                is_regex: false,
                case_sensitive: false,
                highlight_fg: Some("#ff1122".into()),
                highlight_bg: Some("#331100".into()),
                notify: false,
                bell: false,
            },
            TriggerRule {
                id: "r2".into(),
                name: "CJK".into(),
                enabled: true,
                pattern: "日本".into(),
                is_regex: false,
                case_sensitive: true,
                highlight_fg: Some("#00ff88".into()),
                highlight_bg: Some("#112233".into()),
                notify: false,
                bell: false,
            },
            TriggerRule {
                id: "r3".into(),
                name: "Combining".into(),
                enabled: true,
                pattern: "e\u{0301}!".into(),
                is_regex: false,
                case_sensitive: true,
                highlight_fg: Some("#ffff00".into()),
                highlight_bg: None,
                notify: false,
                bell: false,
            },
        ];
        let matcher = TriggerMatcher::compile(&rules);

        // 1. All-blank row with non-space triggers -> None (zero-alloc fast path).
        let blank_row = crate::snapshot::RowView {
            cells: vec![CellView::new(' ', 1, style, base_bg); 80],
            zw: Vec::new(),
            links: Vec::new(),
            wrapped: false,
            generation: 1,
        };
        assert_eq!(
            apply_row_highlights(&blank_row, &matcher),
            reference(&blank_row, &matcher)
        );
        assert!(apply_row_highlights(&blank_row, &matcher).is_none());

        // 2. All-blank row with explicit whitespace regex still matches identically.
        let space_matcher = TriggerMatcher::compile(&[TriggerRule {
            id: "ws".into(),
            name: "Spaces".into(),
            enabled: true,
            pattern: "^ {4}".into(),
            is_regex: true,
            case_sensitive: true,
            highlight_fg: None,
            highlight_bg: Some("#102030".into()),
            notify: false,
            bell: false,
        }]);
        assert_eq!(
            apply_row_highlights(&blank_row, &space_matcher),
            reference(&blank_row, &space_matcher)
        );
        assert!(apply_row_highlights(&blank_row, &space_matcher).is_some());

        // 3. Pure ASCII 1:1 row with multiple matches.
        let ascii_row = crate::snapshot::RowView {
            cells: "prefix error mid ERROR end"
                .chars()
                .map(|c| CellView::new(c, 1, style, base_bg))
                .collect(),
            zw: Vec::new(),
            links: Vec::new(),
            wrapped: false,
            generation: 2,
        };
        assert_eq!(
            apply_row_highlights(&ascii_row, &matcher),
            reference(&ascii_row, &matcher)
        );

        // 4. Mixed wide CJK (width 2 + spacer width 0), combining mark (zw), and ASCII.
        let mut cells = Vec::new();
        let mut zw = Vec::new();
        cells.push(CellView::new('a', 1, style, base_bg));
        cells.push(CellView::new('日', 2, style, base_bg));
        cells.push(CellView::new(' ', 0, style, base_bg)); // spacer
        cells.push(CellView::new('本', 2, style, base_bg));
        cells.push(CellView::new(' ', 0, style, base_bg)); // spacer
        cells.push(CellView::new(' ', 1, style, base_bg));
        let mut combining = CellView::new('e', 1, style, base_bg);
        combining.zw_start = zw.len() as u32;
        combining.zw_len = 1;
        zw.push('\u{0301}');
        cells.push(combining);
        cells.push(CellView::new('!', 1, style, base_bg));
        for ch in " ERROR".chars() {
            cells.push(CellView::new(ch, 1, style, base_bg));
        }
        let mixed_row = crate::snapshot::RowView {
            cells,
            zw,
            links: Vec::new(),
            wrapped: false,
            generation: 3,
        };
        let got = apply_row_highlights(&mixed_row, &matcher).expect("mixed matched");
        let exp = reference(&mixed_row, &matcher).expect("ref matched");
        assert_eq!(got, exp);
        // Verify wide-char spacer background propagation specifically.
        assert_eq!(
            got[2].bg,
            Rgb {
                r: 0x11,
                g: 0x22,
                b: 0x33
            }
        );
        assert_eq!(
            got[4].bg,
            Rgb {
                r: 0x11,
                g: 0x22,
                b: 0x33
            }
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn duration_pill_cache_hits_invalidates_on_style_and_bounds_entries(
        cx: &mut gpui::TestAppContext,
    ) {
        let visual = cx.add_empty_window();
        visual.update(|window, _| {
            let ts = window.text_system().clone();
            let font = gpui::font("monospace");
            let ok_fg = with_alpha(hsla(Theme::default().foreground), 0.6);
            let fail_fg = with_alpha(hsla(Theme::default().indexed(9)), 0.92);
            let base_key = DurationPillStyleKey {
                font: font.clone(),
                pill_font_size_bits: f32_bits(12.0),
                pill_fg_ok_bits: hsla_bits(ok_fg),
                pill_fg_failed_bits: hsla_bits(fail_fg),
                scale_factor_bits: f32_bits(1.0),
            };
            let shape = |lbl: &str, color: gpui::Hsla| {
                let run = TextRun {
                    len: lbl.len(),
                    font: font.clone(),
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                ts.shape_line(lbl.to_string().into(), px(12.0), &[run], None)
            };

            let mut cache = DurationPillCache::default();
            cache.sync_style(base_key.clone());

            let _ = cache.get_or_shape("✓ 1.2s".into(), false, |l| shape(l, ok_fg));
            assert_eq!(cache.shape_count, 1);
            // Second lookup with same (label, failed) hits cache without reshaping.
            let _ = cache.get_or_shape("✓ 1.2s".into(), false, |l| shape(l, ok_fg));
            assert_eq!(cache.shape_count, 1);

            // Different failed flag for the same label does not collide.
            let _ = cache.get_or_shape("✓ 1.2s".into(), true, |l| shape(l, fail_fg));
            assert_eq!(cache.shape_count, 2);

            // Style change (scale factor, font size, or colour) clears cached pills.
            let mut dpi_key = base_key.clone();
            dpi_key.scale_factor_bits = f32_bits(2.0);
            cache.sync_style(dpi_key);
            assert!(cache.entries.is_empty());
            let _ = cache.get_or_shape("✓ 1.2s".into(), false, |l| shape(l, ok_fg));
            assert_eq!(cache.shape_count, 3);

            // Changing ok/failed foreground colour also invalidates.
            let mut color_key = base_key.clone();
            color_key.pill_fg_ok_bits = hsla_bits(gpui::red());
            cache.sync_style(color_key);
            assert!(cache.entries.is_empty());

            // Cache stays bounded at DURATION_PILL_CACHE_MAX.
            for i in 0..(DURATION_PILL_CACHE_MAX + 16) {
                let _ = cache.get_or_shape(format!("✓ {i}.0s"), false, |l| shape(l, ok_fg));
            }
            assert!(cache.entries.len() <= DURATION_PILL_CACHE_MAX);
        });
    }

    #[test]
    fn trigger_rate_limiter_keys_by_rule_id_and_caps_burst_to_four() {
        let mut limiter = TriggerRateLimiter::default();
        let t0 = Instant::now();
        // Distinct rule_ids are allowed up to 4 per 2s window, even if they share a display name.
        assert!(limiter.allow("id-1", t0).is_some());
        assert!(
            limiter
                .allow("id-1", t0 + std::time::Duration::from_millis(500))
                .is_none()
        );
        assert!(
            limiter
                .allow("id-2", t0 + std::time::Duration::from_millis(10))
                .is_some()
        );
        assert!(
            limiter
                .allow("id-3", t0 + std::time::Duration::from_millis(20))
                .is_some()
        );
        assert!(
            limiter
                .allow("id-4", t0 + std::time::Duration::from_millis(30))
                .is_some()
        );
        // 5th distinct rule within 2s is capped by the cross-rule burst limit.
        assert!(
            limiter
                .allow("id-5", t0 + std::time::Duration::from_millis(40))
                .is_none()
        );
        // After the 2s window passes, alerts are allowed again as older entries expire.
        assert!(limiter.allow("id-5", t0 + TRIGGER_ALERT_COOLDOWN).is_some());
        assert!(
            limiter
                .allow(
                    "id-1",
                    t0 + TRIGGER_ALERT_COOLDOWN + std::time::Duration::from_millis(10)
                )
                .is_some()
        );
    }

    #[test]
    fn trigger_rate_limiter_counts_what_it_refused_for_the_next_alert() {
        let mut limiter = TriggerRateLimiter::default();
        let t0 = Instant::now();
        assert_eq!(limiter.allow("a", t0), Some(0));
        assert_eq!(
            limiter.allow("a", t0 + std::time::Duration::from_millis(10)),
            None
        );
        assert_eq!(
            limiter.allow("a", t0 + std::time::Duration::from_millis(20)),
            None
        );
        assert_eq!(limiter.allow("a", t0 + TRIGGER_ALERT_COOLDOWN), Some(2));
        assert_eq!(
            limiter.allow("a", t0 + TRIGGER_ALERT_COOLDOWN * 2),
            Some(0),
            "the count starts again after it was shown"
        );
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

    #[test]
    fn scrollbar_geometry_computes_thumb_and_clamps_drag_offsets() {
        assert_eq!(scrollbar_geometry(400.0, 24, 0, 0), None);
        assert_eq!(scrollbar_geometry(400.0, 0, 100, 0), None);
        assert_eq!(scrollbar_geometry(0.0, 24, 100, 0), None);

        // 24 screen lines + 76 history = 100 total; track = 400 - 4 = 396.
        // thumb_height = 396 * 0.24 = 95.04.
        let at_bottom = scrollbar_geometry(400.0, 24, 76, 0).expect("geom");
        assert!((at_bottom.track_height - 396.0).abs() < 0.01);
        assert!((at_bottom.thumb_height - 95.04).abs() < 0.01);
        assert!(
            (at_bottom.thumb_top - (at_bottom.track_height - at_bottom.thumb_height)).abs() < 0.01,
            "display_offset 0 sits at the bottom"
        );

        let at_top = scrollbar_geometry(400.0, 24, 76, 76).expect("geom");
        assert!((at_top.thumb_top - 0.0).abs() < 0.01);

        let at_mid = scrollbar_geometry(400.0, 24, 76, 38).expect("geom");
        let travel = at_mid.track_height - at_mid.thumb_height;
        assert!((at_mid.thumb_top - travel * 0.5).abs() < 0.01);

        // Drag-to-offset mapping clamps cleanly at both ends.
        assert_eq!(scrollbar_offset_for_thumb_top(at_bottom, 76, -50.0), 76);
        assert_eq!(scrollbar_offset_for_thumb_top(at_bottom, 76, 9999.0), 0);
        assert_eq!(
            scrollbar_offset_for_thumb_top(at_bottom, 76, travel * 0.5),
            38
        );

        // Huge history enforces minimum thumb height.
        let huge = scrollbar_geometry(400.0, 24, 100_000, 50_000).expect("geom");
        assert_eq!(huge.thumb_height, SCROLLBAR_MIN_THUMB);
    }

    #[test]
    fn scrollbar_visibility_requires_history_and_activity() {
        assert!(!scrollbar_visible(0, 0, true, true, true));
        assert!(!scrollbar_visible(50, 0, false, false, false));
        assert!(scrollbar_visible(50, 1, false, false, false));
        assert!(scrollbar_visible(50, 0, true, false, false));
        assert!(scrollbar_visible(50, 0, false, true, false));
        assert!(scrollbar_visible(50, 0, false, false, true));
    }

    #[test]
    fn compute_scrollbar_ticks_coalesces_by_priority_bounds_density_and_respects_alt_screen() {
        use crate::shell_state::ScrollbarPromptMark;
        use nekoterm_term_core::find::{Pos, Span};

        let span = |row: i64| Span {
            start: Pos { row, col: 0 },
            end: Pos { row, col: 3 },
        };

        // Degenerate geometry / empty inputs produce nothing.
        assert!(compute_scrollbar_ticks(0.0, 0, 100, false, &[], &[], &[], None).is_empty());
        assert!(compute_scrollbar_ticks(200.0, 0, 0, false, &[], &[], &[], None).is_empty());

        // Same row has all five kinds: highest priority (FindCurrent) wins the bucket.
        let marks = [
            ScrollbarPromptMark {
                prompt_line: 10,
                failed: false,
                finished: true,
            },
            ScrollbarPromptMark {
                prompt_line: 10,
                failed: true,
                finished: true,
            },
            ScrollbarPromptMark {
                prompt_line: 90,
                failed: false,
                finished: true,
            },
        ];
        let alerts = [10, 50];
        let matches = [span(10), span(30)];
        let ticks =
            compute_scrollbar_ticks(200.0, 0, 100, false, &marks, &alerts, &matches, Some(0));
        assert_eq!(ticks.len(), 4);
        assert_eq!(ticks[0].kind, ScrollbarTickKind::FindCurrent);
        assert_eq!(ticks[0].height, 3.0);
        assert_eq!(ticks[1].kind, ScrollbarTickKind::FindMatch);
        assert_eq!(ticks[2].kind, ScrollbarTickKind::TriggerAlert);
        assert_eq!(ticks[3].kind, ScrollbarTickKind::PromptOk);

        // Priority check without FindCurrent: FindMatch > TriggerAlert > PromptFailed > PromptOk.
        let p_ticks = compute_scrollbar_ticks(200.0, 0, 100, false, &marks[..2], &[10], &[], None);
        assert_eq!(p_ticks.len(), 1);
        assert_eq!(p_ticks[0].kind, ScrollbarTickKind::TriggerAlert);

        let pm_only = compute_scrollbar_ticks(200.0, 0, 100, false, &marks[..2], &[], &[], None);
        assert_eq!(pm_only.len(), 1);
        assert_eq!(pm_only[0].kind, ScrollbarTickKind::PromptFailed);

        // Alternate screen suppresses primary-grid prompt marks and trigger alerts.
        let alt_ticks =
            compute_scrollbar_ticks(200.0, 0, 100, true, &marks, &alerts, &matches, Some(1));
        assert_eq!(alt_ticks.len(), 2);
        assert_eq!(alt_ticks[0].kind, ScrollbarTickKind::FindMatch);
        assert_eq!(alt_ticks[1].kind, ScrollbarTickKind::FindCurrent);

        // 10,000 matches coalesce strictly into <= track_height / 2 buckets (bounded quads).
        let huge: Vec<Span> = (0..10_000).map(span).collect();
        let coalesced =
            compute_scrollbar_ticks(200.0, 0, 10_000, false, &[], &[], &huge, Some(5_000));
        assert!(coalesced.len() <= 100, "got {} ticks", coalesced.len());
        assert!(
            coalesced
                .iter()
                .any(|t| t.kind == ScrollbarTickKind::FindCurrent)
        );
        for t in &coalesced {
            assert!(t.y >= 0.0 && t.y + t.height <= 200.0, "{t:?}");
        }
    }

    #[test]
    fn effective_font_size_combines_and_clamps() {
        assert_eq!(effective_font_size(14.0, 0.0), 14.0);
        assert_eq!(effective_font_size(14.0, 3.0), 17.0);
        assert_eq!(effective_font_size(14.0, -20.0), 6.0);
        assert_eq!(effective_font_size(14.0, 100.0), 72.0);
        assert_eq!(effective_font_size(14.0, f32::NAN), 14.0);
    }

    #[test]
    fn visual_bell_decays_after_duration() {
        use std::time::Duration;
        assert_eq!(visual_bell_alpha_for(None, false), 0.0);
        assert!(visual_bell_alpha_for(Some(Duration::ZERO), false) > 0.0);
        assert!(visual_bell_alpha_for(Some(Duration::from_millis(149)), false) > 0.0);
        assert_eq!(visual_bell_alpha_for(Some(BELL_FLASH_DURATION), false), 0.0);
        assert_eq!(
            visual_bell_alpha_for(Some(Duration::from_secs(1)), false),
            0.0
        );
        assert_eq!(visual_bell_alpha_for(Some(Duration::ZERO), true), 0.0);
    }

    #[test]
    fn bell_setting_matches_registry_and_defaults_to_visual() {
        use nekoterm_store::settings::AppSettings;
        use nekoterm_store::settings_registry::{Kind, find};
        let mut s = AppSettings::default();
        assert_eq!(bell_chosen(&s), BellMode::Visual);
        s.extra.insert(BELL_KEY.into(), "off".into());
        assert_eq!(bell_chosen(&s), BellMode::Off);
        s.extra.insert(BELL_KEY.into(), "audible".into());
        assert_eq!(bell_chosen(&s), BellMode::Audible);
        s.extra.insert(BELL_KEY.into(), "unknown".into());
        assert_eq!(bell_chosen(&s), BellMode::Visual);

        let info = find(BELL_KEY).expect("ui.bell registered");
        let Kind::Choice(choices) = &info.kind else {
            panic!("ui.bell must be a choice");
        };
        let words: Vec<&str> = choices.iter().map(|c| c.value).collect();
        assert_eq!(words, ["off", "visual", "audible"]);
        for w in words {
            assert_eq!(serialize_bell(parse_bell(w)), w);
        }
    }

    #[test]
    fn cursor_blink_honors_setting_and_emulator_override() {
        assert!(!cursor_blinking_for(false, false, false));
        assert!(!cursor_blinking_for(false, true, false));
        assert!(!cursor_blinking_for(true, false, false));
        assert!(cursor_blinking_for(true, true, false));
        assert!(!cursor_blinking_for(true, true, true));
    }

    #[test]
    fn link_modifier_matches_platform() {
        assert!(link_modifier_for_os(false, true, false, false));
        assert!(!link_modifier_for_os(false, true, false, true));
        assert!(!link_modifier_for_os(false, false, true, false));
        assert!(link_modifier_for_os(true, false, true, false));
        assert!(!link_modifier_for_os(true, false, true, true));

        assert!(link_modifier_held(true, false, false));
        assert!(!link_modifier_held(true, false, true));
        assert!(!link_modifier_held(false, false, false));
        assert_eq!(link_modifier_held(false, true, false), IS_MACOS);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn hidden_notice_and_lifecycle_inband_and_scroll_sync(cx: &mut gpui::TestAppContext) {
        use crate::session::{Connected, EventSource, Session, SessionEvent};
        use gpui::AppContext as _;
        use nekoterm_core::inband::{Collision, DirSink, FileMeta, FileSink, SinkOpen};
        use std::sync::atomic::Ordering::SeqCst;

        struct NoopSession;
        impl Session for NoopSession {
            fn write(&self, _data: &[u8]) {}
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
        }
        struct ChanEvents(std::sync::mpsc::Receiver<SessionEvent>);
        impl EventSource for ChanEvents {
            fn recv(&mut self) -> Option<SessionEvent> {
                self.0.recv().ok()
            }
        }
        struct Host {
            view: Entity<TerminalView>,
        }
        impl Render for Host {
            fn render(
                &mut self,
                _w: &mut gpui::Window,
                _cx: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                div().size_full().child(self.view.clone())
            }
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let view = cx.update(|app| {
            app.new(|cx| {
                TerminalView::from_connected_with(
                    TermSettings::default(),
                    Arc::new(Theme::default()),
                    "view-test".into(),
                    Connected {
                        session: Arc::new(NoopSession),
                        events: Box::new(ChanEvents(rx)),
                    },
                    None,
                    40,
                    5,
                    cx,
                )
            })
        });
        let v2 = view.clone();
        let (_, vcx) = cx.add_window_view(move |_, _| Host { view: v2 });

        let scroll_events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let scroll_events2 = scroll_events.clone();
        let notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let notices2 = notices.clone();
        let _sub = vcx.update(|_, app| {
            app.subscribe(&view, move |_, ev, _| match ev {
                ViewEvent::ScrollChanged => {
                    scroll_events2.fetch_add(1, SeqCst);
                }
                ViewEvent::Notice(n) => {
                    notices2.lock().unwrap().push(n.clone());
                }
                _ => {}
            })
        });

        // 1. Hidden tab receives a notice -> delivered via on_wake without setting stream_dirty.
        vcx.update(|_, app| {
            view.update(app, |v, cx| v.set_visible(false, cx));
        });
        tx.send(SessionEvent::Notice("hidden notice".into()))
            .expect("send notice");
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while notices.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
            vcx.run_until_parked();
        }
        assert_eq!(notices.lock().unwrap().as_slice(), ["hidden notice"]);
        let stream_dirty = vcx.update(|_, app| {
            view.read(app)
                .terminal()
                .expect("term")
                .shared
                .stream_dirty
                .load(SeqCst)
        });
        assert!(!stream_dirty, "notice must not arm stream_dirty");

        // 2. Output scrolls back + prompt mark; jump_to_line and apply(scrollback_lines) emit ScrollChanged.
        let mut msg = String::from("\x1b]133;A\x07$ first\r\n\x1b]133;B\x07\x1b]133;C\x07");
        for i in 0..120 {
            msg.push_str(&format!("line {i}\r\n"));
        }
        msg.push_str("\x1b]133;D;0\x07");
        tx.send(SessionEvent::Output(bytes::Bytes::from(msg)))
            .expect("send output");
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while vcx.update(|_, app| {
            view.read(app)
                .terminal()
                .expect("term")
                .shared
                .shell
                .lock()
                .unwrap()
                .marks
                .records()
                .is_empty()
        }) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        let prompt_line = vcx.update(|_, app| {
            view.read(app)
                .terminal()
                .expect("term")
                .shared
                .shell
                .lock()
                .unwrap()
                .marks
                .records()[0]
                .prompt
                .line
        });
        let before_scroll = scroll_events.load(SeqCst);
        vcx.update(|_, app| {
            view.update(app, |v, cx| {
                assert!(v.jump_to_line(prompt_line, cx));
            });
        });
        vcx.run_until_parked();
        assert!(
            scroll_events.load(SeqCst) > before_scroll,
            "jump_to_line must sync_scroll_event"
        );

        // Shrink scrollback_lines via apply -> trims history, clamps offset, marks find stale, emits ScrollChanged.
        let before_apply = scroll_events.load(SeqCst);
        vcx.update(|window, app| {
            view.update(app, |v, cx| {
                v.open_find(window, cx);
                let mut smaller = v.settings.clone();
                smaller.scrollback_lines = 0;
                v.apply(&smaller, v.theme.clone(), window, cx);
                assert!(v.find.as_ref().expect("find").needs_search);
            });
        });
        assert!(
            scroll_events.load(SeqCst) > before_apply,
            "apply with emu_changed must sync_scroll_event"
        );

        // 3. Running -> Ended calls close_inband() so late DirSink asks auto-Skip.
        let shared = vcx.update(|_, app| view.read(app).terminal().expect("term").shared.clone());
        tx.send(SessionEvent::End(SessionEnd::ClosedByRemote))
            .expect("send end");
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while vcx.update(|_, app| view.read(app).is_running()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
            vcx.run_until_parked();
        }
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("x.txt"), b"old").expect("write");
        let shared2 = shared.clone();
        let mut sink = DirSink::new(dir.path(), Collision::Ask).on_ask(
            move |req| shared2.push_inband_ask(req),
            std::time::Duration::from_secs(5),
        );
        let res = sink.open(&FileMeta::file("x.txt", Some(10))).expect("open");
        assert!(
            matches!(res, SinkOpen::Skip),
            "late ask after Running -> Ended must immediately Skip"
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn on_mouse_leave_does_not_notify_when_only_last_mouse_pos_was_set(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, vcx) = cx.add_window_view(|_window, cx| {
            TerminalView::blank(
                TermSettings::default(),
                Arc::new(Theme::default()),
                "test".into(),
                false,
                cx,
            )
        });
        let notifies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let notifies_c = notifies.clone();
        vcx.update(|_, app| {
            app.observe(&view, move |_, _| {
                notifies_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .detach();
        });
        vcx.run_until_parked();
        notifies.store(0, std::sync::atomic::Ordering::SeqCst);

        // Moving mouse without hover/link/drag state sets only `last_mouse_pos`; leaving must
        // clear `last_mouse_pos` without notifying.
        vcx.update(|_, app| {
            view.update(app, |v, cx| {
                v.last_mouse_pos = Some(point(px(20.0), px(20.0)));
                v.on_mouse_leave(cx);
                assert!(v.last_mouse_pos.is_none());
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            notifies.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "on_mouse_leave must not notify when no visual pointer state changed"
        );

        // Same for clear_pointer_state when only `last_mouse_pos` is set.
        vcx.update(|_, app| {
            view.update(app, |v, cx| {
                v.last_mouse_pos = Some(point(px(30.0), px(30.0)));
                v.clear_pointer_state(cx);
                assert!(v.last_mouse_pos.is_none());
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            notifies.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "clear_pointer_state must not notify when no visual pointer state changed"
        );

        // When a visual flag (`scrollbar_hover`) IS set, on_mouse_leave clears it and notifies.
        vcx.update(|_, app| {
            view.update(app, |v, cx| {
                v.last_mouse_pos = Some(point(px(40.0), px(40.0)));
                v.scrollbar_hover = true;
                v.on_mouse_leave(cx);
                assert!(v.last_mouse_pos.is_none());
                assert!(!v.scrollbar_hover);
            });
        });
        vcx.run_until_parked();
        assert!(
            notifies.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "on_mouse_leave must notify when scrollbar_hover changes"
        );
    }
}
