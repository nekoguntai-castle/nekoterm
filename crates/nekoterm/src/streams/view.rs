//! A telnet or serial tab: the terminal, a thin status bar above it (connection state, serial
//! lines and baud, telnet details, logging), notices, and "press Enter to reconnect" after the
//! session ends.
//!
//! The terminal inside is the same `TerminalView` every tab kind uses; the session behind it is a
//! unified `ByteSession` (see `adapter.rs`). Everything this tab draws itself is NekoTerm's own voice:
//! the bar, the notices and the banner are chrome, never text from the remote side (the remote side's
//! text only ever appears in the terminal grid).
//!
//! Keyboard: the bar and popovers are not focusable (a click on them never takes the keyboard from
//! the terminal), and the tab asks for the keyboard by an event like an SSH tab does; the root grants
//! it (`ui/focus.rs`). The login password lives in a lease (`plan.rs`): it is dropped when the
//! automation finishes and when the tab goes away.

use super::adapter::{self, Flavour};
use super::plan::{self, StreamKind, StreamPlan};
use super::status::{StreamStatus, login_text, status_text};
use crate::session::SessionEnd;
use crate::theme::Theme;
use crate::ui::palette::{self, Palette, hsla};
use crate::view::{TermSettings, TerminalView, ViewEvent, estimate_grid_for};
use gpui::AppContext as _;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, Window, div, px,
};
use nekoterm_core::stream::ByteSession;
use nekoterm_core::telnet::LoginState;
use std::sync::Arc;
use std::time::Duration;

/// Height of the status bar.
pub const BAR_HEIGHT: f32 = 26.0;

/// Baud rates offered in the bar's menu (any rate can be typed into the bookmark).
pub const BAUDS: [u32; 12] = [
    300, 1200, 2400, 4800, 9600, 19_200, 38_400, 57_600, 115_200, 230_400, 460_800, 921_600,
];

pub enum StreamEvent {
    TitleChanged,
    /// A clean end: close the tab.
    Close,
    /// The connection came up (last-used and history).
    Established,
    /// Something for a toast.
    Notice(String),
    /// The tab wants its keyboard handle focused; the root grants it only to the owner.
    WantsFocus,
    /// Enter on a dead tab: the root reloads the saved password and calls `restart`.
    ReconnectRequested,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Popover {
    Baud,
    Details,
}

pub struct StreamView {
    plan: StreamPlan,
    settings: TermSettings,
    theme: Arc<Theme>,
    term: Option<Entity<TerminalView>>,
    _sub: Option<Subscription>,
    _obs: Option<Subscription>,
    focus: FocusHandle,
    ended: Option<SessionEnd>,
    status: StreamStatus,
    established: bool,
    notices: Vec<String>,
    popover: Option<Popover>,
    /// Serial lines as last set from here (the driver's own initial level is assumed high).
    dtr: bool,
    rts: bool,
    baud: u32,
}

impl EventEmitter<StreamEvent> for StreamView {}

impl Focusable for StreamView {
    /// The terminal inside owns the keyboard once there is one (like an SSH tab); the tab's own handle
    /// only before that, so a dead tab still has somewhere for Enter to land.
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.term {
            Some(t) => t.read(cx).focus_handle(cx),
            None => self.focus.clone(),
        }
    }
}

impl StreamView {
    pub fn new(
        plan: StreamPlan,
        settings: TermSettings,
        theme: Arc<Theme>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> StreamView {
        let mut v = StreamView {
            notices: plan
                .notices
                .iter()
                .map(|n| crate::ui::display::message_text(n))
                .collect(),
            dtr: plan.serial.as_ref().and_then(|s| s.dtr).unwrap_or(true),
            rts: plan.serial.as_ref().and_then(|s| s.rts).unwrap_or(true),
            baud: plan.serial.as_ref().map_or(0, |s| s.baud),
            plan,
            settings,
            theme,
            term: None,
            _sub: None,
            _obs: None,
            focus: cx.focus_handle(),
            ended: None,
            status: StreamStatus::default(),
            established: false,
            popover: None,
        };
        v.start(window, cx);
        v
    }

    pub fn bookmark_id(&self) -> Option<&str> {
        self.plan.bookmark_id.as_deref()
    }

    pub fn is_ended(&self) -> bool {
        self.ended.is_some()
    }

    pub fn terminal_view(&self) -> Option<Entity<TerminalView>> {
        self.term.clone()
    }

    pub fn title(&self, cx: &App) -> String {
        match &self.term {
            Some(t) => t.read(cx).title.clone(),
            None => crate::ui::display::title_text(&self.plan.label, self.plan.kind.label()),
        }
    }

    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        let mut v = vec![self.focus.clone()];
        if let Some(t) = &self.term {
            v.push(t.read(cx).focus_handle(cx));
        }
        v
    }

