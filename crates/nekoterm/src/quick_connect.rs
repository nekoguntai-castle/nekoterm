//! The quick-connect bar (Ctrl+Shift+N, the sidebar's "Quick connect" button, the palette).
//!
//! It is the bar the app always had, extended rather than replaced: one row to type an address
//! (host, alias, `user@host:port`, `telnet://...`, `serial:...`) and a second row with the
//! protocol, port, user, baud and the "Private" box. A bar fits the keyboard ownership rules
//! (`ui/focus.rs`: one `QuickConnect` layer whose focus handle is this view's container) and
//! the existing suggestions and "Save as bookmark" without a second kind of overlay; a dialog
//! would have needed a new modal for a few short fields. The pure parts are in `quick_form`.

use crate::app::{self, AppRequest};
use crate::quick_form::{self, Fields, PROTOCOLS, Protocol};
use crate::ui::palette::{self, hsla};
use crate::ui::text_buffer::Charset;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button, checkbox, segment, segmented_fit};
use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, Window, div, px,
};

pub enum QuickEvent {
    /// Connect to this address; `private`: save nothing about it.
    Connect {
        text: String,
        private: bool,
    },
    Cancel,
}

/// History entries that start with (or contain) what was typed, most recent first, capped.
pub fn suggestions(history: &[String], typed: &str, max: usize) -> Vec<String> {
    let t = typed.trim().to_lowercase();
    let mut starts: Vec<String> = Vec::new();
    let mut contains: Vec<String> = Vec::new();
    for h in history {
        let l = h.to_lowercase();
        if l == t {
            continue;
        }
        if t.is_empty() || l.starts_with(&t) {
            starts.push(h.clone());
        } else if l.contains(&t) {
            contains.push(h.clone());
        }
    }
    starts.extend(contains);
    starts.truncate(max);
    starts
}

pub struct QuickConnect {
    /// The layer's focus handle (`focus_handle`): focus anywhere inside the bar is "inside". When
    /// it is given focus itself it passes it to the address field.
    focus: FocusHandle,
    host: Entity<TextField>,
    port: Entity<TextField>,
    user: Entity<TextField>,
    baud: Entity<TextField>,
    protocol: Protocol,
    private: bool,
    history: Vec<String>,
    shown: Vec<String>,
    selected: Option<usize>,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<QuickEvent> for QuickConnect {}
impl EventEmitter<AppRequest> for QuickConnect {}

impl Focusable for QuickConnect {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl QuickConnect {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> QuickConnect {
        let host = cx.new(|cx| {
            TextField::new("quick-connect-field", cx).placeholder(Protocol::Ssh.host_hint())
        });
        let port = cx.new(|cx| {
            TextField::new("quick-connect-port", cx)
                .placeholder("22")
                .with_charset(Charset::Digits)
                .with_max_chars(5)
        });
        let user = cx.new(|cx| TextField::new("quick-connect-user", cx).placeholder("user"));
        let baud = cx.new(|cx| {
            TextField::new("quick-connect-baud", cx)
                .placeholder("9600")
                .with_charset(Charset::Digits)
                .with_max_chars(9)
        });
        let focus = cx.focus_handle();
        let mut subs = vec![cx.on_focus(&focus, window, |this, window, cx| {
            this.host.update(cx, |f, _| f.focus(window));
        })];
        for (ix, f) in [&host, &port, &user, &baud].into_iter().enumerate() {
            subs.push(
                cx.subscribe_in(
                    f,
                    window,
                    move |this, f, ev: &FieldEvent, _window, cx| match ev {
                        FieldEvent::Changed => {
                            this.error = None;
                            this.selected = None;
                            if ix == 0 {
                                let typed = f.read(cx).text().to_string();
                                this.typed_in_host(&typed, cx);
                            }
                            cx.notify();
                        }
                        FieldEvent::Submit => this.submit(cx),
                        FieldEvent::Cancel => cx.emit(QuickEvent::Cancel),
                    },
                ),
            );
        }
        host.update(cx, |f, _| f.focus(window));
        let mut q = QuickConnect {
            focus,
            host,
            port,
            user,
            baud,
            protocol: Protocol::Ssh,
            private: false,
            history: Vec::new(),
            shown: Vec::new(),
            selected: None,
            error: None,
            _subs: subs,
        };
        q.load_history(cx);
        q
    }

    /// What was typed in the address field: suggestions, and the protocol follows a typed
    /// `telnet://` or `serial:` address.
    fn typed_in_host(&mut self, typed: &str, cx: &mut Context<Self>) {
        if let Some(f) = quick_form::absorb(typed, &self.fields(cx)) {
            self.apply(&f, cx);
        }
        let typed = self.host.read(cx).text().to_string();
        self.shown = suggestions(&self.history, &typed, 6);
        self.selected = None;
    }

