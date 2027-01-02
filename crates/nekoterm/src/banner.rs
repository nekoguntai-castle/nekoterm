//! The status strip at the bottom of a tab whose session ended but stays open.
//! Local tabs draw it with `end_banner_sized`; remote tabs (SSH, telnet, serial) with `down_banner`:
//! the reason in plain words, the buttons Reconnect, Edit and retry and Close (R and E work as keys), or the inline edit form.

use crate::disconnect::{Action, FormError, FormKind, Shown, Tone};
use crate::theme::{Theme, hsla};
use crate::ui::flex::LayoutExt;
use crate::ui::scale::{R_CONTROL, T_BODY};
use crate::ui::text_buffer::Charset;
use crate::ui::text_field::{FieldEvent, MIN_FIELD_WIDTH, TextField};
use alacritty_terminal::vte::ansi::Rgb;
use gpui::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

const PLAIN_SSH: &str = "Connect with plain SSH";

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

/// What a click on the banner (or on its window) means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Act(Action),
    /// Stop an active auto-reconnect countdown and keep the banner open.
    CancelAutoReconnect,
    /// Connect again as plain SSH (a Mosh or Eternal Terminal session that did not start).
    PlainSsh,
    /// Retry with the form's values.
    Submit,
    /// Pin the certificate the RDP server showed and connect again. Only the button inside the
    /// Review window gives it: no key, and never Enter.
    TrustCertificate,
    /// Close the "Edit and retry" window, back to the banner.
    Back,
    /// Open or close the banner's Details.
    ToggleDetails,
    /// Close the certificate Review window without trusting anything.
    CloseReview,
}

/// The two fingerprints of a changed RDP certificate, for the Review window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CertChange<'a> {
    pub pinned: &'a str,
    pub presented: &'a str,
}

/// What the banner shows.
pub struct DownBanner<'a> {
    pub shown: &'a Shown,
    /// Short lines made by NekoTerm that stay in view (the "wait a second" note).
    pub notes: Vec<String>,
    /// Lines made by NekoTerm that go behind Details, after the reason's own explanation (attempt
    /// counts, a password that Reconnect sends again, toggles that differ from the bookmark).
    pub more: Vec<String>,
    /// What Reconnect will connect to (`host:port`, or the device). Named under Details.
    pub reconnect_to: String,
    /// A reconnect was asked for and has not started: the letters are inert.
    pub pending: bool,
    /// Seconds until Reconnect works again (retry back-off), if any.
    pub wait: Option<u64>,
    /// Active auto-reconnect countdown, shown calmly above the buttons.
    pub auto_reconnect: Option<crate::reconnect::CountdownDisplay>,
    /// The "Edit and retry" form. While it is open the views show it in a window, never in the
    /// pane (`pane_question`): a banner holds no text field.
    pub form: Option<&'a EditForm>,
    /// The lines under the form's title (`disconnect::form_hint`).
    pub hint: &'static [&'static str],
    /// A changed RDP certificate: the first button is "Review…" (both fingerprints and the trust
    /// button, in a window) instead of Reconnect.
    pub cert: Option<CertChange<'a>>,
    /// The Review window is open (only with `cert`).
    pub review_open: bool,
    /// A stored RDP pin that cannot be read: the first button opens the list of pinned
    /// certificates (Settings, Security) instead of reconnecting.
    pub open_pins: bool,
    /// Details is open.
    pub details_open: bool,
    /// The first button says "Try again": nothing was connected yet.
    pub try_again: bool,
    /// A "Connect with plain SSH" button beside it.
    pub plain_ssh: bool,
}

/// The colour of a down banner: the error colour for a failure and a security warning, a calmer
/// one for a normal close.
fn banner_color(theme: &Theme, tone: Tone) -> Rgb {
    match tone {
        Tone::Failure | Tone::Security => theme.ansi[9],
        Tone::Calm => theme.ansi[12],
    }
}

/// `a` moved towards `b` by `t` (0 to 1).
fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let m = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Rgb {
        r: m(a.r, b.r),
        g: m(a.g, b.g),
        b: m(a.b, b.b),
    }
}

/// Black or white, whichever reads better on `bg`.
fn ink_on(bg: Rgb) -> Rgb {
    let l = 0.2126 * f32::from(bg.r) + 0.7152 * f32::from(bg.g) + 0.0722 * f32::from(bg.b);
    if l > 140.0 {
        Rgb { r: 0, g: 0, b: 0 }
    } else {
        Rgb {
            r: 255,
            g: 255,
            b: 255,
        }
    }
}

