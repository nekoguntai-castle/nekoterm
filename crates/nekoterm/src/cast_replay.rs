//! Read-only headless asciinema v2 (`.cast`) replay viewer (`Pane::CastReplay`).
//!
//! Security & isolation invariants:
//! * Uses `alacritty_terminal::term::Term<VoidListener>` + `vte::ansi::Processor` only:
//!   **zero PTY**, **zero OSC 52 clipboard**, **zero notifications**, **zero shell/network hooks**.
//! * All header titles are sanitized via `display_text`.
//! * Playback timers stop cleanly on pause or drop and cap inter-event sleeps.

use crate::runs::{Underline, bg_spans, text_segments};
use crate::snapshot::Snapshot;
use crate::theme::{Theme, hsla};
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{Palette, hsla as p_hsla, text_on};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL, scaled_px, srem};
use crate::view::{Metrics, PADDING, TermSettings};
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config as TermConfig, Term};
use alacritty_terminal::vte::ansi::Processor;
use gpui::{
    Bounds, Context, FocusHandle, Focusable, Font, FontStyle, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, Pixels, Render,
    StatefulInteractiveElement, StrikethroughStyle, Styled, Task, TextRun, UnderlineStyle, Window,
    canvas, div, fill, point, px, size,
};
use nekoterm_core::terminal::asciinema::{
    CastEventKind, CastRecording, MAX_CAST_COLS, MAX_CAST_ROWS, MIN_CAST_COLS, MIN_CAST_ROWS,
};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// Playback speed presets cycled by the speed button.
pub const SPEEDS: [f64; 4] = [0.5, 1.0, 2.0, 4.0];
/// Maximum wall-clock sleep between two sparse events during playback (2 seconds).
pub const MAX_IDLE_SLEEP_SECS: f64 = 2.0;
/// Arrow-key seek delta in seconds.
pub const SEEK_STEP_SECS: f64 = 5.0;
const CONTROLS_HEIGHT: f32 = 36.0;

#[derive(Clone, Copy)]
struct ReplayDims {
    cols: usize,
    rows: usize,
}

impl Dimensions for ReplayDims {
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

fn new_headless_term(cols: u16, rows: u16) -> Term<VoidListener> {
    let dims = ReplayDims {
        cols: usize::from(cols.clamp(MIN_CAST_COLS, MAX_CAST_COLS)),
        rows: usize::from(rows.clamp(MIN_CAST_ROWS, MAX_CAST_ROWS)),
    };
    let cfg = TermConfig {
        scrolling_history: 2000,
        ..Default::default()
    };
    Term::new(cfg, &dims, VoidListener)
}

/// Pure, headless replay engine backed by `Term<VoidListener>` (no PTY, no callbacks).
pub struct CastReplayEngine {
    recording: Arc<CastRecording>,
    term: Term<VoidListener>,
    processor: Processor,
    cols: u16,
    rows: u16,
    next_idx: usize,
    elapsed_secs: f64,
    needs_full_snapshot: bool,
}

impl CastReplayEngine {
    pub fn new(recording: Arc<CastRecording>) -> Self {
        let cols = recording.header.width.clamp(MIN_CAST_COLS, MAX_CAST_COLS);
        let rows = recording.header.height.clamp(MIN_CAST_ROWS, MAX_CAST_ROWS);
        let mut engine = Self {
            term: new_headless_term(cols, rows),
            processor: Processor::new(),
            recording,
            cols,
            rows,
            next_idx: 0,
            elapsed_secs: 0.0,
            needs_full_snapshot: true,
        };
        // Feed any events at t == 0.0 immediately so snapshots render right away on open.
        engine.feed_through(0.0);
        engine
    }

    pub fn total_duration_secs(&self) -> f64 {
        self.recording.duration_secs
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.elapsed_secs
    }