    /// The form as the pure model sees it.
    fn fields(&self, cx: &gpui::App) -> Fields {
        Fields {
            protocol: self.protocol,
            host: self.host.read(cx).text().to_string(),
            port: self.port.read(cx).text().to_string(),
            user: self.user.read(cx).text().to_string(),
            baud: self.baud.read(cx).text().to_string(),
        }
    }

    /// Show `f` in the form (no field event is emitted by this).
    fn apply(&mut self, f: &Fields, cx: &mut Context<Self>) {
        self.set_protocol(f.protocol, cx);
        self.host.update(cx, |t, cx| t.set_text(&f.host, cx));
        self.port.update(cx, |t, cx| t.set_text(&f.port, cx));
        self.user.update(cx, |t, cx| t.set_text(&f.user, cx));
        self.baud.update(cx, |t, cx| t.set_text(&f.baud, cx));
        cx.notify();
    }

    fn set_protocol(&mut self, p: Protocol, cx: &mut Context<Self>) {
        let old = self.protocol;
        self.protocol = p;
        self.selected = None;
        self.error = None;
        // A port that still holds the old protocol's default goes back to "default"; one the user
        // typed stays.
        if old != p {
            let cur = self.port.read(cx).text().to_string();
            let next = quick_form::port_after_protocol_change(old, &cur);
            if next != cur {
                self.port.update(cx, |t, cx| t.set_text(&next, cx));
            }
        }
        let hint = p.host_hint();
        self.host.update(cx, |t, cx| t.set_placeholder(hint, cx));
        let dp = p.default_port().map(|p| p.to_string()).unwrap_or_default();
        self.port.update(cx, |t, cx| t.set_placeholder(dp, cx));
        cx.notify();
    }

    fn load_history(&mut self, cx: &mut Context<Self>) {
        app::with_store(
            cx,
            |s| {
                // With history off there are no suggestions.
                if !s
                    .store()
                    .settings()
                    .map(|c| c.history_enabled)
                    .unwrap_or(true)
                {
                    return Vec::new();
                }
                s.store()
                    .recent_quick_connects(50)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|e| e.text)
                    .collect::<Vec<String>>()
            },
            |this, h, cx| {
                this.history = h.unwrap_or_default();
                let typed = this.host.read(cx).text().to_string();
                this.shown = suggestions(&this.history, &typed, 6);
                this.selected = None;
                cx.notify();
            },
        );
    }

    pub fn set_error(&mut self, e: Option<String>, cx: &mut Context<Self>) {
        self.error = e;
        cx.notify();
    }

    /// Put an address in the form (the protocol follows it).
    pub fn set_text(&mut self, t: &str, cx: &mut Context<Self>) {
        self.selected = None;
        self.error = None;
        match quick_form::absorb(t, &self.fields(cx)) {
            Some(f) => self.apply(&f, cx),
            None => self.host.update(cx, |f, cx| f.set_text(t, cx)),
        }
        let typed = self.host.read(cx).text().to_string();
        self.shown = suggestions(&self.history, &typed, 6);
        cx.notify();
    }

    /// Enter: connect to the highlighted suggestion, else to what the form says.
    fn submit(&mut self, cx: &mut Context<Self>) {
        let private = self.private;
        if let Some(s) = self.selected.and_then(|i| self.shown.get(i)) {
            cx.emit(QuickEvent::Connect {
                text: s.clone(),
                private,
            });
            return;
        }
        let f = self.fields(cx);
        if f.host.trim().is_empty() {
            cx.emit(QuickEvent::Cancel);
            return;
        }
        match quick_form::compose(&f) {
            Ok(text) => cx.emit(QuickEvent::Connect { text, private }),
            Err(e) => self.compose_failed(e, cx),
        }
    }

