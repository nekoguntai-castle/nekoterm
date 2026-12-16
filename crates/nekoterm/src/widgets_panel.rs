//! Lightweight right-side Widgets drawer (`Action::ToggleWidgets`, default closed).
//!
//! Compact toggleable widget cards:
//! 1. Session & Fleet Summary (live tabs/panes by protocol, active transfers, broadcast status).
//! 2. Notes (this window): in-memory non-secret quick-copy notes, sanitized, bounded; lost when the window closes.
//! 3. UTC / Local Clock & App uptime (since the program started). The panel owns a one-second timer while shown.

use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use gpui::{
    AppContext, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled,
    Subscription, Window, div, px,
};

use crate::clock;
use crate::stats;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::Btn;

pub const MAX_SCRATCHPAD_BYTES: usize = 8 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FleetSummary {
    pub tabs: usize,
    pub local_panes: usize,
    pub ssh_panes: usize,
    pub telnet_panes: usize,
    pub serial_panes: usize,
    pub files_panes: usize,
    pub remote_desktop_panes: usize,
    /// Panes mirrored from tmux windows: they are the session's, counted apart (audit 5 C5).
    pub tmux_panes: usize,
    pub transfers: crate::transfers_view::TransferCounts,
    pub broadcast_label: String,
}

#[derive(Clone)]
pub enum WidgetsPanelEvent {
    Close,
    Toast(ToastLevel, String),
}

/// Where the panel reads the fleet summary from (the root of its window). None when that window
/// is gone.
pub type FleetSource = std::rc::Rc<dyn Fn(&gpui::App) -> Option<FleetSummary>>;

pub struct WidgetsPanel {
    focus: FocusHandle,
    source: FleetSource,
    /// The one-second timer: runs exactly while the panel is shown (`timer_change`).
    timer: Option<gpui::Task<()>>,
    notes: Entity<TextField>,
    fleet: FleetSummary,
    show_fleet: bool,
    show_notes: bool,
    show_clock: bool,
    /// The trim note was shown once for this panel (`notes_trim_note`).
    trim_noted: bool,
    scroll: ScrollHandle,
    _sub: Subscription,
}

impl EventEmitter<WidgetsPanelEvent> for WidgetsPanel {}

impl Focusable for WidgetsPanel {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The label/value rows of the fleet card. The tabs and panes are this window's; the transfers are
/// those of every window, and the labels say so (audit 5 C5).
pub fn fleet_rows(f: &FleetSummary) -> Vec<(String, String)> {
    let mut rows = vec![
        ("Open tabs (this window)".to_string(), f.tabs.to_string()),
        (
            "Panes here (Local / SSH)".to_string(),
            format!("{} / {}", f.local_panes, f.ssh_panes),
        ),
        (
            "Telnet / Serial / Files".to_string(),
            format!(
                "{} / {} / {}",
                f.telnet_panes, f.serial_panes, f.files_panes
            ),
        ),
    ];
    if f.remote_desktop_panes > 0 {
        rows.push((
            "Remote desktop".to_string(),
            f.remote_desktop_panes.to_string(),
        ));
    }
    if f.tmux_panes > 0 {
        rows.push(("tmux panes".to_string(), f.tmux_panes.to_string()));
    }
    rows.push((
        "Transfers (all windows)".to_string(),
        f.transfers
            .in_all_windows()
            .unwrap_or_else(|| "none".to_string()),
    ));
    rows.push(("Broadcast".to_string(), f.broadcast_label.clone()));
    rows
}

/// Sanitize and bound scratchpad notes to [`MAX_SCRATCHPAD_BYTES`] without control characters
/// other than `\n` and `\t`.
pub fn sanitize_notes(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    if cleaned.len() <= MAX_SCRATCHPAD_BYTES {
        return cleaned;
    }
    let mut end = MAX_SCRATCHPAD_BYTES;
    while !cleaned.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    cleaned[..end].to_string()
}

/// What [`sanitize_notes`] took out of `raw` that the person should be told once (audit 5 C6):
/// text cut at the limit, or control characters removed (a carriage return is not worth a word:
/// a pasted Windows line break has one).
pub fn notes_trim_note(raw: &str) -> Option<String> {
    // Cut or not is decided on what is left after the control characters are gone, as
    // `sanitize_notes` does.
    let cleaned_len: usize = raw.chars().filter(|c| keeps(*c)).map(char::len_utf8).sum();
    if cleaned_len > MAX_SCRATCHPAD_BYTES {
        return Some(format!(
            "The notes keep at most {} KB; the rest was cut.",
            MAX_SCRATCHPAD_BYTES / 1024
        ));
    }
    raw.chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
        .then(|| "Control characters were removed from the notes.".to_string())
}

fn keeps(c: char) -> bool {
    !c.is_control() || matches!(c, '\n' | '\t')
}

/// Format UTC, local HH:MM, and uptime cleanly from seconds.
pub fn format_clock_lines(
    epoch_secs: u64,
    local_hm: (u32, u32),
    uptime_secs: u64,
) -> (String, String, String) {
    let utc_h = (epoch_secs / 3600) % 24;
    let utc_m = (epoch_secs / 60) % 60;
    let utc_s = epoch_secs % 60;
    let utc = format!("{utc_h:02}:{utc_m:02}:{utc_s:02} UTC");
    let local = format!("{:02}:{:02} Local", local_hm.0, local_hm.1);
    let up_h = uptime_secs / 3600;
    let up_m = (uptime_secs / 60) % 60;
    let up_s = uptime_secs % 60;
    let uptime = if up_h > 0 {
        format!("{up_h}h {up_m:02}m {up_s:02}s")
    } else {
        format!("{up_m}m {up_s:02}s")
    };
    (utc, local, uptime)
}

/// What the panel's one-second timer does when the panel is shown or hidden: it runs exactly
/// while the panel is shown (the panel is always alive, a hidden one has nothing to redraw).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerChange {
    Start,
    Stop,
    Keep,
}