/// The ground of the strip: the tab bar's, tinted with the error colour for a security warning.
pub fn banner_ground(theme: &Theme, tone: Tone) -> Rgb {
    match tone {
        Tone::Security => mix(theme.tab_bar_bg, theme.ansi[9], 0.22),
        _ => theme.tab_bar_bg,
    }
}

/// The text of the first button: Review for a changed certificate, else Reconnect (with any
/// back-off wait). The target is named under Details, not on the button.
fn first_button_text(m: &DownBanner<'_>) -> String {
    if m.cert.is_some() {
        return format!(
            "{}  Review...",
            Action::Reconnect.key_hint().unwrap_or_default()
        );
    }
    if m.open_pins {
        return format!(
            "{}  Pinned list...",
            Action::Reconnect.key_hint().unwrap_or_default()
        );
    }
    // Trusting a certificate is only ever the button, never a bare key: no letter on it.
    if m.shown.accept_cert {
        return "Trust and reconnect".into();
    }
    if m.shown.reconnect_without_gfx {
        return format!(
            "{}  Reconnect without the graphics pipeline",
            Action::Reconnect.key_hint().unwrap_or_default()
        );
    }
    // No "(in N s)": the banner is not redrawn each second, so the number never counted down
    // (A3-13).
    if m.try_again {
        let key = Action::Reconnect.key_hint().unwrap_or_default();
        return format!("{key}  Try again");
    }
    let a = Action::Reconnect;
    format!("{}  {}", a.key_hint().unwrap_or_default(), a.label())
}

/// The words of the mark in front of the headline: a security warning says so in words, not only
/// in colour.
fn mark_text(tone: Tone) -> &'static str {
    match tone {
        Tone::Failure => "!",
        Tone::Calm => "i",
        Tone::Security => "! Security",
    }
}

/// The lines Details shows, in order: the reason's explanation, the system's or server's own text
/// (said to be theirs), the view's lines, and where Reconnect goes.
pub fn details_lines(m: &DownBanner<'_>) -> Vec<String> {
    let mut v = m.shown.explain.clone();
    if let Some(d) = &m.shown.detail {
        v.push(format!("From the server or system: {d}"));
    }
    v.extend(m.more.iter().cloned());
    if let Some(s) = m.wait {
        v.push(format!("Reconnect works again in about {s} s."));
    }
    if m.cert.is_none() && !m.reconnect_to.is_empty() {
        v.push(format!("Reconnect goes to {}.", m.reconnect_to));
    }
    v
}

/// The label of the Details switch.
fn details_label(open: bool) -> &'static str {
    if open { "Hide details" } else { "Details" }
}

/// The banner's layout for the fit rule of `pane_question` (the same rows `down_banner_body` draws).
/// The form and the Review window are never drawn in a pane (the views send them to a window),
/// so their shape is only the size of that window's content.
pub fn down_banner_shape(m: &DownBanner<'_>) -> crate::pane_question::Shape {
    use crate::pane_question::{BANNER_FRAME, Row, Shape};
    // A banner button: `px(8)` each side and a 1 px border.
    const BTN: f32 = 18.0;
    let mut rows = Vec::new();
    if let Some(form) = m.form {
        rows.extend(m.hint.iter().map(|h| Row::text(h)));
        for (i, l) in form.kind().labels().iter().enumerate() {
            rows.push(Row::Pieces(vec![(
                l.chars().count() + 1,
                6.0 + field_width(form.kind(), i),
            )]));
        }
        if let Some(e) = form.error {
            rows.push(Row::text(e.message()));
        }
        rows.push(Row::Pieces(vec![(6, BTN), (5, BTN)]));
        return Shape {
            frame: BANNER_FRAME,
            rows,
        };
    }
    if m.details_open {
        rows.extend(details_lines(m).iter().map(|l| Row::text(l)));
    }
    rows.extend(m.notes.iter().map(|n| Row::text(n)));
    // The headline with its mark and the Details switch: drawn on the buttons' line when there is
    // room, counted here as a line of its own.
    rows.push(Row::text(&format!(
        "{} {} {}",
        mark_text(m.shown.tone),
        m.shown.headline,
        details_label(m.details_open)
    )));
    if m.pending {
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
                Action::Reconnect => (first_button_text(m).chars().count(), BTN),
                a => (a.button_text().chars().count(), BTN),
            })
            .collect();
        if m.plain_ssh {
            buttons.push((PLAIN_SSH.len(), BTN));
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
    let tone = m.shown.tone;
    let color = banner_color(theme, tone);
    let strip = div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .px_3()
        .py_1()
        .bg(hsla(banner_ground(theme, tone)))
        .border_color(hsla(color));
    let strip = if tone == Tone::Security {
        strip.border_t_2()
    } else {
        strip.border_t_1()
    };
    strip
        .child(down_banner_body(theme, font_family, font_size, m, cx, run))
        .into_any_element()
}

