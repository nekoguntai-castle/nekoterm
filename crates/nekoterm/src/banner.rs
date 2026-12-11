//! The status strip at the bottom of a tab whose session ended but stays open.
//! Local tabs draw it with `end_banner_sized`; remote tabs (SSH, telnet, serial) with `down_banner`:
//! the reason in plain words, the letters R, E and C as buttons, or the inline edit form.

use crate::disconnect::{Action, FormError, FormKind, Shown, Tone};
use crate::theme::{Theme, hsla};
use crate::ui::flex::LayoutExt;
use crate::ui::text_buffer::Charset;
use crate::ui::text_field::{FieldEvent, MIN_FIELD_WIDTH, TextField};
use alacritty_terminal::vte::ansi::Rgb;
use gpui::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

/// Width of the field in a form row. Never below what the field itself needs
/// ([`MIN_FIELD_WIDTH`]): a narrower box would let the field run out of it under the next label.
pub fn field_width(kind: FormKind, index: usize) -> f32 {
    match (kind, index) {
        (FormKind::Serial, _) => 320.0,
        (_, 1) => MIN_FIELD_WIDTH,
        _ => 220.0,
    }
}

/// Words of a banner line, each with the punctuation around it ("key)" stays one piece).
pub fn banner_words(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

/// A line that wraps only between words. gpui's own wrapping may break before any punctuation,
/// so a narrow pane showed a lone ")" on the last line of a headline (rc.4 on-screen follow-up).
fn word_wrapped(text: &str, font_size: f32) -> gpui::Div {
    div()
        .hbox()
        .flex_wrap()
        .gap_x(px(font_size * 0.3))
        .children(
            banner_words(text)
                .into_iter()
                // A word keeps its width, but one longer than the line may shrink to it and break
                // inside (a long path in a detail), instead of being cut off.
                .map(|w| div().min_w_0().child(w.to_string())),
        )
}
pub fn end_banner_sized(
    theme: &Theme,
    font_family: SharedString,
    font_size: f32,
    msg: String,
    color: Rgb,
) -> AnyElement {
    div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .px_3()
        .py_1()
        .bg(hsla(theme.tab_bar_bg))
        .border_t_1()
        .border_color(hsla(color))
        .child(
            div()
                .font_family(font_family)
                .text_size(px(font_size))
                .text_color(hsla(color))
                .child(word_wrapped(&msg, font_size)),
        )
        .into_any_element()
}

/// The inline form of "Edit and retry": one text field per value of [`FormKind::labels`].
/// It exists only while its view's session is down; the view drops it when a new attempt starts.
pub struct EditForm {
    kind: FormKind,
    fields: Vec<Entity<TextField>>,
    pub error: Option<FormError>,
    /// What the first field held when the form opened, and when: the character event of the key that
    /// opened it must not stay in the field.
    initial0: String,
    opened: std::time::Instant,
    opener: char,
    _subs: Vec<Subscription>,
}

impl EditForm {
    /// Open the form with `initial` values (in the order of the labels). `on_event` receives what
    /// the fields report (Enter, Esc, a change).
    pub fn open<V: 'static>(
        kind: FormKind,
        initial: &[String],
        opener: char,
        on_event: impl Fn(&mut V, &FieldEvent, &mut Window, &mut Context<V>) + Clone + 'static,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> EditForm {
        let mut fields = Vec::new();
        let mut subs = Vec::new();
        for i in 0..kind.labels().len() {
            let text = initial.get(i).cloned().unwrap_or_default();
            let digits = i == 1 && kind != FormKind::Serial;
            let f = cx.new(|cx| {
                let t = TextField::new(format!("disconnect-edit-{i}"), cx)
                    .with_text(&text)
                    .with_max_chars(if digits { 5 } else { 253 });
                if digits {
                    t.with_charset(Charset::Digits)
                } else {
                    t
                }
            });
            let cb = on_event.clone();
            subs.push(
                cx.subscribe_in(&f, window, move |this, _f, ev: &FieldEvent, window, cx| {
                    cb(this, ev, window, cx)
                }),
            );
            fields.push(f);
        }
        if let Some(first) = fields.first() {
            first.update(cx, |f, _| f.focus(window));
        }
        EditForm {
            kind,
            fields,
            error: None,
            initial0: initial.first().cloned().unwrap_or_default(),
            opened: std::time::Instant::now(),
            opener,
            _subs: subs,
        }
    }

    /// Right after opening, take the opening key's own character back out of the first field.
    pub fn undo_opening_echo(&mut self, cx: &mut gpui::App) {
        if self.opened.elapsed() > std::time::Duration::from_millis(250) {
            return;
        }
        let Some(f) = self.fields.first() else {
            return;
        };
        let now = f.read(cx).text().to_string();
        if crate::disconnect::opening_key_echo(&self.initial0, &now, self.opener) {
            let back = self.initial0.clone();
            f.update(cx, |f, cx| f.set_text(&back, cx));
        }
    }

    pub fn kind(&self) -> FormKind {
        self.kind
    }

    pub fn values(&self, cx: &gpui::App) -> Vec<String> {
        self.fields
            .iter()
            .map(|f| f.read(cx).text().to_string())
            .collect()
    }

    pub fn handles(&self, cx: &gpui::App) -> Vec<gpui::FocusHandle> {
        use gpui::Focusable as _;
        self.fields
            .iter()
            .map(|f| f.read(cx).focus_handle(cx))
            .collect()
    }

    pub fn mark_error(&mut self, e: Option<FormError>, cx: &mut gpui::App) {
        self.error = e;
        for f in &self.fields {
            f.update(cx, |f, cx| f.set_invalid(e.is_some(), cx));
        }
    }
}