pub fn timer_change(visible: bool, running: bool) -> TimerChange {
    match (visible, running) {
        (true, false) => TimerChange::Start,
        (false, true) => TimerChange::Stop,
        _ => TimerChange::Keep,
    }
}

impl WidgetsPanel {
    pub fn new(window: &mut Window, source: FleetSource, cx: &mut Context<Self>) -> Self {
        let notes = cx.new(|cx| {
            TextField::new("widgets-notes", cx)
                .multiline(4)
                .placeholder("In-memory session notes (never saved to disk)...")
        });
        let sub = cx.subscribe_in(
            &notes,
            window,
            |this, f, ev: &FieldEvent, _w, cx| match ev {
                FieldEvent::Cancel => cx.emit(WidgetsPanelEvent::Close),
                FieldEvent::Changed => {
                    let cur = f.read(cx).text().to_string();
                    let bounded = sanitize_notes(&cur);
                    if bounded != cur {
                        f.update(cx, |tf, cx| tf.set_text(&bounded, cx));
                    }
                    if !this.trim_noted
                        && let Some(note) = notes_trim_note(&cur)
                    {
                        this.trim_noted = true;
                        cx.emit(WidgetsPanelEvent::Toast(ToastLevel::Info, note));
                    }
                }
                FieldEvent::Submit => {}
            },
        );
        Self {
            focus: cx.focus_handle(),
            notes,
            fleet: FleetSummary::default(),
            source,
            timer: None,
            show_fleet: true,
            show_notes: true,
            show_clock: true,
            trim_noted: false,
            scroll: ScrollHandle::new(),
            _sub: sub,
        }
    }

    pub fn focus_handles(&self, cx: &gpui::App) -> Vec<FocusHandle> {
        if self.show_notes {
            vec![self.focus.clone(), self.notes.read(cx).focus_handle(cx)]
        } else {
            vec![self.focus.clone()]
        }
    }