/// The content of the banner: one line (mark, headline, Details, three buttons), with Details
/// above it when open. When the form or the Review window is open, their content instead (the
/// views show those only in a window). Drawn inside the pane by [`down_banner`], or in the
/// window's dialog when the pane is too small (`pane_question`). `run` receives the clicks.
pub fn down_banner_body<V: 'static>(
    theme: &Theme,
    font_family: SharedString,
    font_size: f32,
    m: DownBanner<'_>,
    cx: &mut Context<V>,
    run: impl Fn(&mut V, Click, &mut Window, &mut Context<V>) + Clone + 'static,
) -> gpui::Div {
    if let Some(form) = m.form {
        return edit_window_body(form, m.hint, cx, run);
    }
    if let (Some(cert), true) = (m.cert, m.review_open) {
        return review_window_body(cert, cx, run);
    }
    let tone = m.shown.tone;
    let color = banner_color(theme, tone);
    let ground = banner_ground(theme, tone);
    let button = |id: &'static str, text: String, click: Click, cx: &mut Context<V>| {
        let run = run.clone();
        div()
            .id(id)
            .debug_selector(move || id.into())
            .flex_none()
            .px(px(8.0))
            .py(px(1.0))
            .rounded(px(R_CONTROL))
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
        .text_color(hsla(color));
    if m.details_open {
        let dim = mix(theme.foreground, ground, 0.15);
        let mut box_ = div()
            .id("disconnect-details-text")
            .debug_selector(|| "disconnect-details-text".into())
            .vbox()
            .gap(px(2.0))
            .pl(px(8.0))
            .border_l_2()
            .border_color(hsla(color))
            .text_color(hsla(dim));
        for line in details_lines(&m) {
            box_ = box_.child(word_wrapped(&line, font_size));
        }
        col = col.child(box_);
    }
    for n in &m.notes {
        col = col.child(word_wrapped(n, font_size));
    }
    // The mark: a security warning is a filled tag with words; the others a small boxed sign.
    let mark = {
        let d = div()
            .flex_none()
            .px(px(5.0))
            .rounded(px(R_CONTROL))
            .font_weight(gpui::FontWeight::BOLD);
        if tone == Tone::Security {
            d.bg(hsla(color)).text_color(hsla(ink_on(color)))
        } else {
            d.border_1().border_color(hsla(color))
        }
        .child(mark_text(tone))
    };
    let details =
        {
            let run = run.clone();
            let dim = mix(color, ground, 0.35);
            div()
                .id("disconnect-details")
                .debug_selector(|| "disconnect-details".into())
                .flex_none()
                .text_color(hsla(dim))
                .cursor_pointer()
                .hover(move |s| s.text_color(hsla(color)))
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _e, window, cx| {
                    run(this, Click::ToggleDetails, window, cx)
                }))
                .child(details_label(m.details_open))
        };
    let head = div()
        .hbox()
        .flex_wrap()
        .items_center()
        .gap_x(px(8.0))
        .gap_y(px(2.0))
        .child(mark)
        .child(word_wrapped(&m.shown.headline, font_size))
        .child(details);
    if m.pending {
        return col.child(head).child("Reconnecting...");
    }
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
                .rounded(px(R_CONTROL))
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
    // One line: the headline, then the buttons on the right. Whole pieces wrap onto a second line
    // in a narrow pane instead of running off its edge.
    let mut buttons = div().hbox().flex_wrap().gap_x(px(8.0)).gap_y(px(6.0));
    for a in Action::ALL {
        let id = match a {
            Action::Reconnect => "disconnect-r",
            Action::Edit => "disconnect-e",
            Action::Close => "disconnect-c",
        };
        let text = match a {
            Action::Reconnect => first_button_text(&m),
            a => a.button_text(),
        };
        buttons = buttons.child(button(id, text, Click::Act(a), cx));
        if a == Action::Reconnect && m.plain_ssh {
            buttons = buttons.child(button(
                "disconnect-plain-ssh",
                PLAIN_SSH.to_string(),
                Click::PlainSsh,
                cx,
            ));
        }
    }
    col.child(
        div()
            .hbox()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_x(px(16.0))
            .gap_y(px(4.0))
            .child(head)
            .child(buttons),
    )
}

