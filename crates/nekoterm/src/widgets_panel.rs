//! Lightweight right-side Widgets drawer (`Action::ToggleWidgets`, default closed).
//!
//! Compact toggleable widget cards:
//! 1. Session & Fleet Summary (live tabs/panes by protocol, active transfers, broadcast status).
//! 2. Session Scratchpad / Notes (in-memory non-secret quick-copy notes, sanitized, bounded).
//! 3. UTC / Local Clock & Session Uptime.

use gpui::{
    AppContext, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled,
    Subscription, Window, div, px,
};

use crate::clock;
use crate::stats;
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{ButtonKind, button};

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
    pub transfers: crate::transfers_view::TransferCounts,
    pub broadcast_label: String,
}

#[derive(Clone)]
pub enum WidgetsPanelEvent {
    Close,
    Toast(ToastLevel, String),
}

pub struct WidgetsPanel {
    focus: FocusHandle,
    notes: Entity<TextField>,
    fleet: FleetSummary,
    show_fleet: bool,
    show_notes: bool,
    show_clock: bool,
    scroll: ScrollHandle,
    _sub: Subscription,
}

impl EventEmitter<WidgetsPanelEvent> for WidgetsPanel {}

impl Focusable for WidgetsPanel {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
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

impl WidgetsPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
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
                    let _ = this;
                }
                FieldEvent::Submit => {}
            },
        );
        Self {
            focus: cx.focus_handle(),
            notes,
            fleet: FleetSummary::default(),
            show_fleet: true,
            show_notes: true,
            show_clock: true,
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

    pub fn set_fleet(&mut self, fleet: FleetSummary) {
        self.fleet = fleet;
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
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text))
                    .child(title),
            )
            .child(button(
                id,
                if open { "Hide" } else { "Show" },
                ButtonKind::Ghost,
                true,
                p,
                cx.listener(on_toggle),
            ))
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
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(px(10.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(hsla(p.text))
                    .child("Widgets"),
            )
            .child(button(
                "widgets-close",
                "×",
                ButtonKind::Ghost,
                true,
                &p,
                cx.listener(|_t, _e, _w, cx| cx.emit(WidgetsPanelEvent::Close)),
            ));

        let mut fleet_card = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(4.0))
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
                    .flex()
                    .flex_row()
                    .justify_between()
                    .text_size(px(11.0))
                    .child(div().text_color(hsla(p.text_dim)).child(label.to_string()))
                    .child(div().text_color(hsla(p.text)).child(val))
            };
            fleet_card = fleet_card
                .child(row("Open tabs", f.tabs.to_string()))
                .child(row(
                    "Panes (Local / SSH)",
                    format!("{} / {}", f.local_panes, f.ssh_panes),
                ))
                .child(row(
                    "Telnet / Serial / Files",
                    format!(
                        "{} / {} / {}",
                        f.telnet_panes, f.serial_panes, f.files_panes
                    ),
                ));
            if f.remote_desktop_panes > 0 {
                fleet_card =
                    fleet_card.child(row("Remote desktop", f.remote_desktop_panes.to_string()));
            }
            fleet_card = fleet_card
                .child(row(
                    "Transfers",
                    f.transfers
                        .in_all_windows()
                        .unwrap_or_else(|| "none".to_string()),
                ))
                .child(row("Broadcast", f.broadcast_label.clone()));
        }

        let mut notes_card = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.input_bg))
            .child(self.card_header(
                "w-toggle-notes",
                "Session Scratchpad",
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
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(hsla(p.text_dim))
                            .child(format!("{bytes} / {MAX_SCRATCHPAD_BYTES} bytes")),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(4.0))
                            .child(button(
                                "w-notes-copy",
                                "Copy",
                                ButtonKind::Secondary,
                                !cur.is_empty(),
                                &p,
                                cx.listener(move |this, _e, _w, cx| {
                                    let text = sanitize_notes(this.notes.read(cx).text());
                                    if !text.is_empty() {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                        cx.emit(WidgetsPanelEvent::Toast(
                                            ToastLevel::Info,
                                            "Copied scratchpad notes.".into(),
                                        ));
                                    }
                                }),
                            ))
                            .child(button(
                                "w-notes-clear",
                                "Clear",
                                ButtonKind::Ghost,
                                !cur.is_empty(),
                                &p,
                                cx.listener(|this, _e, _w, cx| {
                                    this.notes.update(cx, |f, cx| f.clear(cx));
                                    cx.notify();
                                }),
                            )),
                    ),
            );
        }

        let mut clock_card = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.input_bg))
            .child(self.card_header(
                "w-toggle-clock",
                "Clock & Uptime",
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
                        .flex()
                        .flex_row()
                        .justify_between()
                        .text_size(px(11.0))
                        .child(div().text_color(hsla(p.text_dim)).child("UTC"))
                        .child(div().text_color(hsla(p.text)).child(utc_str)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_between()
                        .text_size(px(11.0))
                        .child(div().text_color(hsla(p.text_dim)).child("Local"))
                        .child(div().text_color(hsla(p.text)).child(local_str)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_between()
                        .text_size(px(11.0))
                        .child(div().text_color(hsla(p.text_dim)).child("Uptime"))
                        .child(div().text_color(hsla(p.text)).child(uptime_str)),
                );
        }

        let body = scroll_container("widgets-scroll", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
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
            .flex()
            .flex_col()
            .size_full()
            .bg(hsla(p.panel))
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
    fn notes_sanitizer_strips_control_chars_and_bounds_length() {
        let dirty = "hello\x1b[31m\x00\nworld\t!";
        assert_eq!(sanitize_notes(dirty), "hello[31m\nworld\t!");

        let huge = "a".repeat(MAX_SCRATCHPAD_BYTES + 100);
        assert_eq!(sanitize_notes(&huge).len(), MAX_SCRATCHPAD_BYTES);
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
                WidgetsPanel::new(window, cx)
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