/// What a click on the banner means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Act(Action),
    /// Stop an active auto-reconnect countdown and keep the banner open.
    CancelAutoReconnect,
    /// Retry with the form's values.
    Submit,
    /// Pin the certificate the RDP server showed and connect again (a button only, no key).
    TrustCertificate,
    /// Close the form, back to the banner.
    Back,
}

/// What the banner shows.
pub struct DownBanner<'a> {
    pub shown: &'a Shown,
    /// Extra lines made by NekoTerm (attempt counts, a warning about a saved password).
    pub notes: Vec<String>,
    /// What Reconnect will connect to (`host:port`, or the device).
    pub reconnect_to: String,
    /// A reconnect was asked for and has not started: the letters are inert.
    pub pending: bool,
    /// Seconds until Reconnect works again (retry back-off), if any.
    pub wait: Option<u64>,
    /// Active auto-reconnect countdown, shown calmly above the R/E/C buttons.
    pub auto_reconnect: Option<crate::reconnect::CountdownDisplay>,
    pub form: Option<&'a EditForm>,
    pub hint: &'static str,
    /// Offer "Trust the new certificate" (an RDP certificate that no longer matches its pin).
    pub offer_trust: bool,
}

/// The colour of a down banner: the error colour for a failure, a calmer one for a normal close.
fn banner_color(theme: &Theme, tone: Tone) -> Rgb {
    match tone {
        Tone::Failure => theme.ansi[9],
        Tone::Calm => theme.ansi[12],
    }
}

/// The text of the Reconnect button (with its target and any back-off wait).
fn reconnect_text(m: &DownBanner<'_>) -> String {
    let a = Action::Reconnect;
    let mut text = format!("{}  {} to {}", a.letter(), a.label(), m.reconnect_to);
    if let Some(s) = m.wait {
        text = format!("{text} (in {s} s)");
    }
    text
}

/// The banner's layout for the fit rule of `pane_question` (the same rows `down_banner_body` draws).
pub fn down_banner_shape(m: &DownBanner<'_>) -> crate::pane_question::Shape {
    use crate::pane_question::{BANNER_FRAME, Row, Shape};
    // A banner button: `px(8)` each side and a 1 px border.
    const BTN: f32 = 18.0;
    let mut rows = vec![Row::text(&m.shown.headline)];
    if let Some(d) = &m.shown.detail {
        rows.push(Row::text(&format!(
            "Details (from the system or server, not NekoTerm): {d}"
        )));
    }
    rows.extend(m.notes.iter().map(|n| Row::text(n)));
    if let Some(form) = m.form {
        rows.push(Row::Pieces(
            form.kind()
                .labels()
                .iter()
                .enumerate()
                .map(|(i, l)| (l.chars().count() + 1, 6.0 + field_width(form.kind(), i)))
                .collect(),
        ));
        if let Some(e) = form.error {
            rows.push(Row::text(e.message()));
        }
        rows.push(Row::text(m.hint));
        rows.push(Row::Pieces(vec![(12, BTN), (9, BTN)]));
    } else if m.pending {
        rows.push(Row::text("Reconnecting..."));
    } else {
        if let Some(cd) = m.auto_reconnect {
            rows.push(Row::Pieces(vec![
                (cd.text().chars().count(), 0.0),
                ("Cancel".chars().count(), BTN),
            ]));
        }
        let mut buttons: Vec<(usize, f32)> = Action::ALL
            .iter()
            .map(|a| match a {
                Action::Reconnect => (reconnect_text(m).chars().count(), BTN),
                a => (a.label().chars().count() + 3, BTN),
            })
            .collect();
        if m.offer_trust {
            buttons.push((
                "Trust the new certificate and reconnect".chars().count(),
                BTN,
            ));
        }
        rows.push(Row::Pieces(buttons));
    }
    Shape {
        frame: BANNER_FRAME,
        rows,
    }
}