/// The content of the "Edit and retry" window: what an edit keeps, a field per value, and Cancel
/// and Retry. Enter in a field retries, Esc cancels (the fields report those).
fn edit_window_body<V: 'static>(
    form: &EditForm,
    hint: &'static [&'static str],
    cx: &mut Context<V>,
    run: impl Fn(&mut V, Click, &mut Window, &mut Context<V>) + Clone + 'static,
) -> gpui::Div {
    let p = crate::ui::palette::current(cx);
    let mut col = div()
        .vbox()
        .gap(px(10.0))
        .text_size(px(T_BODY))
        .text_color(hsla_p(p.text));
    let mut lines = div().vbox().gap(px(2.0));
    for (i, h) in hint.iter().enumerate() {
        let c = if i == 0 { p.text } else { p.text_dim };
        lines = lines.child(div().text_color(hsla_p(c)).child(*h));
    }
    col = col.child(lines);
    // Host and port share the first line (the owner's review of the mock-up); the user name, if
    // any, has the next one. The label column keeps the fields lined up.
    let mut grid = div().vbox().gap(px(8.0));
    let mut line = div()
        .hbox()
        .flex_wrap()
        .items_center()
        .gap_x(px(10.0))
        .gap_y(px(8.0));
    for (i, (label, f)) in form.kind().labels().iter().zip(&form.fields).enumerate() {
        f.update(cx, |f, _| f.set_palette(p));
        let w = field_width(form.kind(), i).max(MIN_FIELD_WIDTH);
        // The port's label follows the host's field; every other label starts a line.
        let label_w = if i == 1 { None } else { Some(64.0) };
        if i >= 2 {
            grid = grid.child(line);
            line = div()
                .hbox()
                .flex_wrap()
                .items_center()
                .gap_x(px(10.0))
                .gap_y(px(8.0));
        }
        let mut l = div()
            .flex_none()
            .text_color(hsla_p(p.text_dim))
            .child(*label);
        if let Some(lw) = label_w {
            l = l.w(px(lw));
        }
        line = line
            .child(l)
            .child(div().w(px(w)).flex_none().child(f.clone()));
    }
    grid = grid.child(line);
    col = col.child(grid);
    if let Some(e) = form.error {
        col = col.child(div().text_color(hsla_p(p.danger)).child(e.message()));
    }
    let back = {
        let run = run.clone();
        crate::ui::widgets::Btn::secondary("disconnect-back", "Cancel", &p)
            .on(cx.listener(move |this, _e, window, cx| run(this, Click::Back, window, cx)))
            .debug_selector(|| "disconnect-back".into())
    };
    let retry = crate::ui::widgets::Btn::primary("disconnect-retry", "Retry", &p)
        .on(cx.listener(move |this, _e, window, cx| run(this, Click::Submit, window, cx)))
        .debug_selector(|| "disconnect-retry".into());
    col.child(
        div()
            .hbox()
            .justify_end()
            .gap(px(8.0))
            .child(back)
            .child(retry),
    )
}