    pub fn dimensions(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    pub fn at_end(&self) -> bool {
        self.next_idx >= self.recording.events.len()
    }

    /// Seek playback to `target_secs`, clamped to `0.0..=duration_secs`.
    /// Forward seeks feed `next_idx..target`; backward seeks reset `Term<VoidListener>` and
    /// `Processor` and replay `0..target`.
    pub fn seek_to(&mut self, target_secs: f64) {
        let duration = self.total_duration_secs();
        let target = if target_secs.is_finite() {
            target_secs.clamp(0.0, duration)
        } else {
            0.0
        };
        if target < self.elapsed_secs {
            self.cols = self
                .recording
                .header
                .width
                .clamp(MIN_CAST_COLS, MAX_CAST_COLS);
            self.rows = self
                .recording
                .header
                .height
                .clamp(MIN_CAST_ROWS, MAX_CAST_ROWS);
            self.term = new_headless_term(self.cols, self.rows);
            self.processor = Processor::new();
            self.next_idx = 0;
            self.elapsed_secs = 0.0;
            self.needs_full_snapshot = true;
        }
        self.feed_through(target);
        self.elapsed_secs = target;
    }

    fn feed_through(&mut self, target_secs: f64) {
        while let Some(ev) = self.recording.events.get(self.next_idx) {
            if ev.time_secs > target_secs {
                break;
            }
            self.apply_event(self.next_idx);
            self.next_idx += 1;
        }
    }

    /// Advance by one event (used by the playback loop after waiting for its timestamp).
    pub fn step_next_event(&mut self) -> Option<f64> {
        let ev_time = self.recording.events.get(self.next_idx)?.time_secs;
        self.apply_event(self.next_idx);
        self.next_idx += 1;
        self.elapsed_secs = ev_time;
        // Also coalesce any immediately simultaneous events at the same timestamp.
        while let Some(next) = self.recording.events.get(self.next_idx) {
            if next.time_secs > ev_time {
                break;
            }
            self.apply_event(self.next_idx);
            self.next_idx += 1;
        }
        Some(ev_time)
    }

    fn apply_event(&mut self, idx: usize) {
        match &self.recording.events[idx].kind {
            CastEventKind::Output(text) => {
                self.processor.advance(&mut self.term, text.as_bytes());
            }
            CastEventKind::Resize(cols, rows) => {
                let c = (*cols).clamp(MIN_CAST_COLS, MAX_CAST_COLS);
                let r = (*rows).clamp(MIN_CAST_ROWS, MAX_CAST_ROWS);
                if (c, r) != (self.cols, self.rows) {
                    self.cols = c;
                    self.rows = r;
                    self.term.resize(ReplayDims {
                        cols: usize::from(c),
                        rows: usize::from(r),
                    });
                    self.needs_full_snapshot = true;
                }
            }
        }
    }

    /// Wall-clock delay until the next event at playback speed `speed`, capped at
    /// [`MAX_IDLE_SLEEP_SECS`]. Returns `None` when at the end of the recording.
    pub fn delay_until_next(&self, speed: f64) -> Option<Duration> {
        let next = self.recording.events.get(self.next_idx)?;
        let speed = if speed.is_finite() && speed > 0.0 {
            speed
        } else {
            1.0
        };
        let raw = ((next.time_secs - self.elapsed_secs).max(0.0)) / speed;
        let capped = raw.min(MAX_IDLE_SLEEP_SECS);
        Some(Duration::from_secs_f64(capped))
    }

    /// Plain-text snapshot of visible screen lines (for unit tests).
    #[cfg(test)]
    pub fn screen_text(&self) -> String {
        use alacritty_terminal::index::{Column, Line};
        use alacritty_terminal::term::cell::Flags;
        let mut lines = Vec::with_capacity(self.term.screen_lines());
        for r in 0..self.term.screen_lines() {
            let line = &self.term.grid()[Line(r as i32)];
            let mut row = String::new();
            for c in 0..self.term.columns() {
                let cell = &line[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                row.push(cell.c);
            }
            lines.push(row.trim_end().to_string());
        }
        lines.join("\n")
    }
}

/// Format seconds as `MM:SS` (or `H:MM:SS` for recordings >= 1 hour).
pub fn format_mmss(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 {
        secs.floor() as u64
    } else {
        0
    };
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Read-only GPUI view for replaying an asciinema v2 `.cast` recording.
pub struct CastReplayView {
    engine: CastReplayEngine,
    title: String,
    snapshot: Snapshot,
    playing: bool,
    speed_idx: usize,
    play_task: Option<Task<()>>,
    theme: Arc<Theme>,
    font: Font,
    font_size: f32,
    palette: Palette,
    chrome_scale: f32,
    focus: FocusHandle,
    bar_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl Focusable for CastReplayView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl CastReplayView {
    pub fn new(
        recording: Arc<CastRecording>,
        fallback_title: String,
        settings: &TermSettings,
        theme: Arc<Theme>,
        palette: Palette,
        chrome_scale: f32,
        cx: &mut Context<Self>,
    ) -> Self {
        let raw_title = recording
            .header
            .title
            .as_deref()
            .filter(|t| !t.is_empty())
            .unwrap_or(fallback_title.as_str());
        let title = {
            let cleaned = display_text(raw_title, 64);
            if cleaned.is_empty() {
                "Recording".to_string()
            } else {
                cleaned
            }
        };
        let mut view = Self {
            engine: CastReplayEngine::new(recording),
            title,
            snapshot: Snapshot::default(),
            playing: false,
            speed_idx: 1, // 1x
            play_task: None,
            theme,
            font: settings.font.clone(),
            font_size: settings.font_size,
            palette,
            chrome_scale,
            focus: cx.focus_handle(),
            bar_bounds: Rc::new(Cell::new(None)),
        };
        if !view.engine.at_end() {
            view.set_playing(true, cx);
        }
        view
    }

    pub fn title(&self) -> String {
        self.title.clone()
    }

    #[cfg(all(test, not(windows)))]
    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn speed(&self) -> f64 {
        SPEEDS[self.speed_idx]
    }

    #[cfg(all(test, not(windows)))]
    pub fn dimensions(&self) -> (u16, u16) {
        self.engine.dimensions()
    }

    pub fn apply(
        &mut self,
        s: &TermSettings,
        t: Arc<Theme>,
        palette: Palette,
        chrome_scale: f32,
        cx: &mut Context<Self>,
    ) {
        self.font = s.font.clone();
        self.font_size = s.font_size;
        self.theme = t;
        self.palette = palette;
        self.chrome_scale = chrome_scale;
        self.engine.needs_full_snapshot = true;
        cx.notify();
    }

    pub fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.playing {
            self.set_playing(false, cx);
        } else {
            if self.engine.at_end() {
                self.engine.seek_to(0.0);
            }
            self.set_playing(true, cx);
        }
    }

    pub fn set_playing(&mut self, play: bool, cx: &mut Context<Self>) {
        if !play {
            self.playing = false;
            self.play_task = None;
            cx.notify();
            return;
        }
        if self.engine.at_end() {
            self.playing = false;
            self.play_task = None;
            cx.notify();
            return;
        }
        self.playing = true;
        self.schedule_next_tick(cx);
        cx.notify();
    }

    pub fn cycle_speed(&mut self, cx: &mut Context<Self>) {
        self.speed_idx = (self.speed_idx + 1) % SPEEDS.len();
        if self.playing {
            self.schedule_next_tick(cx);
        }
        cx.notify();
    }

    pub fn seek_to(&mut self, target_secs: f64, cx: &mut Context<Self>) {
        self.engine.seek_to(target_secs);
        if self.engine.at_end() {
            self.playing = false;
            self.play_task = None;
        } else if self.playing {
            self.schedule_next_tick(cx);
        }
        cx.notify();
    }

    fn schedule_next_tick(&mut self, cx: &mut Context<Self>) {
        let Some(delay) = self.engine.delay_until_next(self.speed()) else {
            self.playing = false;
            self.play_task = None;
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let _ = this.update(cx, |v, cx| {
                if !v.playing {
                    return;
                }
                if v.engine.step_next_event().is_some() {
                    if v.engine.at_end() {
                        v.playing = false;
                        v.play_task = None;
                    } else {
                        v.schedule_next_tick(cx);
                    }
                } else {
                    v.playing = false;
                    v.play_task = None;
                }
                cx.notify();
            });
        });
        self.play_task = Some(task);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.modifiers.control
            || ev.keystroke.modifiers.alt
            || ev.keystroke.modifiers.platform
        {
            return;
        }
        match ev.keystroke.key.as_str() {
            "space" => {
                self.toggle_play(cx);
                cx.stop_propagation();
            }
            "left" => {
                let target = (self.engine.elapsed_secs() - SEEK_STEP_SECS).max(0.0);
                self.seek_to(target, cx);
                cx.stop_propagation();
            }
            "right" => {
                let target = (self.engine.elapsed_secs() + SEEK_STEP_SECS)
                    .min(self.engine.total_duration_secs());
                self.seek_to(target, cx);
                cx.stop_propagation();
            }
            "home" => {
                self.seek_to(0.0, cx);
                cx.stop_propagation();
            }
            "end" => {
                let end = self.engine.total_duration_secs();
                self.seek_to(end, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn on_scrub(&mut self, ev: &MouseDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(bounds) = self.bar_bounds.get() else {
            return;
        };
        let width = f32::from(bounds.size.width);
        if width <= 0.0 {
            return;
        }
        let frac =
            ((f32::from(ev.position.x) - f32::from(bounds.origin.x)) / width).clamp(0.0, 1.0);
        let target = f64::from(frac) * self.engine.total_duration_secs();
        self.seek_to(target, cx);
        cx.stop_propagation();
    }
}

impl Render for CastReplayView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let full = std::mem::take(&mut self.engine.needs_full_snapshot);
        if full {
            self.snapshot = Snapshot::default();
        }
        let (cols_u16, rows_u16) = self.engine.dimensions();
        self.snapshot.update_incremental(
            &mut self.engine.term,
            &self.theme,
            usize::from(cols_u16),
            usize::from(rows_u16),
            false,
        );

        let rows: Vec<crate::snapshot::RowView> = self.snapshot.rows.clone();
        let cursor = self.snapshot.cursor;
        let theme = self.theme.clone();
        let font = self.font.clone();
        let font_size = self.font_size;
        let p = self.palette;

        let grid_canvas = canvas(
            |_bounds, _window, _cx| (),
            move |bounds, _, window, cx| {
                if bounds.size.width <= px(0.0) || bounds.size.height <= px(0.0) {
                    return;
                }
                window.paint_quad(fill(bounds, hsla(theme.background)));
                window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                    let m = Metrics::measure(window, &font, font_size);
                    let pad = px(PADDING);
                    let origin = point(bounds.origin.x + pad, bounds.origin.y + pad);
                    let fsize = px(font_size);

                    for (r_idx, row) in rows.iter().enumerate() {
                        let y = origin.y + m.lh * r_idx as f32;
                        if y > bounds.origin.y + bounds.size.height {
                            break;
                        }
                        for span in bg_spans(&row.cells, theme.background) {
                            let rect = Bounds {
                                origin: point(origin.x + m.cw * span.col as f32, y),
                                size: size(m.cw * span.cols as f32, m.lh),
                            };
                            window.paint_quad(fill(rect, hsla(span.color)));
                        }
                        for seg in text_segments(&row.cells, &row.zw) {
                            let mut f = font.clone();
                            if seg.style.bold {
                                f.weight = FontWeight::BOLD;
                            }
                            if seg.style.italic {
                                f.style = FontStyle::Italic;
                            }
                            let color = hsla(seg.style.fg);
                            let underline =
                                (seg.style.underline != Underline::None).then(|| UnderlineStyle {
                                    thickness: px(1.0),
                                    color: Some(seg.style.underline_color.map_or(color, hsla)),
                                    wavy: seg.style.underline == Underline::Curly,
                                });
                            let strikethrough = seg.style.strike.then(|| StrikethroughStyle {
                                thickness: px(1.0),
                                color: Some(color),
                            });
                            let run = TextRun {
                                len: seg.text.len(),
                                font: f,
                                color,
                                background_color: None,
                                underline,
                                strikethrough,
                            };
                            let force = (!seg.natural).then(|| m.cw * f32::from(seg.glyph_cols));
                            let shaped = window.text_system().shape_line(
                                seg.text.into(),
                                fsize,
                                &[run],
                                force,
                            );
                            let _ = shaped.paint(
                                point(origin.x + m.cw * seg.col as f32, y),
                                m.lh,
                                window,
                                cx,
                            );
                        }
                    }

                    if let Some(cur) = cursor {
                        let cx_pos = origin.x + m.cw * cur.col as f32;
                        let cy_pos = origin.y + m.lh * cur.row as f32;
                        let rect = Bounds {
                            origin: point(cx_pos, cy_pos),
                            size: size(m.cw * cur.cols as f32, m.lh),
                        };
                        let mut c = hsla(theme.cursor);
                        c.a = 0.55;
                        window.paint_quad(fill(rect, c));
                    }
                });
            },
        )
        .size_full();

        let duration = self.engine.total_duration_secs();
        let elapsed = self.engine.elapsed_secs();
        let progress = if duration > 0.0 {
            (elapsed / duration).clamp(0.0, 1.0) as f32
        } else {
            1.0
        };
        let speed_label = match self.speed_idx {
            0 => "0.5x",
            1 => "1x",
            2 => "2x",
            _ => "4x",
        };
        let (cols, rows_n) = self.engine.dimensions();
        let time_label = format!("{} / {}", format_mmss(elapsed), format_mmss(duration));
        let bar_cell = self.bar_bounds.clone();
        let controls_h = scaled_px(CONTROLS_HEIGHT, self.chrome_scale);

        let controls = div()
            .id("cast-replay-controls")
            .debug_selector(|| "cast-replay-controls".to_string())
            .w_full()
            .h(px(controls_h))
            .flex_none()
            .hbox_center()
            .gap(px(8.0))
            .px(px(10.0))
            .bg(p.chrome(p.panel))
            .border_t_1()
            .border_color(p_hsla(p.border))
            .child(
                div()
                    .id("cast-play-pause")
                    .debug_selector(|| "cast-play-pause".to_string())
                    .flex_none()
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(R_CONTROL))
                    .bg(p_hsla(p.accent))
                    .text_size(srem(T_SMALL))
                    .text_color(p_hsla(text_on(p.accent)))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _ev, _w, cx| this.toggle_play(cx)))
                    .child(if self.playing { "Pause" } else { "Play" }),
            )
            .child(
                div()
                    .id("cast-scrub-bar")
                    .debug_selector(|| "cast-scrub-bar".to_string())
                    .relative()
                    .flex_1()
                    .h(px(14.0))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_scrub))
                    .child(
                        canvas(move |b, _w, _cx| bar_cell.set(Some(b)), |_, _, _, _| {})
                            .absolute()
                            .size_full(),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(4.0))
                            .rounded(px(2.0))
                            .bg(p_hsla(p.hover))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative(progress))
                                    .bg(p_hsla(p.accent)),
                            ),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "cast-time".to_string())
                    .flex_none()
                    .text_size(srem(T_CAPTION))
                    .text_color(p_hsla(p.text_dim))
                    .child(time_label),
            )
            .child(
                div()
                    .id("cast-speed")
                    .debug_selector(|| "cast-speed".to_string())
                    .flex_none()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(R_CONTROL))
                    .bg(p_hsla(p.hover))
                    .text_size(srem(T_CAPTION))
                    .text_color(p_hsla(p.text))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _ev, _w, cx| this.cycle_speed(cx)))
                    .child(speed_label),
            )
            .child(
                div()
                    .flex_none()
                    .max_w(px(180.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(srem(T_CAPTION))
                    .text_color(p_hsla(p.text))
                    .child(self.title.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(R_CONTROL))
                    .bg(p_hsla(p.hover))
                    .text_size(srem(T_CAPTION))
                    .text_color(p_hsla(p.text_dim))
                    .child(format!("{cols}\u{00d7}{rows_n}")),
            );

        div()
            .id("cast-replay-view")
            .debug_selector(|| "cast-replay-view".to_string())
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .flex()
            .flex_col()
            .bg(hsla(self.theme.background))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(grid_canvas),
            )
            .child(controls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::terminal::asciinema::parse_cast_reader;

    fn sample_recording() -> Arc<CastRecording> {
        let raw = concat!(
            r#"{"version":2,"width":40,"height":10,"title":"demo cast"}"#,
            "\n",
            r#"[0.0,"o","boot\r\n"]"#,
            "\n",
            r#"[1.0,"o","step-1\r\n"]"#,
            "\n",
            r#"[2.5,"r","60x15"]"#,
            "\n",
            r#"[3.0,"o","step-2\r\n"]"#,
            "\n",
            r#"[10.0,"o","done\r\n"]"#,
            "\n",
        );
        Arc::new(parse_cast_reader(raw.as_bytes()).expect("sample cast"))
    }

    #[test]
    fn engine_seeks_forward_and_backward_and_applies_resizes() {
        let mut eng = CastReplayEngine::new(sample_recording());
        assert_eq!(eng.dimensions(), (40, 10));
        assert!(eng.screen_text().contains("boot"));
        assert!(!eng.screen_text().contains("step-1"));

        // Seek forward past resize + step-2.
        eng.seek_to(3.5);
        assert_eq!(eng.dimensions(), (60, 15));
        let mid = eng.screen_text();
        assert!(mid.contains("boot") && mid.contains("step-1") && mid.contains("step-2"));
        assert!(!mid.contains("done"));

        // Seek backward resets terminal dimensions and replays only up to 1.5s.
        eng.seek_to(1.5);
        assert_eq!(eng.dimensions(), (40, 10));
        let back = eng.screen_text();
        assert!(back.contains("boot") && back.contains("step-1"));
        assert!(!back.contains("step-2"));
        assert!(!back.contains("done"));

        // Delay caps sparse gaps at MAX_IDLE_SLEEP_SECS.
        eng.seek_to(3.0);
        let d = eng.delay_until_next(1.0).expect("next delay");
        assert_eq!(d, Duration::from_secs_f64(MAX_IDLE_SLEEP_SECS));
        let d_fast = eng.delay_until_next(4.0).expect("fast delay");
        assert!((d_fast.as_secs_f64() - 1.75).abs() < 1e-6);

        // Seek to end reaches at_end.
        eng.seek_to(999.0);
        assert!(eng.at_end());
        assert!(eng.screen_text().contains("done"));
        assert_eq!(eng.delay_until_next(1.0), None);
    }

    #[test]
    fn format_mmss_formats_minutes_and_hours() {
        assert_eq!(format_mmss(0.0), "00:00");
        assert_eq!(format_mmss(-5.0), "00:00");
        assert_eq!(format_mmss(f64::NAN), "00:00");
        assert_eq!(format_mmss(65.9), "01:05");
        assert_eq!(format_mmss(3661.0), "1:01:01");
    }

    #[test]
    fn engine_clamps_out_of_bounds_header_and_resize_dimensions() {
        use nekoterm_core::terminal::asciinema::{CastEvent, CastHeader};
        let rec = Arc::new(CastRecording {
            header: CastHeader {
                width: 9999,
                height: 0,
                timestamp: None,
                title: None,
            },
            events: vec![CastEvent {
                time_secs: 1.0,
                kind: CastEventKind::Resize(8000, 900),
            }],
            duration_secs: 1.0,
        });
        let mut eng = CastReplayEngine::new(rec);
        assert_eq!(eng.dimensions(), (MAX_CAST_COLS, MIN_CAST_ROWS));
        eng.seek_to(1.0);
        assert_eq!(eng.dimensions(), (MAX_CAST_COLS, MAX_CAST_ROWS));
        eng.seek_to(0.0);
        assert_eq!(eng.dimensions(), (MAX_CAST_COLS, MIN_CAST_ROWS));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn gpui_cast_replay_view_renders_and_handles_controls(cx: &mut gpui::TestAppContext) {
        let rec = sample_recording();
        let theme = Arc::new(Theme::from_store(
            &nekoterm_store::theme::builtin_themes()[0],
        ));
        let palette = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let ts = TermSettings::default();
        let (view, vcx): (gpui::Entity<CastReplayView>, &mut gpui::VisualTestContext) = cx
            .add_window_view(|_w, cx| {
                CastReplayView::new(rec, "fallback".into(), &ts, theme, palette, 1.0, cx)
            });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        assert!(vcx.debug_bounds("cast-replay-controls").is_some());
        assert!(vcx.debug_bounds("cast-scrub-bar").is_some());

        view.update(vcx, |v, cx| {
            assert_eq!(v.title(), "demo cast");
            v.set_playing(false, cx);
            assert!(!v.is_playing());
            v.seek_to(3.0, cx);
            assert_eq!(v.dimensions(), (60, 15));
            assert_eq!(v.speed(), 1.0);
            v.cycle_speed(cx);
            assert_eq!(v.speed(), 2.0);
            v.seek_to(1.0, cx);
            assert_eq!(v.dimensions(), (40, 10));
        });
    }
}