    pub fn primary_focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        if self.show_notes {
            self.notes.read(cx).focus_handle(cx)
        } else {
            self.focus.clone()
        }
    }

    /// The root shows or hides the panel: the timer starts (with a fresh summary) or stops. The
    /// clock and the fleet summary are the panel's own, drawn from what this timer reads; the
    /// root writes nothing into it while drawing.
    /// `fleet` is the summary as it is now, read by the caller (the root, which is being updated
    /// and so cannot be read from here).
    pub fn set_visible(
        &mut self,
        visible: bool,
        fleet: Option<FleetSummary>,
        cx: &mut Context<Self>,
    ) {
        match timer_change(visible, self.timer.is_some()) {
            TimerChange::Start => {
                if let Some(f) = fleet {
                    self.fleet = f;
                }
                self.timer = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(1))
                            .await;
                        let alive = this.update(cx, |p, cx| {
                            p.refresh_fleet_in(cx);
                            cx.notify();
                        });
                        if alive.is_err() {
                            return;
                        }
                    }
                }));
                cx.notify();
            }
            TimerChange::Stop => self.timer = None,
            TimerChange::Keep => {}
        }
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn fleet_for_test(&self) -> FleetSummary {
        self.fleet.clone()
    }

    fn refresh_fleet_in(&mut self, cx: &gpui::App) {
        if let Some(f) = (self.source)(cx) {
            self.fleet = f;
        }
    }

    fn on_capture_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.key == "escape"
            && ev.keystroke.modifiers.shift
            && !ev.keystroke.modifiers.control
            && !ev.keystroke.modifiers.alt
        {
            // Keep Shift+Esc from reaching TextField as FieldEvent::Cancel; only plain Esc closes.
            cx.stop_propagation();
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.key == "escape"
            && !ev.keystroke.modifiers.control
            && !ev.keystroke.modifiers.alt
            && !ev.keystroke.modifiers.shift
        {
            cx.emit(WidgetsPanelEvent::Close);
            cx.stop_propagation();
        }
    }

    fn card_header(
        &self,
        id: &'static str,
        title: &'static str,
        open: bool,
        p: &Palette,
        on_toggle: impl Fn(&mut Self, &gpui::ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        div()
            .hbox_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child(title),
            )
            .child(Btn::ghost(id, if open { "Hide" } else { "Show" }, p).on(cx.listener(on_toggle)))
    }
}