/// The content of the certificate Review window: the two fingerprints side by side and the choice.
/// Cancel is the main button and what Enter and Esc do; trusting takes a click on its own button.
fn review_window_body<V: 'static>(
    cert: CertChange<'_>,
    cx: &mut Context<V>,
    run: impl Fn(&mut V, Click, &mut Window, &mut Context<V>) + Clone + 'static,
) -> gpui::Div {
    let p = crate::ui::palette::current(cx);
    let print = |title: &'static str, fp: &str, edge: nekoterm_store::Color| {
        div()
            .flex_1()
            .min_w_0()
            .vbox()
            .gap(px(3.0))
            .p(px(8.0))
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla_p(edge))
            .bg(hsla_p(p.input_bg))
            .child(div().text_color(hsla_p(p.text_dim)).child(title))
            .child(div().min_w_0().child(crate::ui::display::message_text(fp)))
    };
    let trust = {
        let run = run.clone();
        crate::ui::widgets::Btn::danger("disconnect-trust", "Trust and reconnect", &p)
            .on(cx.listener(move |this, _e, window, cx| {
                run(this, Click::TrustCertificate, window, cx)
            }))
            .debug_selector(|| "disconnect-trust".into())
    };
    let cancel = crate::ui::widgets::Btn::primary("disconnect-review-cancel", "Cancel", &p)
        .on(cx.listener(move |this, _e, window, cx| run(this, Click::CloseReview, window, cx)))
        .debug_selector(|| "disconnect-review-cancel".into());
    div()
        .vbox()
        .gap(px(10.0))
        .text_size(px(T_BODY))
        .text_color(hsla_p(p.text))
        .child(REVIEW_TEXT)
        .child(
            div()
                .hbox()
                .flex_wrap()
                .gap(px(10.0))
                .child(print("Trusted before", cert.pinned, p.border))
                .child(print("Shown now", cert.presented, p.danger)),
        )
        .child(
            div()
                .hbox()
                .justify_end()
                .gap(px(8.0))
                .child(trust)
                .child(cancel),
        )
}

/// The one line above the fingerprints in the Review window.
pub const REVIEW_TEXT: &str = "Trust the new certificate only if you know the server was reinstalled or its certificate renewed.";

/// The compact mark a pane shows in place of a question it is too small for (or set aside):
/// what it waits for, and that a click brings the question up (in the window's dialog).
pub fn question_mark<V: 'static>(
    kind: crate::pane_question::Kind,
    pal: &crate::ui::palette::Palette,
    cx: &mut Context<V>,
    on_click: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> AnyElement {
    let chip = div()
        .id("question-mark")
        .debug_selector(|| "question-mark".into())
        .max_w_full()
        .px_2()
        .py_1()
        .rounded(px(R_CONTROL))
        .bg(hsla_p(pal.raised))
        .border_2()
        .border_color(hsla_p(pal.warn))
        .text_color(hsla_p(pal.text))
        .text_size(px(crate::ui::scale::T_SMALL))
        .cursor_pointer()
        .child(format!("Needs you: {}. Click to answer.", kind.short()))
        .on_click(cx.listener(move |this, _e, window, cx| on_click(this, window, cx)));
    let place = div()
        .absolute()
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .p_1();
    let place = if matches!(
        kind,
        crate::pane_question::Kind::Disconnected
            | crate::pane_question::Kind::EditRetry
            | crate::pane_question::Kind::CertReview
    ) {
        place.bottom_0()
    } else {
        place.top_0().bottom_0().items_center()
    };
    place.child(chip).into_any_element()
}

/// Render the banner body for a window dialog targeting question `id`, routing clicks only while
/// `current_id(this) == Some(id)`.
#[allow(clippy::too_many_arguments)]
pub fn window_banner_body<V: 'static>(
    id: crate::pane_question::QuestionId,
    theme: &Theme,
    font_family: SharedString,
    font_size: f32,
    m: DownBanner<'_>,
    cx: &mut Context<V>,
    current_id: impl Fn(&V) -> Option<crate::pane_question::QuestionId> + Clone + 'static,
    on_click: impl Fn(&mut V, Click, &mut Window, &mut Context<V>) + Clone + 'static,
) -> AnyElement {
    down_banner_body(
        theme,
        font_family,
        font_size,
        m,
        cx,
        move |this: &mut V, c, window, cx| {
            if current_id(this) == Some(id) {
                on_click(this, c, window, cx);
            }
        },
    )
    .into_any_element()
}

/// Where a floating [`notice_stack`] sits inside its pane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NoticeAnchor {
    /// Top-right corner (`top: 0, right: 0`).
    TopRight,
    /// Top-left corner below a bar of `top_px` height (`top: top_px, left: 0`).
    TopLeft(f32),
}