    /// The form could not be turned into an address. A password typed in the User field is
    /// cleared, so it does not stay on screen.
    fn compose_failed(&mut self, e: String, cx: &mut Context<Self>) {
        if crate::ssh_view::user_has_password(self.user.read(cx).text()) {
            self.user.update(cx, |t, cx| t.clear(cx));
        }
        self.set_error(Some(e), cx);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.key == "tab" {
            // Tab and Shift+Tab move between the bar's controls and stay inside it.
            crate::ui::focus::move_focus(w, cx, !ev.keystroke.modifiers.shift);
            cx.stop_propagation();
            return;
        }
        let n = self.shown.len();
        match ev.keystroke.key.as_str() {
            "down" if n > 0 => {
                self.selected = Some(self.selected.map_or(0, |i| (i + 1).min(n - 1)));
                cx.stop_propagation();
                cx.notify();
            }
            "up" if n > 0 => {
                self.selected = match self.selected {
                    Some(0) | None => None,
                    Some(i) => Some(i - 1),
                };
                cx.stop_propagation();
                cx.notify();
            }
            "escape" => {
                cx.stop_propagation();
                cx.emit(QuickEvent::Cancel);
            }
            _ => {}
        }
    }
}

impl Render for QuickConnect {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in [&self.host, &self.port, &self.user, &self.baud] {
            f.update(cx, |f, _| f.set_palette(p));
        }
        let proto = self.protocol;
        let mut segs = Vec::new();
        for pr in PROTOCOLS {
            segs.push(segment(
                ("qc-proto", pr as usize),
                pr.label(),
                pr == proto,
                &p,
                cx.listener(move |this, _e, _w, cx| this.set_protocol(pr, cx)),
            ));
        }
        let field_box = |f: &Entity<TextField>, w: f32| div().w(px(w)).flex_none().child(f.clone());
        let dim = |t: &'static str| div().flex_none().text_color(hsla(p.text_dim)).child(t);
        let mut options = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(segmented_fit("qc-protocol", &p, segs));
        if proto.uses_user() {
            options = options
                .child(dim("User"))
                .child(field_box(&self.user, 130.0));
        }
        if proto.uses_port() {
            options = options
                .child(dim("Port"))
                .child(field_box(&self.port, 70.0));
        }
        if proto.uses_baud() {
            options = options
                .child(dim("Baud"))
                .child(field_box(&self.baud, 90.0));
        }
        options = options
            .child(div().flex_1())
            .child(checkbox(
                "qc-private",
                "Private (save nothing)",
                self.private,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.private = !this.private;
                    cx.notify();
                }),
            ))
            .child(button(
                "qc-connect",
                "Connect",
                ButtonKind::Primary,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| this.submit(cx)),
            ));
        let mut col = div()
            .id("quick-connect")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .flex()
            .flex_col()
            .w_full()
            .px(px(10.0))
            .py(px(6.0))
            .gap(px(4.0))
            .flex_none()
            .bg(hsla(p.raised))
            .border_b_1()
            .border_color(hsla(p.border))
            .text_size(px(13.0))
            .text_color(hsla(p.text))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_none()
                            .text_color(hsla(p.text_dim))
                            .child("Quick connect"),
                    )
                    .child(div().flex_1().child(self.host.clone()))
                    .child(button(
                        "qc-save",
                        "Save as bookmark",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|this, _e, _w, cx| {
                            let f = this.fields(cx);
                            if f.host.trim().is_empty() {
                                return;
                            }
                            match quick_form::compose(&f) {
                                Ok(t) => cx.emit(AppRequest::SaveQuickAsBookmark(t)),
                                Err(e) => this.compose_failed(e, cx),
                            }
                        }),
                    )),
            )
            .child(options);
        for (i, s) in self.shown.iter().enumerate() {
            let sel = self.selected == Some(i);
            let text = s.clone();
            col = col.child(
                div()
                    .id(("qc-suggest", i))
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded(px(3.0))
                    .cursor_pointer()
                    .bg(hsla(if sel { p.selected } else { p.raised }))
                    .text_color(hsla(if sel { p.selected_text } else { p.text_dim }))
                    .child(s.clone())
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        cx.emit(QuickEvent::Connect {
                            text: text.clone(),
                            private: this.private,
                        })
                    })),
            );
        }
        if let Some(e) = &self.error {
            col = col.child(div().text_color(hsla(p.danger)).child(e.clone()));
        }
        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h() -> Vec<String> {
        [
            "alice@web.example.com",
            "bob@db.example.com:2222",
            "web-staging",
            "root@10.0.0.5",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    #[test]
    fn empty_input_shows_the_most_recent_first_capped() {
        assert_eq!(
            suggestions(&h(), "", 2),
            vec!["alice@web.example.com", "bob@db.example.com:2222"]
        );
    }

    #[test]
    fn prefix_matches_come_before_substring_matches() {
        let s = suggestions(&h(), "web", 6);
        assert_eq!(s, vec!["web-staging", "alice@web.example.com"]);
    }

    #[test]
    fn an_exact_match_is_not_suggested_and_case_is_ignored() {
        assert!(suggestions(&h(), "WEB-STAGING", 6).is_empty());
        assert_eq!(suggestions(&h(), "ROOT", 6), vec!["root@10.0.0.5"]);
        assert!(suggestions(&h(), "zzz", 6).is_empty());
    }
}