impl Render for WidgetsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.notes.update(cx, |f, _| f.set_palette(p));

        let epoch_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let local_hm = clock::local_hour_minute();
        let uptime_secs = stats::now_ns() / 1_000_000_000;
        let (utc_str, local_str, uptime_str) =
            format_clock_lines(epoch_secs, local_hm, uptime_secs);

        let header = div()
            .hbox_center()
            .justify_between()
            .px(px(10.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text))
                    .child("Widgets"),
            )
            .child(
                Btn::ghost("widgets-close", "×", &p)
                    .on(cx.listener(|_t, _e, _w, cx| cx.emit(WidgetsPanelEvent::Close))),
            );

        let mut fleet_card = div()
            .vbox()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.input_bg))
            .child(self.card_header(
                "w-toggle-fleet",
                "Session & Fleet Summary",
                self.show_fleet,
                &p,
                |this, _e, _w, cx| {
                    this.show_fleet = !this.show_fleet;
                    cx.notify();
                },
                cx,
            ));
        if self.show_fleet {
            let f = &self.fleet;
            let row = |label: &str, val: String| {
                div()
                    .hbox()
                    .justify_between()
                    .text_size(px(T_CAPTION))
                    .child(div().text_color(hsla(p.text_dim)).child(label.to_string()))
                    .child(div().text_color(hsla(p.text)).child(val))
            };
            for (label, val) in fleet_rows(f) {
                fleet_card = fleet_card.child(row(&label, val));
            }
        }

        let mut notes_card = div()
            .vbox()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.input_bg))
            .child(self.card_header(
                "w-toggle-notes",
                "Notes (this window)",
                self.show_notes,
                &p,
                |this, _e, window, cx| {
                    this.show_notes = !this.show_notes;
                    if !this.show_notes && this.notes.read(cx).focus_handle(cx).is_focused(window) {
                        window.focus(&this.focus);
                    }
                    cx.notify();
                },
                cx,
            ));
        if self.show_notes {
            let cur = sanitize_notes(self.notes.read(cx).text());
            let bytes = cur.len();
            notes_card = notes_card.child(self.notes.clone()).child(
                div()
                    .hbox_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(format!("{bytes} / {MAX_SCRATCHPAD_BYTES} bytes")),
                    )
                    .child(
                        div()
                            .hbox()
                            .gap(px(4.0))
                            .child(
                                Btn::secondary("w-notes-copy", "Copy", &p)
                                    .enabled(!cur.is_empty())
                                    .on(cx.listener(move |this, _e, _w, cx| {
                                        let text = sanitize_notes(this.notes.read(cx).text());
                                        if !text.is_empty() {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                                            cx.emit(WidgetsPanelEvent::Toast(
                                                ToastLevel::Info,
                                                "Copied scratchpad notes.".into(),
                                            ));
                                        }
                                    })),
                            )
                            .child(
                                Btn::ghost("w-notes-clear", "Clear", &p)
                                    .enabled(!cur.is_empty())
                                    .on(cx.listener(|this, _e, _w, cx| {
                                        this.notes.update(cx, |f, cx| f.clear(cx));
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        let mut clock_card = div()
            .vbox()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.input_bg))
            .child(self.card_header(
                "w-toggle-clock",
                "Clock & App uptime",
                self.show_clock,
                &p,
                |this, _e, _w, cx| {
                    this.show_clock = !this.show_clock;
                    cx.notify();
                },
                cx,
            ));
        if self.show_clock {
            clock_card = clock_card
                .child(
                    div()
                        .hbox()
                        .justify_between()
                        .text_size(px(T_CAPTION))
                        .child(div().text_color(hsla(p.text_dim)).child("UTC"))
                        .child(div().text_color(hsla(p.text)).child(utc_str)),
                )
                .child(
                    div()
                        .hbox()
                        .justify_between()
                        .text_size(px(T_CAPTION))
                        .child(div().text_color(hsla(p.text_dim)).child("Local"))
                        .child(div().text_color(hsla(p.text)).child(local_str)),
                )
                .child(
                    div()
                        .hbox()
                        .justify_between()
                        .text_size(px(T_CAPTION))
                        .child(div().text_color(hsla(p.text_dim)).child("App uptime"))
                        .child(div().text_color(hsla(p.text)).child(uptime_str)),
                );
        }

        let body = scroll_container("widgets-scroll", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .vbox()
            .gap(px(8.0))
            .p(px(10.0))
            .child(fleet_card)
            .child(notes_card)
            .child(clock_card);

        div()
            .id("widgets-panel")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_capture_key))
            .on_key_down(cx.listener(Self::on_key))
            .vbox()
            .size_full()
            // The chrome step: the right-hand drawer that holds it has no fill of its own, so
            // the panel follows the chrome opacity like the side areas (a window of its own is
            // filled solid underneath).
            .bg(p.chrome(p.panel))
            .border_l_1()
            .border_color(hsla(p.border))
            .text_color(hsla(p.text))
            .child(header)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trim_of_the_notes_is_said_not_silent() {
        assert_eq!(notes_trim_note("plain\nnotes\twith tab\r\n"), None);
        assert!(
            notes_trim_note("a\x1b[31mb")
                .unwrap()
                .contains("Control characters")
        );
        let long = "x".repeat(MAX_SCRATCHPAD_BYTES + 1);
        assert!(notes_trim_note(&long).unwrap().contains("8 KB"));
        // Control characters that bring a text over the limit do not make it "cut".
        let padded = format!(
            "{}{}",
            "x".repeat(MAX_SCRATCHPAD_BYTES),
            "\u{1b}".repeat(10)
        );
        assert!(
            notes_trim_note(&padded)
                .unwrap()
                .contains("Control characters")
        );
        assert_eq!(notes_trim_note(&"x".repeat(MAX_SCRATCHPAD_BYTES)), None);
    }

    #[test]
    fn the_fleet_card_says_which_numbers_are_this_windows() {
        let f = FleetSummary {
            tabs: 3,
            local_panes: 2,
            ssh_panes: 1,
            tmux_panes: 4,
            broadcast_label: "Off".into(),
            ..Default::default()
        };
        let rows = fleet_rows(&f);
        let label = |l: &str| rows.iter().find(|(k, _)| k == l).map(|(_, v)| v.as_str());
        assert_eq!(label("Open tabs (this window)"), Some("3"));
        assert_eq!(label("Panes here (Local / SSH)"), Some("2 / 1"));
        assert_eq!(label("tmux panes"), Some("4"), "tmux panes are listed");
        assert_eq!(label("Transfers (all windows)"), Some("none"));
        // No tmux row when there are none.
        let none = fleet_rows(&FleetSummary::default());
        assert!(none.iter().all(|(k, _)| k != "tmux panes"));
    }

    #[test]
    fn notes_sanitizer_strips_control_chars_and_bounds_length() {
        let dirty = "hello\x1b[31m\x00\nworld\t!";
        assert_eq!(sanitize_notes(dirty), "hello[31m\nworld\t!");

        let huge = "a".repeat(MAX_SCRATCHPAD_BYTES + 100);
        assert_eq!(sanitize_notes(&huge).len(), MAX_SCRATCHPAD_BYTES);
    }

    #[test]
    fn the_timer_runs_exactly_while_the_panel_is_shown() {
        assert_eq!(timer_change(true, false), TimerChange::Start);
        assert_eq!(timer_change(true, true), TimerChange::Keep);
        assert_eq!(timer_change(false, true), TimerChange::Stop);
        assert_eq!(timer_change(false, false), TimerChange::Keep);
    }

    #[test]
    fn formats_utc_local_and_uptime() {
        let (utc, local, up) = format_clock_lines(3661, (9, 5), 3725);
        assert_eq!(utc, "01:01:01 UTC");
        assert_eq!(local, "09:05 Local");
        assert_eq!(up, "1h 02m 05s");
    }
}

#[cfg(all(test, not(windows)))]
mod ui_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use std::cell::Cell;
    use std::rc::Rc;

    #[gpui::test]
    fn clock_ticks_without_root_redraw(cx: &mut TestAppContext) {
        // No root at all: the panel reads its summary from the source on its own timer, while it
        // is shown, and not after it is hidden.
        let reads = Rc::new(Cell::new(0usize));
        let src_reads = reads.clone();
        let source: FleetSource = Rc::new(move |_: &gpui::App| {
            src_reads.set(src_reads.get() + 1);
            Some(FleetSummary {
                tabs: src_reads.get(),
                ..Default::default()
            })
        });
        let (panel, cx): (Entity<WidgetsPanel>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| WidgetsPanel::new(window, source, cx));
        cx.run_until_parked();
        assert_eq!(reads.get(), 0, "hidden: nothing is read");
        panel.update(cx, |p, cx| p.set_visible(true, None, cx));
        let at_show = reads.get();
        assert_eq!(at_show, 0, "shown: the caller hands the first summary over");
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(3));
        cx.run_until_parked();
        assert!(
            reads.get() >= at_show + 3,
            "one read per second while shown"
        );
        panel.read_with(cx, |p, _| assert_eq!(p.fleet.tabs, reads.get()));
        panel.update(cx, |p, cx| p.set_visible(false, None, cx));
        let at_hide = reads.get();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(3));
        cx.run_until_parked();
        assert_eq!(reads.get(), at_hide, "hidden: the timer is gone");
    }

    #[gpui::test]
    fn collapsed_scratchpad_focuses_container_and_shift_esc_does_not_close(
        cx: &mut TestAppContext,
    ) {
        let closed = Rc::new(Cell::new(0usize));
        let closed_sub = closed.clone();
        let (panel, cx): (Entity<WidgetsPanel>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                let this = cx.entity();
                cx.subscribe(&this, move |_, _, ev: &WidgetsPanelEvent, _| {
                    if matches!(ev, WidgetsPanelEvent::Close) {
                        closed_sub.set(closed_sub.get() + 1);
                    }
                })
                .detach();
                WidgetsPanel::new(window, std::rc::Rc::new(|_: &gpui::App| None), cx)
            });
        cx.run_until_parked();

        panel.read_with(cx, |p, app| {
            assert_eq!(
                p.primary_focus_handle(app),
                p.notes.read(app).focus_handle(app)
            );
            assert_eq!(p.focus_handles(app).len(), 2);
        });
        panel.update(cx, |p, cx| {
            p.show_notes = false;
            cx.notify();
        });
        panel.read_with(cx, |p, app| {
            assert_eq!(p.primary_focus_handle(app), p.focus.clone());
            assert_eq!(p.focus_handles(app), vec![p.focus.clone()]);
        });

        // Re-open notes, focus it, and verify Shift+Esc does not emit Close while plain Esc does.
        panel.update(cx, |p, cx| {
            p.show_notes = true;
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let h = panel.read(app).notes.read(app).focus_handle(app);
            window.focus(&h);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("shift-escape");
        cx.run_until_parked();
        assert_eq!(closed.get(), 0, "Shift+Esc must not close WidgetsPanel");

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(closed.get(), 1, "plain Esc closes WidgetsPanel");
    }
}