/// Floating notice stack overlay drawn over a pane (used by SSH and stream views).
/// `items` yields `(original_index, message)` so reverse/capped views keep stable IDs and
/// pass the original index to `on_dismiss`.
#[allow(clippy::too_many_arguments)]
pub fn notice_stack<'a, V: 'static>(
    items: impl IntoIterator<Item = (usize, &'a str)>,
    anchor: NoticeAnchor,
    prefix: Option<&'static str>,
    item_id: &'static str,
    dismiss_id: &'static str,
    pal: &crate::ui::palette::Palette,
    cx: &mut Context<V>,
    on_dismiss: impl Fn(&mut V, usize, &mut Context<V>) + Clone + 'static,
) -> Option<AnyElement> {
    let mut iter = items.into_iter().peekable();
    iter.peek()?;
    let mut col = div()
        .absolute()
        .max_w(px(520.0))
        .min_w_0()
        .vbox()
        .gap_1()
        .p_2();
    col = match anchor {
        NoticeAnchor::TopRight => col.top_0().right_0(),
        NoticeAnchor::TopLeft(top) => col.top(px(top)).left_0(),
    };
    for (i, n) in iter {
        let dismiss = on_dismiss.clone();
        let mut row = div()
            .id((item_id, i))
            .flex()
            .min_w_0()
            .overflow_hidden()
            .gap_2()
            .px_2()
            .py_1()
            .rounded(px(R_CONTROL))
            .bg(hsla_p(pal.raised))
            .border_1()
            .border_color(hsla_p(pal.warn))
            .text_color(hsla_p(pal.text))
            .text_size(px(crate::ui::scale::T_SMALL));
        if let Some(label) = prefix {
            row = row.child(
                div()
                    .flex_none()
                    .text_color(hsla_p(pal.accent_fg))
                    .child(label),
            );
        }
        row = row
            .child(div().flex_1().min_w_0().child(n.to_string()))
            .child(
                div()
                    .id((dismiss_id, i))
                    .debug_selector(move || format!("{dismiss_id}-{i}"))
                    .cursor_pointer()
                    .px_1()
                    .text_color(hsla_p(pal.text_dim))
                    .child("\u{00d7}")
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        dismiss(this, i, cx);
                    })),
            );
        col = col.child(row);
    }
    Some(col.into_any_element())
}