    pub fn apply(
        &mut self,
        settings: &TermSettings,
        theme: Arc<Theme>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings = settings.clone();
        self.theme = theme.clone();
        if let Some(t) = &self.term {
            let s = settings.clone();
            t.update(cx, |t, cx| t.apply(&s, theme, window, cx));
        }
        cx.notify();
    }

    /// Resize to a content area of `size` (the window less the tab bar); the status bar takes its height.
    pub fn set_viewport(
        &mut self,
        size: gpui::Size<gpui::Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(t) = &self.term {
            let inner = gpui::size(size.width, (size.height - px(BAR_HEIGHT)).max(px(1.0)));
            t.update(cx, |t, _| t.set_viewport(inner, window));
        }
    }

    fn content_size(window: &Window, cx: &App) -> gpui::Size<gpui::Pixels> {
        let full = cx
            .try_global::<crate::app::ContentArea>()
            .map(|c| c.0)
            .unwrap_or_else(|| {
                let vp = window.viewport_size();
                gpui::size(
                    vp.width,
                    (vp.height - px(crate::ui::tabs::TAB_BAR_HEIGHT)).max(px(1.0)),
                )
            });
        gpui::size(full.width, (full.height - px(BAR_HEIGHT)).max(px(1.0)))
    }

    /// Connect again with `plan` (re-prepared by the root: the saved password is loaded afresh).
    pub fn restart(&mut self, plan: StreamPlan, window: &mut Window, cx: &mut Context<Self>) {
        self.plan.release_password();
        self.plan = plan;
        self.notices = self
            .plan
            .notices
            .iter()
            .map(|n| crate::ui::display::message_text(n))
            .collect();
        self.start(window, cx);
    }

    /// Connect again with the same plan (a quick-connect tab has no saved password).
    pub fn restart_same(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start(window, cx);
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Dropping the previous terminal closes its session and flushes its log.
        self.term = None;
        self._sub = None;
        self._obs = None;
        self.ended = None;
        self.status = StreamStatus::default();
        self.established = false;
        self.popover = None;
        let content = Self::content_size(window, cx);
        let (cols, rows) = estimate_grid_for(
            window,
            &self.settings.font,
            self.settings.font_size,
            content,
        );
        let (pair, flavour) = match self.plan.kind {
            StreamKind::Telnet => match (
                &self.plan.telnet,
                plan::telnet_options(&self.plan, cols, rows),
            ) {
                (Some(t), Some(opts)) => (
                    nekoterm_core::stream::connect_telnet(&t.host, t.port, opts),
                    Flavour::Telnet,
                ),
                _ => (
                    nekoterm_core::stream::failed(
                        nekoterm_core::stream::SessionKind::Telnet,
                        "this bookmark has no telnet settings",
                    ),
                    Flavour::Telnet,
                ),
            },
            StreamKind::Serial => match &self.plan.serial {
                Some(s) => (
                    nekoterm_core::stream::open_serial(&s.port, plan::serial_options(s)),
                    Flavour::Serial,
                ),
                None => (
                    nekoterm_core::stream::failed(
                        nekoterm_core::stream::SessionKind::Serial,
                        "this bookmark has no serial settings",
                    ),
                    Flavour::Serial,
                ),
            },
        };
        let connected = match adapter::connected(pair.0, pair.1, flavour) {
            Ok(c) => c,
            Err(e) => {
                self.ended = Some(SessionEnd::Failed(e));
                cx.notify();
                return;
            }
        };
        let (settings, theme, title) = (
            self.settings.clone(),
            self.theme.clone(),
            self.plan.label.clone(),
        );
        let view = cx.new(|cx| {
            TerminalView::from_connected_with(settings, theme, title, connected, cols, rows, cx)
        });
        self._sub = Some(
            cx.subscribe_in(&view, window, |this, _v, ev, _window, cx| match ev {
                ViewEvent::TitleChanged => cx.emit(StreamEvent::TitleChanged),
                ViewEvent::Ended(end) => this.on_end(end.clone(), cx),
            }),
        );
        self._obs = Some(cx.observe(&view, |this, term, cx| this.on_term_changed(&term, cx)));
        if let Some(e) = view.read(cx).log_error() {
            let n = crate::ui::display::message_text(e);
            self.notices.push(n.clone());
            cx.emit(StreamEvent::Notice(n));
        }
        self.term = Some(view);
        cx.emit(StreamEvent::WantsFocus);
        cx.emit(StreamEvent::TitleChanged);
        cx.notify();
    }