/// The banner of a remote session that is down, drawn as a strip at the bottom of its pane.
pub fn down_banner<V: 'static>(
    theme: &Theme,
    font_family: SharedString,
    font_size: f32,
    m: DownBanner<'_>,
    cx: &mut Context<V>,
    run: impl Fn(&mut V, Click, &mut Window, &mut Context<V>) + Clone + 'static,
) -> AnyElement {
    let color = banner_color(theme, m.shown.tone);
    div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .px_3()
        .py_1()
        .bg(hsla(theme.tab_bar_bg))
        .border_t_1()
        .border_color(hsla(color))
        .child(down_banner_body(theme, font_family, font_size, m, cx, run))
        .into_any_element()
}

/// The content of the banner: the reason in plain words, the letters as buttons, or the edit form.
/// Drawn inside the pane by [`down_banner`], or in the window's dialog when the pane is too small
/// (`pane_question`). `run` receives the clicks.
pub fn down_banner_body<V: 'static>(
    theme: &Theme,
    font_family: SharedString,
    font_size: f32,
    m: DownBanner<'_>,
    cx: &mut Context<V>,
    run: impl Fn(&mut V, Click, &mut Window, &mut Context<V>) + Clone + 'static,
) -> gpui::Div {
    let color = banner_color(theme, m.shown.tone);
    let button = |id: &'static str, text: String, click: Click, cx: &mut Context<V>| {
        let run = run.clone();
        div()
            .id(id)
            .debug_selector(move || id.into())
            .flex_none()
            .px(px(8.0))
            .py(px(1.0))
            .rounded(px(3.0))
            .border_1()
            .border_color(hsla(color))
            .text_color(hsla(color))
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(color).opacity(0.18)))
            // A click on the banner must not take the keyboard from the terminal.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _e, window, cx| run(this, click, window, cx)))
            .child(text)
    };
    let mut col = div()
        .vbox()
        .gap(px(3.0))
        .font_family(font_family)
        .text_size(px(font_size))
        .text_color(hsla(color))
        .child(word_wrapped(&m.shown.headline, font_size));
    if let Some(d) = &m.shown.detail {
        col = col.child(format!(
            "Details (from the system or server, not NekoTerm): {d}"
        ));
    }
    for n in &m.notes {
        col = col.child(n.clone());
    }
    if let Some(form) = m.form {
        // A label and its field stay together at their size and a group never touches the next:
        // when the row is too narrow it wraps instead of squeezing the groups into each other.
        let mut row = div()
            .hbox()
            .flex_wrap()
            .items_center()
            .gap_x(px(16.0))
            .gap_y(px(6.0));
        for (i, (label, f)) in form.kind().labels().iter().zip(&form.fields).enumerate() {
            let w = field_width(form.kind(), i);
            row = row.child(
                div()
                    .hbox()
                    .flex_none()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().flex_none().child(format!("{label}:")))
                    .child(div().w(px(w)).flex_none().child(f.clone())),
            );
        }
        col = col.child(row);
        if let Some(e) = form.error {
            col = col.child(e.message());
        }
        col = col.child(m.hint);
        col = col.child(
            div()
                .hbox()
                .flex_wrap()
                .gap_x(px(8.0))
                .gap_y(px(6.0))
                .child(button(
                    "disconnect-retry",
                    "Enter  Retry".into(),
                    Click::Submit,
                    cx,
                ))
                .child(button(
                    "disconnect-back",
                    "Esc  Back".into(),
                    Click::Back,
                    cx,
                )),
        );
    } else if m.pending {
        col = col.child("Reconnecting...");
    } else {
        if let Some(cd) = m.auto_reconnect {
            let calm = hsla(theme.ansi[12]);
            let cancel_btn = {
                let run = run.clone();
                div()
                    .id("disconnect-auto-cancel")
                    .debug_selector(|| "disconnect-auto-cancel".into())
                    .flex_none()
                    .px(px(8.0))
                    .py(px(1.0))
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(calm)
                    .text_color(calm)
                    .cursor_pointer()
                    .hover(move |s| s.bg(calm.opacity(0.18)))
                    // A click on the banner must not take the keyboard from the terminal.
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _e, window, cx| {
                        run(this, Click::CancelAutoReconnect, window, cx)
                    }))
                    .child("Cancel")
            };
            col = col.child(
                div()
                    .hbox()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(8.0))
                    .gap_y(px(6.0))
                    .text_color(calm)
                    .child(word_wrapped(&cd.text(), font_size))
                    .child(cancel_btn),
            );
        }
        // Whole buttons wrap onto a second line in a narrow pane instead of running off its edge.
        let mut row = div().hbox().flex_wrap().gap_x(px(8.0)).gap_y(px(6.0));
        for a in Action::ALL {
            let id = match a {
                Action::Reconnect => "disconnect-r",
                Action::Edit => "disconnect-e",
                Action::Close => "disconnect-c",
            };
            let text = match a {
                Action::Reconnect => reconnect_text(&m),
                a => format!("{}  {}", a.letter(), a.label()),
            };
            row = row.child(button(id, text, Click::Act(a), cx));
        }
        if m.offer_trust {
            row = row.child(button(
                "disconnect-trust",
                "Trust the new certificate and reconnect".to_string(),
                Click::TrustCertificate,
                cx,
            ));
        }
        col = col.child(row);
    }
    col
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closing_bracket_stays_with_its_word() {
        // rc.4 on-screen follow-up: a narrow pane wrapped a lone ")" onto the last line.
        let w =
            banner_words("The private key could not be used (wrong passphrase or unsupported key)");
        assert_eq!(w.last().copied(), Some("key)"));
        assert_eq!(w.first().copied(), Some("The"));
        assert!(w.iter().all(|x| !x.contains(' ')));
    }

    #[test]
    fn no_field_is_given_a_box_narrower_than_its_own_minimum() {
        for kind in [
            FormKind::Ssh,
            FormKind::Telnet { has_user: true },
            FormKind::Telnet { has_user: false },
            FormKind::Serial,
            FormKind::Rdp,
            FormKind::Vnc,
        ] {
            for i in 0..kind.labels().len() {
                assert!(
                    field_width(kind, i) >= MIN_FIELD_WIDTH,
                    "{kind:?} field {i}: the box is narrower than the field, which would run under the next label"
                );
            }
        }
    }

    #[test]
    fn auto_reconnect_countdown_adds_a_shape_row_above_buttons() {
        let shown = crate::disconnect::Reason::ConnectionLost("dropped".into()).shown();
        let base = DownBanner {
            shown: &shown,
            notes: Vec::new(),
            reconnect_to: "host.example:22".into(),
            pending: false,
            wait: None,
            auto_reconnect: None,
            form: None,
            hint: "",
            offer_trust: false,
        };
        let with_cd = DownBanner {
            shown: &shown,
            notes: Vec::new(),
            reconnect_to: "host.example:22".into(),
            pending: false,
            wait: None,
            auto_reconnect: Some(crate::reconnect::CountdownDisplay {
                remaining_secs: 4,
                attempt: 1,
                max_attempts: 5,
            }),
            form: None,
            hint: "",
            offer_trust: false,
        };
        assert_eq!(
            down_banner_shape(&with_cd).rows.len(),
            down_banner_shape(&base).rows.len() + 1
        );
    }

    #[cfg(not(windows))]
    struct BannerProbe {
        theme: Theme,
        clicks: Vec<Click>,
        countdown: Option<crate::reconnect::CountdownDisplay>,
    }

    #[cfg(not(windows))]
    impl gpui::Render for BannerProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let shown = crate::disconnect::Reason::ConnectionLost("dropped".into()).shown();
            let banner = DownBanner {
                shown: &shown,
                notes: Vec::new(),
                reconnect_to: "host.example:22".into(),
                pending: false,
                wait: None,
                auto_reconnect: self.countdown,
                form: None,
                hint: "",
                offer_trust: false,
            };
            div().size_full().relative().child(down_banner(
                &self.theme,
                "monospace".into(),
                13.0,
                banner,
                cx,
                |this, click, _w, cx| {
                    this.clicks.push(click);
                    if click == Click::CancelAutoReconnect {
                        this.countdown = None;
                        cx.notify();
                    }
                },
            ))
        }
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn down_banner_auto_reconnect_cancel_button_fires_click_and_keeps_rec(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx): (_, &mut gpui::VisualTestContext) =
            cx.add_window_view(|_, _| BannerProbe {
                theme: Theme::dark(),
                clicks: Vec::new(),
                countdown: Some(crate::reconnect::CountdownDisplay {
                    remaining_secs: 4,
                    attempt: 1,
                    max_attempts: 5,
                }),
            });
        cx.simulate_resize(gpui::size(px(800.0), px(300.0)));
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();

        let btn = cx
            .debug_bounds("disconnect-auto-cancel")
            .expect("Cancel button laid out");
        assert!(
            cx.debug_bounds("disconnect-r").is_some(),
            "Reconnect button laid out alongside countdown"
        );
        cx.simulate_click(btn.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();

        view.read_with(cx, |v, _| {
            assert_eq!(v.clicks, vec![Click::CancelAutoReconnect]);
            assert!(v.countdown.is_none());
        });

        // Clicking R after cancelling auto-reconnect keeps working normally.
        let rec_btn = cx
            .debug_bounds("disconnect-r")
            .expect("Reconnect button laid out after cancel");
        cx.simulate_click(rec_btn.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(
                v.clicks,
                vec![
                    Click::CancelAutoReconnect,
                    Click::Act(crate::disconnect::Action::Reconnect),
                ]
            );
        });
    }
}