fn hsla_p(c: nekoterm_store::Color) -> gpui::Hsla {
    crate::ui::palette::hsla(c)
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
            more: Vec::new(),
            reconnect_to: "host.example:22".into(),
            pending: false,
            wait: None,
            auto_reconnect: None,
            form: None,
            hint: &[],
            cert: None,
            review_open: false,
            open_pins: false,
            details_open: false,
            try_again: false,
            plain_ssh: false,
        };
        let with_cd = DownBanner {
            shown: &shown,
            notes: Vec::new(),
            more: Vec::new(),
            reconnect_to: "host.example:22".into(),
            pending: false,
            wait: None,
            auto_reconnect: Some(crate::reconnect::CountdownDisplay {
                remaining_secs: 4,
                attempt: 1,
                max_attempts: 5,
            }),
            form: None,
            hint: &[],
            cert: None,
            review_open: false,
            open_pins: false,
            details_open: false,
            try_again: false,
            plain_ssh: false,
        };
        assert_eq!(
            down_banner_shape(&with_cd).rows.len(),
            down_banner_shape(&base).rows.len() + 1
        );
    }

    fn lost() -> crate::disconnect::Shown {
        crate::disconnect::Reason::ConnectionLost("reset \u{1b}[31mby peer".into()).shown()
    }

    fn plain(shown: &crate::disconnect::Shown) -> DownBanner<'_> {
        DownBanner {
            shown,
            notes: Vec::new(),
            more: vec!["Failed 3 times in a row.".into()],
            reconnect_to: "host.example:22".into(),
            pending: false,
            wait: None,
            auto_reconnect: None,
            form: None,
            hint: &[],
            cert: None,
            review_open: false,
            open_pins: false,
            details_open: false,
            try_again: false,
            plain_ssh: false,
        }
    }

    #[test]
    fn details_hold_the_long_text_and_say_whose_words_they_are() {
        let shown = lost();
        let m = plain(&shown);
        let d = details_lines(&m);
        let sys = d
            .iter()
            .find(|l| l.starts_with("From the server or system:"))
            .expect("the system's text, marked as such");
        assert!(!sys.contains('\u{1b}'), "{sys:?}");
        assert!(d.contains(&"Failed 3 times in a row.".to_string()));
        assert_eq!(
            d.last().map(String::as_str),
            Some("Reconnect goes to host.example:22.")
        );
        // The first button no longer carries the target.
        assert_eq!(first_button_text(&m), "Alt+R  Reconnect");
    }

    /// A3-6: an untrusted certificate offers a button that says what it does, without a key.
    #[test]
    fn an_untrusted_certificate_offers_trust_and_reconnect_without_a_letter() {
        let shown = crate::disconnect::Reason::CertUntrusted {
            fingerprint: "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            why: "invalid peer certificate: UnknownIssuer".into(),
        }
        .shown();
        assert!(shown.accept_cert);
        assert_eq!(shown.headline, "Server certificate not trusted");
        assert_eq!(first_button_text(&plain(&shown)), "Trust and reconnect");
        assert!(!shown.headline.contains("UnknownIssuer"));
        let d = details_lines(&plain(&shown)).join("\n");
        assert!(
            d.contains("UnknownIssuer"),
            "the library's words stay behind Details"
        );
    }

    #[test]
    fn rdp_graphics_unsupported_offers_reconnect_without_graphics_pipeline() {
        let shown = crate::disconnect::Reason::RdpGraphicsUnsupported { codec: 0x000B }.shown();
        assert!(shown.reconnect_without_gfx);
        assert_eq!(
            shown.headline,
            "This server uses a picture format NekoTerm cannot show"
        );
        assert_eq!(
            first_button_text(&plain(&shown)),
            "Alt+R  Reconnect without the graphics pipeline"
        );
    }

    #[test]
    fn the_reconnect_button_does_not_show_a_wait_that_never_counts_down() {
        let shown = lost();
        let m = DownBanner {
            wait: Some(7),
            ..plain(&shown)
        };
        assert_eq!(first_button_text(&m), "Alt+R  Reconnect");
    }

    #[test]
    fn closed_details_keep_the_banner_to_its_line_and_buttons() {
        let shown = lost();
        let closed = down_banner_shape(&plain(&shown)).rows.len();
        // The headline line and the button line.
        assert_eq!(closed, 2);
        let mut m = plain(&shown);
        m.details_open = true;
        assert_eq!(
            down_banner_shape(&m).rows.len(),
            closed + details_lines(&m).len()
        );
    }

    #[test]
    fn a_changed_certificate_offers_review_not_reconnect_and_never_trust_on_the_banner() {
        let shown = crate::disconnect::Reason::RdpCertChanged {
            old: "SHA256:old".into(),
            new: "SHA256:new".into(),
        }
        .shown();
        let mut m = plain(&shown);
        m.cert = Some(CertChange {
            pinned: "SHA256:old",
            presented: "SHA256:new",
        });
        assert_eq!(first_button_text(&m), "Alt+R  Review...");
        assert_eq!(mark_text(m.shown.tone), "! Security");
        // A review does not name a reconnect target: Review is not a reconnect.
        assert!(
            !details_lines(&m)
                .iter()
                .any(|l| l.starts_with("Reconnect goes to"))
        );
        // The banner has the same three buttons as any other.
        let buttons = down_banner_shape(&m).rows.last().cloned();
        assert!(
            matches!(buttons, Some(crate::pane_question::Row::Pieces(ref p)) if p.len() == 3),
            "{buttons:?}"
        );
    }

    #[test]
    fn every_tone_has_a_mark_with_words_not_only_a_colour() {
        for t in [Tone::Failure, Tone::Calm, Tone::Security] {
            assert!(!mark_text(t).is_empty());
        }
        assert!(mark_text(Tone::Security).contains("Security"));
        let theme = Theme::dark();
        assert_ne!(
            banner_ground(&theme, Tone::Security),
            banner_ground(&theme, Tone::Failure),
            "a security warning has its own ground"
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
                more: Vec::new(),
                reconnect_to: "host.example:22".into(),
                pending: false,
                wait: None,
                auto_reconnect: self.countdown,
                form: None,
                hint: &[],
                cert: None,
                review_open: false,
                open_pins: false,
                details_open: false,
                try_again: false,
                plain_ssh: false,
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
    #[cfg(not(windows))]
    #[gpui::test]
    fn the_details_switch_is_a_click_of_its_own(cx: &mut gpui::TestAppContext) {
        let (view, cx): (_, &mut gpui::VisualTestContext) =
            cx.add_window_view(|_, _| BannerProbe {
                theme: Theme::dark(),
                clicks: Vec::new(),
                countdown: None,
            });
        cx.simulate_resize(gpui::size(px(800.0), px(300.0)));
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
        let d = cx
            .debug_bounds("disconnect-details")
            .expect("Details switch laid out");
        cx.simulate_click(d.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        view.read_with(cx, |v, _| assert_eq!(v.clicks, vec![Click::ToggleDetails]));
    }

    #[cfg(not(windows))]
    struct OverlayProbe {
        notices: Vec<String>,
        dismissed: Vec<usize>,
        anchor: NoticeAnchor,
        prefix: Option<&'static str>,
        mark_clicked: usize,
    }

    #[cfg(not(windows))]
    impl gpui::Render for OverlayProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let pal = crate::ui::palette::current(cx);
            let mut root = div().size_full().relative().child(question_mark(
                crate::pane_question::Kind::Disconnected,
                &pal,
                cx,
                |this, _w, cx| {
                    this.mark_clicked += 1;
                    cx.notify();
                },
            ));
            if let Some(n) = notice_stack(
                self.notices
                    .iter()
                    .map(String::as_str)
                    .enumerate()
                    .rev()
                    .take(4),
                self.anchor,
                self.prefix,
                "notice",
                "notice-x",
                &pal,
                cx,
                |this, i, cx| {
                    this.dismissed.push(i);
                    if i < this.notices.len() {
                        this.notices.remove(i);
                    }
                    cx.notify();
                },
            ) {
                root = root.child(n);
            }
            root
        }
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn question_mark_and_notice_stack_clicks_dispatch_correctly(cx: &mut gpui::TestAppContext) {
        {
            let (view, cx): (_, &mut gpui::VisualTestContext) =
                cx.add_window_view(|_, _| OverlayProbe {
                    notices: vec!["first".into(), "second".into()],
                    dismissed: Vec::new(),
                    anchor: NoticeAnchor::TopLeft(28.0),
                    prefix: Some("NekoTerm"),
                    mark_clicked: 0,
                });
            cx.simulate_resize(gpui::size(px(800.0), px(300.0)));
            cx.run_until_parked();
            cx.update(|w, _| w.refresh());
            cx.run_until_parked();

            // Click question-mark chip.
            let mark = cx
                .debug_bounds("question-mark")
                .expect("question-mark laid out");
            cx.simulate_click(mark.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            view.read_with(cx, |v, _| assert_eq!(v.mark_clicked, 1));

            // Dismiss the notice with original index 1 (first in reversed order).
            let x1 = cx.debug_bounds("notice-x-1").expect("notice-x-1 laid out");
            cx.simulate_click(x1.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            cx.update(|w, _| w.refresh());
            cx.run_until_parked();
            view.read_with(cx, |v, _| {
                assert_eq!(v.dismissed, vec![1]);
                assert_eq!(v.notices, vec!["first".to_string()]);
            });

            // Switch to TopRight without prefix and dismiss remaining notice.
            view.update(cx, |v, cx| {
                v.anchor = NoticeAnchor::TopRight;
                v.prefix = None;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|w, _| w.refresh());
            cx.run_until_parked();
            let x0 = cx.debug_bounds("notice-x-0").expect("notice-x-0 laid out");
            cx.simulate_click(x0.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            view.read_with(cx, |v, _| {
                assert_eq!(v.dismissed, vec![1, 0]);
                assert!(v.notices.is_empty());
            });
        }

        // Fresh window with 6 notices and `.enumerate().rev().take(4)`: only indices 5..=2
        // render; clicking `notice-x-2` removes `notices[2]`.
        let (view, cx): (_, &mut gpui::VisualTestContext) =
            cx.add_window_view(|_, _| OverlayProbe {
                notices: (0..6).map(|i| format!("n{i}")).collect(),
                dismissed: Vec::new(),
                anchor: NoticeAnchor::TopLeft(28.0),
                prefix: Some("NekoTerm"),
                mark_clicked: 0,
            });
        cx.simulate_resize(gpui::size(px(800.0), px(300.0)));
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("notice-x-1").is_none());
        assert!(cx.debug_bounds("notice-x-0").is_none());
        let x2 = cx.debug_bounds("notice-x-2").expect("notice-x-2 laid out");
        cx.simulate_click(x2.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.dismissed, vec![2]);
            assert_eq!(v.notices, vec!["n0", "n1", "n3", "n4", "n5"]);
        });
    }
}