    fn on_term_changed(&mut self, term: &Entity<TerminalView>, cx: &mut Context<Self>) {
        let Some(shared) = term.read(cx).terminal().map(|t| t.shared.clone()) else {
            return;
        };
        use std::sync::atomic::Ordering::SeqCst;
        if !shared.stream_dirty.swap(false, SeqCst) {
            return;
        }
        let st = shared
            .stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let was_login = self.status.login;
        self.status = st;
        if self.status.connected && !self.established {
            self.established = true;
            cx.emit(StreamEvent::Established);
        }
        if self.status.login != was_login
            && let Some(
                l @ (LoginState::Cancelled
                | LoginState::TimedOut
                | LoginState::GaveUp
                | LoginState::Refused),
            ) = self.status.login
        {
            let n = format!("Automatic login: {}.", login_text(l));
            self.notices.push(n.clone());
            cx.emit(StreamEvent::Notice(n));
        }
        // The automation is over: the saved password is not needed any more.
        if self.status.login_finished() {
            self.plan.release_password();
        }
        cx.notify();
    }

    fn on_end(&mut self, end: SessionEnd, cx: &mut Context<Self>) {
        if self.ended.is_some() {
            return;
        }
        self.plan.release_password();
        if end.is_clean() {
            cx.emit(StreamEvent::Close);
        }
        self.ended = Some(end);
        cx.emit(StreamEvent::WantsFocus);
        cx.notify();
    }

    /// Enter on a dead tab reconnects. (Keys while connected belong to the terminal.)
    fn on_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        if self.ended.is_some()
            && ks.key == "enter"
            && !m.control
            && !m.alt
            && !m.shift
            && crate::ui::focus::terminal_accepts_input(cx)
        {
            cx.stop_propagation();
            cx.emit(StreamEvent::ReconnectRequested);
        }
    }

    // ------------------------------------------------------------ controls

    fn byte(&self, cx: &App) -> Option<Arc<dyn ByteSession>> {
        self.term
            .as_ref()?
            .read(cx)
            .terminal()?
            .session
            .byte_session()
    }

    fn say(&mut self, text: String, cx: &mut Context<Self>) {
        let n = crate::ui::display::message_text(&text);
        self.notices.push(n.clone());
        cx.emit(StreamEvent::Notice(n));
        cx.notify();
    }

    fn serial_op<R>(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&nekoterm_core::serial::SerialSession) -> std::io::Result<R>,
    ) -> Option<R> {
        let b = self.byte(cx)?;
        let s = b.downcast_ref::<nekoterm_core::serial::SerialSession>()?;
        match f(s) {
            Ok(r) => Some(r),
            Err(e) => {
                self.say(format!("The serial port refused the change: {e}"), cx);
                None
            }
        }
    }

    pub fn toggle_dtr(&mut self, cx: &mut Context<Self>) {
        let level = !self.dtr;
        if self.serial_op(cx, |s| s.set_dtr(level)).is_some() {
            self.dtr = level;
        }
        cx.notify();
    }

    pub fn toggle_rts(&mut self, cx: &mut Context<Self>) {
        let level = !self.rts;
        if self.serial_op(cx, |s| s.set_rts(level)).is_some() {
            self.rts = level;
        }
        cx.notify();
    }

    pub fn send_break(&mut self, cx: &mut Context<Self>) {
        self.serial_op(cx, |s| s.send_break(Duration::from_millis(250)));
        cx.notify();
    }

    pub fn set_baud(&mut self, baud: u32, cx: &mut Context<Self>) {
        if self.serial_op(cx, |s| s.set_baud_rate(baud)).is_some() {
            self.baud = baud;
        }
        self.popover = None;
        cx.notify();
    }

    // ------------------------------------------------------------ drawing

    fn banner(&self) -> Option<AnyElement> {
        let t = &self.theme;
        let end = self.ended.as_ref()?;
        let (msg, color) = if self.status.connected {
            (
                format!(
                    "Disconnected: {}. Press Enter to reconnect, Ctrl+Shift+W to close the tab.",
                    end.reason()
                ),
                t.ansi[11],
            )
        } else {
            (
                format!(
                    "Connection failed: {}. Press Enter to retry, Ctrl+Shift+W to close the tab.",
                    end.reason()
                ),
                t.ansi[9],
            )
        };
        Some(crate::banner::end_banner_sized(
            t,
            self.settings.font.family.clone(),
            self.settings.font_size,
            crate::ui::display::message_text(&msg),
            color,
        ))
    }

    fn bar_button(
        &self,
        id: &'static str,
        label: String,
        on: bool,
        pal: &Palette,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let p = *pal;
        div()
            .id(id)
            .flex_none()
            .px(px(7.0))
            .h(px(BAR_HEIGHT - 6.0))
            .flex()
            .items_center()
            .rounded(px(3.0))
            .border_1()
            .border_color(hsla(if on { p.accent } else { p.border }))
            .bg(hsla(if on { p.accent } else { p.raised }))
            .text_color(hsla(if on { p.accent_text } else { p.text }))
            .text_size(px(12.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(if on { p.accent } else { p.hover })))
            // A click on the bar must not take the keyboard from the terminal.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _e, _w, cx| f(this, cx)))
            .child(label)
            .into_any_element()
    }

    fn bar(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let serial = self.plan.kind == StreamKind::Serial;
        let live = self.ended.is_none();
        let (dot, text) = match &self.ended {
            Some(_) if self.status.connected => (pal.warn, "Disconnected".to_string()),
            Some(_) => (pal.danger, "Not connected".to_string()),
            None if self.status.link_down => (pal.warn, status_text(&self.status, serial)),
            None if self.status.connected => (pal.ok, status_text(&self.status, serial)),
            None => (pal.text_dim, status_text(&self.status, serial)),
        };
        let mut left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .min_w_0()
            .overflow_hidden();
        left = left
            .child(div().flex_none().text_color(hsla(dot)).child("\u{25cf}"))
            .child(div().flex_none().text_color(hsla(pal.text)).child(text))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(pal.text_dim))
                    .child(crate::ui::display::title_text(&self.plan.target(), "")),
            );
        let mut right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .flex_none();
        let logging = self
            .term
            .as_ref()
            .and_then(|t| t.read(cx).log_path().map(|p| p.to_path_buf()))
            .filter(|_| live);
        if let Some(path) = logging {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            right = right.child(
                div()
                    .flex_none()
                    .text_size(px(12.0))
                    .text_color(hsla(pal.danger))
                    .child(format!(
                        "\u{25cf} REC {}",
                        crate::ui::display::title_text(&name, "log")
                    )),
            );
        }
        if serial && live {
            right = right
                .child(self.bar_button(
                    "bar-dtr",
                    format!("DTR {}", if self.dtr { "on" } else { "off" }),
                    self.dtr,
                    pal,
                    cx,
                    |t, cx| t.toggle_dtr(cx),
                ))
                .child(self.bar_button(
                    "bar-rts",
                    format!("RTS {}", if self.rts { "on" } else { "off" }),
                    self.rts,
                    pal,
                    cx,
                    |t, cx| t.toggle_rts(cx),
                ))
                .child(
                    self.bar_button("bar-break", "BREAK".into(), false, pal, cx, |t, cx| {
                        t.send_break(cx)
                    }),
                )
                .child(self.bar_button(
                    "bar-baud",
                    format!("{} baud \u{25be}", self.baud),
                    self.popover == Some(Popover::Baud),
                    pal,
                    cx,
                    |t, cx| {
                        t.popover = if t.popover == Some(Popover::Baud) {
                            None
                        } else {
                            Some(Popover::Baud)
                        };
                        cx.notify();
                    },
                ));
        } else if !serial {
            right = right.child(self.bar_button(
                "bar-details",
                "Details".into(),
                self.popover == Some(Popover::Details),
                pal,
                cx,
                |t, cx| {
                    t.popover = if t.popover == Some(Popover::Details) {
                        None
                    } else {
                        Some(Popover::Details)
                    };
                    cx.notify();
                },
            ));
        }
        div()
            .id("stream-bar")
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .flex_none()
            .w_full()
            .h(px(BAR_HEIGHT))
            .px(px(8.0))
            .bg(hsla(pal.panel))
            .border_b_1()
            .border_color(hsla(pal.border))
            .text_size(px(12.0))
            .child(left)
            .child(right)
            .into_any_element()
    }

    fn popover(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let which = self.popover?;
        let mut col = div()
            .id("stream-popover")
            .absolute()
            .top(px(BAR_HEIGHT + 2.0))
            .right(px(8.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .p(px(8.0))
            .min_w(px(220.0))
            .bg(hsla(pal.raised))
            .border_1()
            .border_color(hsla(pal.border))
            .rounded(px(6.0))
            .shadow_lg()
            .text_size(px(12.0))
            .text_color(hsla(pal.text))
            .occlude();
        match which {
            Popover::Baud => {
                for b in BAUDS {
                    let cur = b == self.baud;
                    col = col.child(
                        div()
                            .id(("baud", b as usize))
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(3.0))
                            .cursor_pointer()
                            .bg(hsla(if cur { pal.selected } else { pal.raised }))
                            .hover({
                                let h = pal.hover;
                                move |s| s.bg(hsla(h))
                            })
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation()
                            })
                            .on_click(cx.listener(move |this, _e, _w, cx| this.set_baud(b, cx)))
                            .child(format!("{b}")),
                    );
                }
            }
            Popover::Details => {
                let row = |k: &str, v: String| {
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(10.0))
                        .justify_between()
                        .child(div().text_color(hsla(pal.text_dim)).child(k.to_string()))
                        .child(div().child(v))
                };
                let yes = |b: bool| if b { "yes" } else { "no" }.to_string();
                col = col.child(div().text_color(hsla(pal.accent)).child("Telnet session"));
                match &self.status.negotiated {
                    Some(n) => {
                        col = col
                            .child(row(
                                "Echo",
                                if n.remote_echo {
                                    "by the server"
                                } else {
                                    "local (the server does not echo)"
                                }
                                .to_string(),
                            ))
                            .child(row("Binary, receiving", yes(n.binary_rx)))
                            .child(row("Binary, sending", yes(n.binary_tx)))
                            .child(row("Window size (NAWS)", yes(n.naws)))
                            .child(row("Terminal type", yes(n.ttype)))
                            .child(row("Suppress go-ahead", yes(n.sga)));
                        if n.negotiation_dropped > 0 || n.negotiation_timeouts > 0 {
                            col = col.child(row(
                                "Ignored / timed out",
                                format!("{} / {}", n.negotiation_dropped, n.negotiation_timeouts),
                            ));
                        }
                    }
                    None => {
                        col = col.child(
                            div()
                                .text_color(hsla(pal.text_dim))
                                .child("Nothing negotiated yet."),
                        )
                    }
                }
                if let Some(l) = self.status.login {
                    col = col.child(row("Automatic login", login_text(l).to_string()));
                }
                if let Some(t) = &self.plan.telnet {
                    col = col.child(row("Terminal type sent", t.term.clone()));
                }
            }
        }
        Some(col.into_any_element())
    }

    fn notice_bar(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.notices.is_empty() {
            return None;
        }
        let mut col = div()
            .absolute()
            .top(px(BAR_HEIGHT))
            .left_0()
            .max_w(px(520.0))
            .min_w_0()
            .flex()
            .flex_col()
            .gap_1()
            .p_2();
        for (i, n) in self.notices.iter().enumerate().rev().take(4) {
            col = col.child(
                div()
                    .id(("notice", i))
                    .flex()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(px(4.0))
                    .bg(hsla(pal.raised))
                    .border_1()
                    .border_color(hsla(pal.warn))
                    .text_color(hsla(pal.text))
                    .text_size(px(12.0))
                    .child(
                        div()
                            .flex_none()
                            .text_color(hsla(pal.accent))
                            .child("NekoTerm"),
                    )
                    .child(div().flex_1().min_w_0().child(n.clone()))
                    .child(
                        div()
                            .id(("notice-x", i))
                            .cursor_pointer()
                            .px_1()
                            .text_color(hsla(pal.text_dim))
                            .child("\u{00d7}")
                            .on_click(cx.listener(move |this, _e, _w, cx| {
                                if i < this.notices.len() {
                                    this.notices.remove(i);
                                }
                                cx.notify();
                            })),
                    ),
            );
        }
        Some(col.into_any_element())
    }
}

impl Render for StreamView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = palette::current(cx);
        let t = self.theme.clone();
        let bgc = nekoterm_store::Color::new(t.background.r, t.background.g, t.background.b);
        let mut root = div()
            .id("stream-view")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(hsla(bgc))
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key));
        root = root.child(self.bar(&pal, cx));
        if let Some(term) = &self.term {
            root = root.child(div().flex_1().min_h_0().w_full().child(term.clone()));
        }
        if let Some(p) = self.popover(&pal, cx) {
            root = root.child(p);
        }
        if let Some(b) = self.banner() {
            root = root.child(b);
        }
        if let Some(n) = self.notice_bar(&pal, cx) {
            root = root.child(n);
        }
        root
    }
}

impl Drop for StreamView {
    fn drop(&mut self) {
        self.plan.release_password();
    }
}
