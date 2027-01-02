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
use super::plan::{self, StreamKind, StreamPlan, StreamTarget};
use super::status::{StreamStatus, login_text, status_text};
use crate::banner::{Click, DownBanner, EditForm};
use crate::disconnect::{self, Action, FormKind, KeyOutcome, Mods, Reason, Transport};
use crate::ext_connect::{Attempt, CancelOnDrop, Use, refused_text};
use crate::pane_question::{Kind, Question, QuestionId};
use crate::session::SessionEnd;
use crate::session_down::{BannerWindowKey, EditAction, StartKind};
use crate::theme::Theme;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CARD, R_CONTROL, T_SMALL};
use crate::ui::text_field::FieldEvent;
use crate::ui::widgets::FloatFrame;
use crate::view::{TermSettings, TerminalView, Typed, ViewEvent, estimate_grid_for};
use gpui::AppContext as _;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, Window, div, px,
};
use nekoterm_core::stream::ByteSession;
use nekoterm_core::telnet::LoginState;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Height of the status bar.
pub const BAR_HEIGHT: f32 = 26.0;

/// Baud rates offered in the bar's menu (any rate can be typed into the bookmark).
pub const BAUDS: [u32; 12] = [
    300, 1200, 2400, 4800, 9600, 19_200, 38_400, 57_600, 115_200, 230_400, 460_800, 921_600,
];

/// The rate `step` places away in the menu from `now` (1 = next faster, -1 = next slower); `None` at the end.
pub fn next_baud(now: u32, step: i32) -> Option<u32> {
    if step >= 0 {
        BAUDS.iter().copied().find(|b| *b > now)
    } else {
        BAUDS.iter().rev().copied().find(|b| *b < now)
    }
}

pub enum StreamEvent {
    /// A right click in the terminal opened its menu (the root draws and runs it).
    ContextMenu(crate::term_menu::MenuRequest),
    /// The user `Ctrl/Cmd+Click`ed an HTTP(S) link in the terminal.
    OpenLink(String),
    /// The emulator emitted `TermEvent::Bell`.
    Bell,
    TitleChanged,
    /// The terminal inside sent what the user typed (broadcast typing may pass it on).
    Typed(Typed),
    /// The user asked to paste this text into the terminal inside.
    PasteRequested {
        text: String,
        hidden: bool,
        broadcast: bool,
    },
    /// A clean end: close the pane (and its tab when it was the last).
    Close,
    /// Non-clean disconnect/end (pane stays open with disconnect banner; Fleet Diff marks ended).
    Disconnected,
    /// The connection came up (last-used and history).
    Established,
    /// Something for a toast.
    Notice(String),
    /// The tab wants its keyboard handle focused; the root grants it only to the owner.
    WantsFocus,
    /// The user clicked the mark of a question this pane is too small for: an explicit move,
    /// honoured by the root at once (like `SshEvent::ClaimKeyboard`).
    ClaimKeyboard,
    /// Something was dropped on the terminal (`ViewEvent::Pointed`): make this the active pane.
    Pointed,
    /// Enter on a dead tab or auto-reconnect: the root reloads the saved password (unless `auto`) and calls `restart`.
    ReconnectRequested {
        auto: bool,
    },
    /// The terminal inside printed output that changed its screen, or rang the bell (`bell`).
    Activity {
        bell: bool,
    },
    /// A rate-limited trigger alert matched terminal output.
    TriggerAlert(String, usize),
    /// A sanitized terminal notification (`OSC 9`, `OSC 777`, `OSC 99`).
    Notification {
        title: String,
        body: String,
    },
    /// User clicked "All tabs" in the pane's find bar.
    SearchAllTabs {
        query: String,
        opts: nekoterm_term_core::find::FindOptions,
    },
    /// A program set the clipboard (`OSC 52`); the host decides whether it may.
    ClipboardWrite(String),
    /// Dropped OSC 52 writes: the notice text, for the host to show if it would take the writes.
    ClipboardDropped(String),
    /// Scrollback offset (`scrollback_offset()`) changed in the embedded terminal.
    ScrollChanged,
    /// Transient terminal overlay mode (Copy Mode / Quick-Select) changed.
    ModeChanged,
    /// Grid dimensions (`cols×rows`) changed in the embedded terminal.
    GridResized,
    /// Serial TX/RX byte counters changed or were reset (refreshes bottom status bar mirror).
    CountersChanged,
    /// Active in-band transfer state changed in the embedded terminal.
    TransfersChanged,
    /// Prod Shield pre-Enter firewall intercepted a destructive command in the embedded terminal.
    FirewallBlocked {
        line: String,
        hit: crate::prod_shield::FirewallHit,
        submit: crate::view::SubmitKey,
        session_token: u64,
    },
    /// Broadcast submit key held so `Root` can inspect Production broadcast receivers first.
    BroadcastSubmit {
        submit: crate::view::SubmitKey,
        hidden: bool,
        session_token: u64,
    },
    /// OSC 133 command mark captured while Fleet Diff capture was armed.
    /// A command mark for the flight recorder.
    FlightMark {
        session_token: u64,
        mark: crate::flight_recorder::FlightMark,
    },
    FleetMark {
        session_token: u64,
        event: crate::ui::fleet_diff::FleetMarkEvent,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Popover {
    Baud,
    Details,
    Notices,
}

/// The first Enter after an end counts only once the banner has been up this long (a key the user was
/// still typing, or that auto-repeats, must not reconnect).
pub const RETRY_MIN: Duration = Duration::from_millis(400);

/// How long after an end Enter reconnects, given how many attempts in a row ended without ever
/// connecting: 0.4 s the first time, then 1 s, 2 s, 5 s, 10 s.
pub fn retry_delay(failures: u32) -> Duration {
    match failures {
        0 => RETRY_MIN,
        1 => Duration::from_secs(1),
        2 => Duration::from_secs(2),
        3 => Duration::from_secs(5),
        _ => Duration::from_secs(10),
    }
}

/// `text` shortened to at most `max` characters with the middle replaced by an ellipsis (the end of a
/// device path or a host name is the part that tells things apart).
pub fn middle_ellipsis(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max || max < 5 {
        return text.to_string();
    }
    let keep = max - 1;
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push('\u{2026}');
    out.extend(&chars[chars.len() - tail..]);
    out
}

/// Notices kept per tab for the history list.
const HISTORY_CAP: usize = 200;

pub struct StreamView {
    /// The size of the pane this view sits in (set by the root whenever the layout changes). A
    /// session that starts or restarts begins with it, never with another pane's size.
    pane_size: Option<gpui::Size<gpui::Pixels>>,
    plan: StreamPlan,
    settings: TermSettings,
    theme: Arc<Theme>,
    term: Option<Entity<TerminalView>>,
    /// The emulator of the last session that showed output: the next session starts from its text
    /// (see `history`).
    kept: Option<crate::terminal::Carried>,
    _sub: Option<Subscription>,
    _obs: Option<Subscription>,
    focus: FocusHandle,
    ended: Option<SessionEnd>,
    /// Last login-automation state notified to the user (the live connection status itself is read
    /// directly from `shared.stream` so `on_end` and drawing never observe a stale cached copy).
    last_login: Option<LoginState>,
    established: bool,
    notices: Vec<String>,
    popover: Option<Popover>,
    /// Every notice this tab has shown (oldest first, capped), reachable from the bar after the
    /// visible ones were dismissed.
    history: Vec<String>,
    /// A reconnect would send the saved login password again.
    resends_password: bool,
    /// The password is being looked up in an external password manager; nothing is dialled
    /// until it is there.
    ext_wait: Option<ExtWait>,
    /// Which requests may restart a live session (shared rule, see `streams::restart`).
    restart_guard: super::restart::RestartGuard,
    /// The down period: banner, edit form, retarget, back-off clock and failure count; one reset for
    /// every start path (`session_down`).
    down_state: crate::session_down::Down<EditForm>,
    /// The window's dialog handle while the banner is shown there (`pane_question`, rc.5 #2).
    dialog_focus: FocusHandle,
    _dialog_focus_in: Option<Subscription>,
    /// Bounded opt-in auto-reconnect state and countdown task (Telnet only).
    auto_reconnect: crate::reconnect::AutoReconnect,
    /// Baud, DTR and RTS changed on the bar; a reconnect starts from these (F3).
    serial_overrides: plan::SerialOverrides,
    _auto_reconnect_task: Option<gpui::Task<()>>,
    /// The OS window whose focus-in subscription is currently registered.
    bound_window: Option<gpui::WindowId>,
    /// Observe mode (read-only pane lock), persisted across auto-reconnects.
    observe: bool,
    /// Prod Shield pre-Enter command firewall state, persisted across auto-reconnects.
    prod_firewall: bool,
    prod_custom_rules: Arc<Vec<String>>,
    /// Serial Pro Tools: TX/RX wire byte counters and live rate decay.
    counters: super::pro::SerialCounters,
    _counter_decay_task: Option<gpui::Task<()>>,
    _counter_flush_task: Option<gpui::Task<()>>,
    _tx_poll_task: Option<gpui::Task<()>>,
    /// Serial Pro Tools: Hex / ASCII split view state (strictly in-RAM).
    hex: super::hex_view::HexViewState,
    hex_last_paint: Option<Instant>,
    _hex_flush_task: Option<gpui::Task<()>>,
    /// Serial Pro Tools: per-line arrival timestamp gutter mode.
    timestamp_mode: crate::terminal::TimestampMode,
    /// Serial Pro Tools: inline Send-Hex & Saved Serial Macros drawer.
    send_panel: super::send_panel::SendPanelState,
    /// Serial Pro Tools: inline Paced Raw File Send drawer and running job.
    file_send_panel: super::file_send_ui::FileSendPanelState,
    active_file_send: Option<super::file_send_ui::ActiveFileSend>,
}

/// Dropping it cancels the lookup.
struct ExtWait {
    manager: &'static str,
    _cancel: CancelOnDrop,
    _task: gpui::Task<()>,
}

impl EventEmitter<StreamEvent> for StreamView {}

impl Focusable for StreamView {
    /// The terminal inside owns the keyboard once there is one (like an SSH tab); the tab's own handle
    /// only before that, so a dead tab still has somewhere for Enter to land.
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.edit_open()
            && let Some(h) = self
                .down_state
                .edit
                .as_ref()
                .and_then(|e| e.handles(cx).into_iter().next())
        {
            return h;
        }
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
        pane_size: Option<gpui::Size<gpui::Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> StreamView {
        let mut v = StreamView {
            pane_size,
            notices: plan
                .notices
                .iter()
                .map(|n| crate::ui::display::message_text(n))
                .collect(),
            history: Vec::new(),
            resends_password: false,
            ext_wait: None,
            kept: None,
            restart_guard: Default::default(),
            down_state: crate::session_down::Down::new(),
            plan,
            settings,
            theme,
            term: None,
            observe: false,
            prod_firewall: false,
            prod_custom_rules: Arc::new(Vec::new()),
            _sub: None,
            _obs: None,
            focus: cx.focus_handle(),
            ended: None,
            last_login: None,
            established: false,
            popover: None,
            dialog_focus: cx.focus_handle(),
            _dialog_focus_in: None,
            auto_reconnect: crate::reconnect::AutoReconnect::new(),
            serial_overrides: plan::SerialOverrides::default(),
            _auto_reconnect_task: None,
            bound_window: None,
            counters: super::pro::SerialCounters::default(),
            _counter_decay_task: None,
            _counter_flush_task: None,
            _tx_poll_task: None,
            hex: super::hex_view::HexViewState::default(),
            hex_last_paint: None,
            _hex_flush_task: None,
            timestamp_mode: crate::terminal::TimestampMode::Off,
            send_panel: super::send_panel::SendPanelState::new(cx),
            file_send_panel: super::file_send_ui::FileSendPanelState::new(cx),
            active_file_send: None,
        };
        v.rebind_window_subs(window, cx);
        let first = std::mem::take(&mut v.notices);
        for n in first {
            v.note(n, false, cx);
        }
        v.start(StartKind::Fresh, window, cx);
        v
    }

    /// Register focus-in listeners on `window` (and re-register if moved to a different OS window).
    fn rebind_window_subs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bound_window = Some(window.window_handle().window_id());
        // The banner's letters wait out the quiet rule again when it moves into the window's dialog.
        let dialog = self.dialog_focus.clone();
        self._dialog_focus_in = Some(cx.on_focus_in(&dialog, window, |this, _w, _cx| {
            this.down_state
                .banner_shown_again(this.down(), Instant::now());
        }));
    }

    /// The bookmark this tab was opened from; `None` once "Edit and retry" retargeted it.
    pub fn bookmark_id(&self) -> Option<&str> {
        if self.down_state.edited() {
            None
        } else {
            self.plan.bookmark_id.as_deref()
        }
    }

    pub fn kind(&self) -> StreamKind {
        self.plan.kind()
    }

    pub fn stream_kind(&self) -> super::plan::StreamKind {
        self.plan.kind()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn new_for_test(
        plan: StreamPlan,
        settings: TermSettings,
        theme: Arc<Theme>,
        cx: &mut Context<Self>,
    ) -> StreamView {
        StreamView {
            pane_size: None,
            plan,
            settings,
            theme,
            term: None,
            observe: false,
            prod_firewall: false,
            prod_custom_rules: Arc::new(Vec::new()),
            kept: None,
            _sub: None,
            _obs: None,
            focus: cx.focus_handle(),
            ended: None,
            last_login: None,
            established: false,
            notices: Vec::new(),
            popover: None,
            history: Vec::new(),
            resends_password: false,
            ext_wait: None,
            restart_guard: Default::default(),
            down_state: crate::session_down::Down::new(),
            dialog_focus: cx.focus_handle(),
            _dialog_focus_in: None,
            auto_reconnect: crate::reconnect::AutoReconnect::new(),
            serial_overrides: plan::SerialOverrides::default(),
            _auto_reconnect_task: None,
            bound_window: None,
            counters: super::pro::SerialCounters::default(),
            _counter_decay_task: None,
            _counter_flush_task: None,
            _tx_poll_task: None,
            hex: super::hex_view::HexViewState::default(),
            hex_last_paint: None,
            _hex_flush_task: None,
            timestamp_mode: crate::terminal::TimestampMode::Off,
            send_panel: super::send_panel::SendPanelState::new(cx),
            file_send_panel: super::file_send_ui::FileSendPanelState::new(cx),
            active_file_send: None,
        }
    }
    pub fn is_ended(&self) -> bool {
        self.ended.is_some()
    }

    pub fn terminal_view(&self) -> Option<Entity<TerminalView>> {
        self.term.clone()
    }

    pub fn is_observe(&self) -> bool {
        self.observe
    }

    pub fn set_observe(&mut self, on: bool, cx: &mut Context<Self>) {
        self.observe = on;
        if on && let Some(active) = self.active_file_send.take() {
            active.cancel();
            self.note(
                "Raw file send cancelled: Observe mode enabled.".into(),
                true,
                cx,
            );
        }
        if let Some(tv) = &self.term {
            tv.update(cx, |v, cx| v.set_observe(on, cx));
        }
        cx.notify();
    }

    pub fn set_prod_firewall(
        &mut self,
        active: bool,
        custom_rules: Arc<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        self.prod_firewall = active;
        self.prod_custom_rules = custom_rules.clone();
        if let Some(tv) = &self.term {
            tv.update(cx, |v, _| v.set_prod_firewall(active, custom_rules));
        }
    }

    /// This tab was retargeted by "Edit and retry" (see `SshView::is_edited`).
    pub fn is_edited(&self) -> bool {
        self.down_state.edited()
    }

    /// The host or port this tab is pointed at now, as a label.
    pub fn current_label(&self) -> String {
        self.plan.host()
    }

    /// Protocol label for display ("Telnet" or "Serial").
    pub fn protocol_label(&self) -> &'static str {
        self.plan.kind().label()
    }

    /// Destination string for display (host/port or serial port).
    pub fn target_display(&self) -> String {
        self.plan.target()
    }

    pub fn title(&self, cx: &App) -> String {
        match &self.term {
            Some(t) => t.read(cx).title.clone(),
            None => crate::ui::display::title_text(&self.plan.label, self.plan.kind().label()),
        }
    }

    /// The authoritative connection status read directly from the session's shared state.
    fn live_status(&self, cx: &App) -> StreamStatus {
        let Some(shared) = self
            .term
            .as_ref()
            .and_then(|t| t.read(cx).terminal().map(|t| t.shared.clone()))
        else {
            return StreamStatus::default();
        };
        shared
            .stream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The pane is at its terminal: the session is up and no login automation or dead link is in
    /// the way (`status::at_terminal`). Read from the live shared status of the session, the same
    /// source the input gate uses.
    pub fn at_terminal(&self, cx: &App) -> bool {
        if self.ended.is_some() {
            return false;
        }
        let st = self.live_status(cx);
        super::status::at_terminal(&st, self.plan.has_login_automation())
    }

    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        let mut v = vec![self.focus.clone(), self.dialog_focus.clone()];
        if let Some(t) = &self.term {
            v.extend(t.read(cx).handles(cx));
        }
        if let Some(e) = &self.down_state.edit {
            v.extend(e.handles(cx));
        }
        v.extend(self.send_panel.handles(cx));
        v.extend(self.file_send_panel.handles(cx));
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

    /// The logging settings for the next session of this tab (a reconnect). The running log stays.
    pub fn set_log_spec(&mut self, spec: Option<super::logging::LogSpec>) {
        self.settings.log = spec;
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

    /// The pane's size changed (layout change); a later (re)start begins with it.
    pub fn set_pane_size(&mut self, size: gpui::Size<gpui::Pixels>, cx: &mut Context<Self>) {
        if self.pane_size != Some(size) {
            self.pane_size = Some(size);
            // Whether the banner fits the pane may have changed.
            cx.notify();
        }
    }

    fn content_size(&self, window: &Window, cx: &App) -> gpui::Size<gpui::Pixels> {
        let full = self
            .pane_size
            .or_else(|| cx.try_global::<crate::app::ContentArea>().map(|c| c.0))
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
    ///
    /// A live session is never restarted from here (a late answer to an old request, a second Enter):
    /// the new plan is dropped, with its password.
    pub fn restart(&mut self, plan: StreamPlan, window: &mut Window, cx: &mut Context<Self>) {
        if !self.restart_allowed() {
            plan.release_password();
            return;
        }
        let target_changed = stream_target_changed(&self.plan, self.down_state.edited(), &plan);
        if target_changed || serial_bookmark_changed(&self.plan, &plan) {
            // The bookmark was edited (the port, or any serial setting): its values win over what
            // was toggled on the old bar.
            self.serial_overrides = plan::SerialOverrides::default();
        }
        self.plan.release_password();
        self.plan = plan;
        let fresh: Vec<String> = self.plan.notices.clone();
        for n in fresh {
            self.note(n, false, cx);
        }
        self.start(StartKind::Reconnect { target_changed }, window, cx);
    }

    /// Connect again with the same plan (a quick-connect tab has no saved password). Ignored while
    /// the session is live.
    pub fn restart_same(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.restart_allowed() {
            return;
        }
        self.start(StartKind::RestartSame, window, cx);
    }

    /// The Reconnect action asked for a new session in place of this live one (the user confirmed).
    /// Only that request, made against this very attempt, may restart a session that is still alive.
    pub fn mark_reconnect(&mut self) {
        self.restart_guard.request();
    }

    /// A tab that ended may be restarted; a live one only by a deliberate request made for it. A late
    /// answer to an old request (an unlock that took a while) finds the tab live again and is dropped.
    fn restart_allowed(&self) -> bool {
        self.restart_guard.allows(self.ended.is_some())
    }

    /// Enter may reconnect now: the banner has been up long enough and any back-off has passed.
    pub fn may_retry(&self) -> bool {
        self.ended.is_some() && self.down_state.may_retry(Instant::now())
    }

    /// Show a message from NekoTerm in the notice bar (and keep it in the history); `toast` also raises a toast.
    /// Say what a password manager did: in the history and as a toast, not as a notice that would
    /// stay over the session after the user has logged in.
    fn say_lookup(&mut self, text: &str, cx: &mut Context<Self>) {
        let n = crate::ui::display::message_text(text);
        self.history.push(n.clone());
        if self.history.len() > HISTORY_CAP {
            self.history.remove(0);
        }
        let tab = crate::ui::display::title_text(&self.plan.label, self.plan.kind().label());
        cx.emit(StreamEvent::Notice(toast_text(&tab, &n)));
        cx.notify();
    }

    fn note(&mut self, text: String, toast: bool, cx: &mut Context<Self>) {
        let Some(n) = crate::ui::display::push_notice(&mut self.notices, &text) else {
            return;
        };
        self.history.push(n.clone());
        if self.history.len() > HISTORY_CAP {
            self.history.remove(0);
        }
        if toast {
            // The toast can be about a tab nobody is looking at: it says which one.
            let tab = crate::ui::display::title_text(&self.plan.label, self.plan.kind().label());
            cx.emit(StreamEvent::Notice(toast_text(&tab, &n)));
        }
    }

    /// The visible notices were dismissed (they stay in the history).
    pub fn dismiss_notices(&mut self, cx: &mut Context<Self>) {
        self.notices.clear();
        cx.notify();
    }

    pub fn toggle_details(&mut self, cx: &mut Context<Self>) {
        if self.plan.kind() == StreamKind::Telnet {
            self.toggle_popover(Popover::Details, cx);
        }
    }

    pub fn toggle_baud_menu(&mut self, cx: &mut Context<Self>) {
        if self.plan.kind() == StreamKind::Serial && self.ended.is_none() {
            self.toggle_popover(Popover::Baud, cx);
        }
    }

    pub fn toggle_notice_history(&mut self, cx: &mut Context<Self>) {
        self.toggle_popover(Popover::Notices, cx);
    }

    fn toggle_popover(&mut self, p: Popover, cx: &mut Context<Self>) {
        self.popover = if self.popover == Some(p) {
            None
        } else {
            Some(p)
        };
        cx.notify();
    }

    fn start(&mut self, kind: StartKind, window: &mut Window, cx: &mut Context<Self>) {
        // Dropping the previous terminal closes its session and flushes its log.
        // Its text is kept for the new session (nothing is kept from a session that never printed),
        // unless the target or privacy changed.
        self._auto_reconnect_task = None;
        self._counter_decay_task = None;
        self._counter_flush_task = None;
        self._tx_poll_task = None;
        self._hex_flush_task = None;
        self.hex_last_paint = None;
        self.hex.last_gen = 0;
        self.hex.last_count = 0;
        self.send_panel.macros.clear();
        self.counters.reset_for_new_session();
        if let Some(active) = self.active_file_send.take() {
            active.cancel();
        }
        // The one reset of the down period (and of the auto-reconnect history with it).
        self.down_state
            .reset_for(kind, Some(&mut self.auto_reconnect));
        if matches!(
            kind,
            StartKind::Edited
                | StartKind::Reconnect {
                    target_changed: true
                }
        ) {
            self.kept = None;
        } else if let Some(old) = self.term.as_ref().and_then(|t| t.read(cx).carry()) {
            self.kept = Some(old);
        }
        if let Some(old_term) = &self.term {
            old_term.update(cx, |v, cx| {
                let _ = v.cancel_inband_for_close(cx);
                v.drop_gpu_images(window);
            });
        }
        self.term = None;
        self._sub = None;
        self._obs = None;
        self.ended = None;
        self.last_login = None;
        self.established = false;
        self.popover = None;
        self.restart_guard.new_attempt();
        self.ext_wait = None;
        // A looked-up password serves one attempt.
        if self.plan.external.refs.get(Use::Password(0)).is_some() {
            self.plan.release_password();
            self.plan.set_password(None);
        }
        if self.look_up_password(window, cx) {
            return;
        }
        self.dial(window, cx);
    }

    /// The password of a telnet login is a reference: ask the manager now, off the UI thread,
    /// and dial when it answered. False: nothing to look up.
    fn look_up_password(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(manager) = self
            .plan
            .external
            .refs
            .get(Use::Password(0))
            .map(|r| r.manager_label())
        else {
            return false;
        };
        let Some(attempt) = crate::app::services(cx).and_then(|svc| {
            let external = &self.plan.external;
            Attempt::new(&svc, &external.refs, external.unattended, |_| {})
        }) else {
            return false;
        };
        let cancel = attempt.canceller();
        let started_in = window.window_handle();
        let task = cx.spawn(async move |this, cx| {
            let found: Result<_, std::convert::Infallible> =
                attempt.fetch_text_after(Use::Password(0), || Ok(())).await;
            let found = found.unwrap_or_else(|e| match e {});
            crate::app::in_window_now(
                &this,
                started_in,
                |v| v.bound_window,
                cx,
                |v, window, cx| {
                    v.ext_wait = None;
                    match found {
                        Some(Ok(password)) => v.plan.set_password(Some(password)),
                        // Nobody is there to type it: the attempt ends with the reason.
                        Some(Err(why)) if v.plan.external.unattended => {
                            v.say_lookup(&why, cx);
                            v.on_end(SessionEnd::Failed(why), cx);
                            v.cancel_auto_reconnect(cx);
                            return;
                        }
                        // Without it the session starts and the user types the password.
                        Some(Err(why)) => v.say_lookup(&why, cx),
                        None => {}
                    }
                    v.dial(window, cx);
                },
            );
        });
        self.ext_wait = Some(ExtWait {
            manager,
            _cancel: cancel,
            _task: task,
        });
        cx.emit(StreamEvent::WantsFocus);
        cx.emit(StreamEvent::TitleChanged);
        cx.notify();
        true
    }

    fn cancel_lookup(&mut self, cx: &mut Context<Self>) {
        if self.ext_wait.take().is_some() {
            self.on_end(SessionEnd::Failed("cancelled".into()), cx);
            self.cancel_auto_reconnect(cx);
        }
    }

    fn dial(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.resends_password =
            self.plan.telnet().is_some_and(|t| t.login.is_some()) && self.plan.password().is_some();
        let content = self.content_size(window, cx);
        let (cols, rows) = estimate_grid_for(
            window,
            &self.settings.font,
            self.settings.font_size,
            content,
        );
        let (pair, flavour) = match &self.plan.target {
            StreamTarget::Telnet { session: t, .. } => {
                match plan::telnet_options(&self.plan, cols, rows) {
                    Some(opts) => (
                        nekoterm_core::stream::connect_telnet(&t.host, t.port, opts),
                        Flavour::Telnet,
                    ),
                    None => (
                        nekoterm_core::stream::failed(
                            nekoterm_core::stream::SessionKind::Telnet,
                            "this bookmark has no telnet settings",
                        ),
                        Flavour::Telnet,
                    ),
                }
            }
            StreamTarget::Serial(s) => (
                nekoterm_core::stream::open_serial(
                    &s.port,
                    plan::serial_options(&self.serial_overrides.apply(s)),
                ),
                Flavour::Serial,
            ),
        };
        let connected = match adapter::connected_with_detect(
            pair.0,
            pair.1,
            flavour,
            self.settings.inband_transfers,
        ) {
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
        let carry = self.kept.take();
        let is_serial = self.plan.kind() == StreamKind::Serial;
        let ts_mode = self.timestamp_mode;
        let view = cx.new(|cx| {
            let mut tv = TerminalView::from_connected_with(
                settings, theme, title, connected, carry, cols, rows, cx,
            );
            let private = self.plan.private;
            let host_label = self.plan.label.clone();
            tv.set_inband_ledger_context(private, String::new(), host_label);
            tv.set_observe(self.observe, cx);
            tv.set_prod_firewall(self.prod_firewall, self.prod_custom_rules.clone());
            if is_serial {
                tv.enable_line_timestamps();
                if ts_mode != crate::terminal::TimestampMode::Off {
                    tv.set_timestamp_mode(ts_mode, cx);
                }
            }
            tv
        });
        self._sub = Some(cx.subscribe(&view, |this, _v, ev, cx| match ev {
            ViewEvent::TitleChanged => cx.emit(StreamEvent::TitleChanged),
            ViewEvent::Typed(t) => {
                if this.plan.kind() == StreamKind::Serial {
                    this.schedule_tx_telemetry_refresh(cx);
                }
                cx.emit(StreamEvent::Typed(t.clone()));
            }
            ViewEvent::ContextMenu(r) => cx.emit(StreamEvent::ContextMenu(r.clone())),
            ViewEvent::OpenLink(u) => cx.emit(StreamEvent::OpenLink(u.clone())),
            ViewEvent::OpenFileLink(_) => {}
            ViewEvent::Bell => cx.emit(StreamEvent::Bell),
            // Only SSH tabs run Mosh and Eternal Terminal sessions.
            ViewEvent::Restarted | ViewEvent::Link(_) => {}
            ViewEvent::PasteRequested {
                text,
                hidden,
                broadcast,
            } => cx.emit(StreamEvent::PasteRequested {
                text: text.clone(),
                hidden: *hidden,
                broadcast: *broadcast,
            }),
            ViewEvent::Notice(n) => this.note(n.clone(), false, cx),
            ViewEvent::Ended(end) => this.on_end(end.clone(), cx),
            ViewEvent::Activity { bell } => cx.emit(StreamEvent::Activity { bell: *bell }),
            ViewEvent::TriggerAlert(name, more) => {
                cx.emit(StreamEvent::TriggerAlert(name.clone(), *more))
            }
            ViewEvent::Notification { title, body } => cx.emit(StreamEvent::Notification {
                title: title.clone(),
                body: body.clone(),
            }),
            ViewEvent::SearchAllTabs { query, opts } => cx.emit(StreamEvent::SearchAllTabs {
                query: query.clone(),
                opts: *opts,
            }),
            ViewEvent::ClipboardWrite(text) => cx.emit(StreamEvent::ClipboardWrite(text.clone())),
            ViewEvent::ClipboardDropped(text) => {
                cx.emit(StreamEvent::ClipboardDropped(text.clone()))
            }
            ViewEvent::ScrollChanged => cx.emit(StreamEvent::ScrollChanged),
            ViewEvent::ModeChanged => cx.emit(StreamEvent::ModeChanged),
            ViewEvent::GridResized => cx.emit(StreamEvent::GridResized),
            ViewEvent::InbandTransferChanged => cx.emit(StreamEvent::TransfersChanged),
            ViewEvent::Pointed => cx.emit(StreamEvent::Pointed),
            ViewEvent::ExternalDrop(_) | ViewEvent::RemoteDrop { .. } => {}
            ViewEvent::FirewallBlocked {
                line,
                hit,
                submit,
                session_token,
            } => cx.emit(StreamEvent::FirewallBlocked {
                line: line.clone(),
                hit: hit.clone(),
                submit: submit.clone(),
                session_token: *session_token,
            }),
            ViewEvent::BroadcastSubmit {
                submit,
                hidden,
                session_token,
            } => cx.emit(StreamEvent::BroadcastSubmit {
                submit: submit.clone(),
                hidden: *hidden,
                session_token: *session_token,
            }),
            ViewEvent::FlightMark {
                session_token,
                mark,
            } => cx.emit(StreamEvent::FlightMark {
                session_token: *session_token,
                mark: mark.clone(),
            }),
            ViewEvent::FleetMark {
                session_token,
                event,
            } => cx.emit(StreamEvent::FleetMark {
                session_token: *session_token,
                event: event.clone(),
            }),
            ViewEvent::Tmux(_) => {}
        }));
        self._obs = Some(cx.observe(&view, |this, term, cx| this.on_term_changed(&term, cx)));
        self.term = Some(view);
        cx.emit(StreamEvent::WantsFocus);
        cx.emit(StreamEvent::TitleChanged);
        cx.notify();
    }

    fn on_term_changed(&mut self, term: &Entity<TerminalView>, cx: &mut Context<Self>) {
        if self.plan.kind() == StreamKind::Serial {
            self.poll_serial_telemetry(cx);
        }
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
        let was_login = self.last_login;
        self.last_login = st.login;
        if st.was_connected() && !self.established {
            self.established = true;
            self.auto_reconnect.on_connected();
            self._auto_reconnect_task = None;
            cx.emit(StreamEvent::Established);
        }
        if st.login != was_login
            && let Some(
                l @ (LoginState::Cancelled
                | LoginState::TimedOut
                | LoginState::GaveUp
                | LoginState::Refused),
            ) = st.login
        {
            self.note_login(l, cx);
        }
        // The automation is over: the saved password is not needed any more.
        if st.login_finished() {
            self.plan.release_password();
        }
        cx.notify();
    }

    /// Say how the automatic login ended. A password manager is named only when its password was
    /// what the login sent (`resends_password`, decided by `dial`), not when the user typed one.
    fn note_login(&mut self, l: LoginState, cx: &mut Context<Self>) {
        let n = format!("Automatic login: {}.", login_text(l));
        if l == LoginState::Refused
            && self.resends_password
            && let Some(r) = self.plan.external.refs.get(Use::Password(0))
        {
            self.say_lookup(&format!("{n} {}", refused_text(r.manager_label())), cx);
        } else {
            self.note(n, true, cx);
        }
    }

    pub fn on_manual_reconnect(&mut self, cx: &mut Context<Self>) {
        self.auto_reconnect.on_manual_reconnect();
        self._auto_reconnect_task = None;
        cx.notify();
    }

    pub fn is_auto_reconnect_attempting(&self) -> bool {
        self.auto_reconnect.is_attempting()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn is_auto_reconnect_counting_down(&self) -> bool {
        self.auto_reconnect.is_counting_down()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn stop_stream_for_test(&mut self) {
        self.term = None;
        self._sub = None;
        self._obs = None;
        self.ended = Some(SessionEnd::Lost("drop".into()));
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn test_arm_countdown(&mut self) -> u64 {
        self.stop_stream_for_test();
        self.auto_reconnect.on_connected();
        let (g, _) = self
            .auto_reconnect
            .on_disconnect(
                Transport::Telnet,
                &Reason::ConnectionLost("drop".into()),
                true,
                false,
                Instant::now(),
            )
            .expect("arm");
        g
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn test_enter_attempting(&mut self) {
        let g = self.test_arm_countdown();
        let future = Instant::now() + Duration::from_secs(60);
        assert!(self.auto_reconnect.take_due(g, future));
    }

    pub fn cancel_auto_reconnect(&mut self, cx: &mut Context<Self>) {
        self.auto_reconnect.cancel();
        self._auto_reconnect_task = None;
        cx.notify();
    }

    fn maybe_schedule_auto_reconnect(&mut self, reason: &Reason, cx: &mut Context<Self>) {
        let enabled = crate::reconnect::enabled(&crate::app::settings(cx));
        let now = Instant::now();
        let min_delay = self
            .down_state
            .retry_at()
            .map_or(Duration::ZERO, |t| t.saturating_duration_since(now));
        let Some((generation, delay)) = self.auto_reconnect.on_disconnect_at(
            self.transport(),
            reason,
            enabled,
            self.plan.private,
            min_delay,
            now,
        ) else {
            self._auto_reconnect_task = None;
            return;
        };
        self._auto_reconnect_task = Some(crate::reconnect::spawn_countdown(
            generation,
            now + delay,
            cx,
        ));
    }

    fn on_end(&mut self, end: SessionEnd, cx: &mut Context<Self>) {
        if self.ended.is_some() {
            return;
        }
        self._counter_decay_task = None;
        self._counter_flush_task = None;
        self._tx_poll_task = None;
        self._hex_flush_task = None;
        self.send_panel.open = false;
        self.send_panel.save_form_open = false;
        self.send_panel.error = None;
        self.file_send_panel.open = false;
        self.file_send_panel.error = None;
        if let Some(active) = self.active_file_send.take() {
            active.cancel();
        }
        self.plan.release_password();
        if self.popover == Some(Popover::Baud) {
            self.popover = None;
        }
        if end.is_clean() {
            self.auto_reconnect.cancel();
            self._auto_reconnect_task = None;
            cx.emit(StreamEvent::Close);
        }
        // Read live status directly from `shared.stream`: `on_end` runs before `cx.observe`
        // delivers `on_term_changed`.
        let st = self.live_status(cx);
        // Back-off: an attempt that never connected makes the next one wait longer.
        if st.was_connected() && !self.established {
            self.established = true;
            self.auto_reconnect.on_connected();
        }
        self.down_state
            .attempt_ended(st.was_connected(), Instant::now());
        let wait = retry_delay(self.down_state.failures());
        let reason = Reason::from_end(self.transport(), &end, st.was_connected());
        let retryable =
            !end.is_clean() && crate::reconnect::is_retryable_end(self.transport(), &end, &reason);
        self.ended = Some(end);
        if !matches!(self.ended, Some(ref e) if e.is_clean()) {
            cx.emit(StreamEvent::Disconnected);
        }
        if retryable {
            self.maybe_schedule_auto_reconnect(&reason, cx);
        } else {
            self.auto_reconnect.cancel();
            self._auto_reconnect_task = None;
        }
        cx.emit(StreamEvent::WantsFocus);
        cx.notify();
        // Repaint the banner as the wait runs down.
        cx.spawn(async move |this, cx| {
            let until = Instant::now() + wait;
            loop {
                let left = until.saturating_duration_since(Instant::now());
                cx.background_executor()
                    .timer(left.min(Duration::from_secs(1)) + Duration::from_millis(5))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() || Instant::now() >= until {
                    return;
                }
            }
        })
        .detach();
    }

    /// The banner's letters and Enter on a dead tab. (Keys while connected belong to the terminal.)
    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The edit form's fields take every key while it is open.
        if self.edit_open() || self.pro_drawer_has_focus(window, cx) {
            return;
        }
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        if self.ext_wait.is_some()
            && ks.key == "escape"
            && crate::ui::focus::terminal_accepts_input(window, cx)
        {
            cx.stop_propagation();
            self.cancel_lookup(cx);
            return;
        }
        if !self.down() || !crate::ui::focus::terminal_accepts_input(window, cx) {
            return;
        }
        if let Some(t) = &self.term
            && !crate::disconnect::banner_takes_keys(t.read(cx).find_has_focus(window, cx))
        {
            return;
        }
        // A banner set aside ("not now") is not on screen: a key acts on nothing and brings it back
        // (review F2).
        if crate::pane_question::pane_key(self.down_state.banner_aside, &ks.key)
            == crate::pane_question::PaneKey::BringBack
        {
            cx.stop_propagation();
            self.bring_banner_back(cx);
            return;
        }
        if self.auto_reconnect.is_counting_down()
            && ks.key == "escape"
            && !m.control
            && !m.alt
            && !m.platform
            && !m.shift
        {
            cx.stop_propagation();
            self.cancel_auto_reconnect(cx);
            return;
        }
        let mods = Mods {
            control: m.control,
            alt: m.alt,
            platform: m.platform,
        };
        let counts = self.press_gate(cx);
        if !disconnect::letters_active(self.down(), self.edit_open(), self.reconnecting()) {
            return;
        }
        match disconnect::key_outcome(&ks.key, mods, ev.is_held) {
            KeyOutcome::Run(a) => {
                cx.stop_propagation();
                if counts {
                    self.run_action(a, ks.key.chars().next(), window, cx);
                }
                return;
            }
            KeyOutcome::Swallow => {
                cx.stop_propagation();
                return;
            }
            KeyOutcome::Pass => {}
        }
        if disconnect::enter_reconnects(&ks.key, m.shift, mods, ev.is_held) {
            cx.stop_propagation();
            // A held key, a key the user was still typing when the session died, and a retry that
            // is backing off are all ignored; the banner says when Enter works.
            if counts {
                self.ask_reconnect(window, cx);
            }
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
        self.note(text, true, cx);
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

    /// DTR, RTS and baud as the live session has them (one source of truth: the bar and the next click
    /// both read it from there). The engine's automatic replug keeps what was set; a reconnect the user
    /// asks for builds a new session from the plan with `serial_overrides` laid over it, so what was toggled is
    /// carried over (and shown as "(changed)"). Before there is a session the plan's values stand in; a level nobody set is shown
    /// as high, the usual level of a freshly opened port.
    fn serial_lines(&self, cx: &App) -> (bool, bool, u32) {
        let live = self.byte(cx).and_then(|b| {
            b.downcast_ref::<nekoterm_core::serial::SerialSession>()
                .map(|s| (s.dtr(), s.rts(), s.baud_rate()))
        });
        let plan = self.plan.serial().map(|p| self.serial_overrides.apply(p));
        let (dtr, rts, baud) = live.unwrap_or_else(|| {
            (
                plan.as_ref().and_then(|p| p.dtr),
                plan.as_ref().and_then(|p| p.rts),
                plan.as_ref().map_or(0, |p| p.baud),
            )
        });
        (dtr.unwrap_or(true), rts.unwrap_or(true), baud)
    }

    /// " (changed)" after each of DTR, RTS and baud whose level on the bar is not the bookmark's.
    fn serial_changed_marks(&self) -> (&'static str, &'static str, &'static str) {
        let Some(saved) = self.plan.serial() else {
            return ("", "", "");
        };
        let o = &self.serial_overrides;
        let m = |c: bool| if c { " (changed)" } else { "" };
        (
            m(o.dtr_changed(saved)),
            m(o.rts_changed(saved)),
            m(o.baud_changed(saved)),
        )
    }

    fn observe_blocks_serial_control(&self, cx: &mut Context<Self>) -> bool {
        if self.observe {
            cx.emit(StreamEvent::Notice(
                crate::watch_only::SERIAL_BLOCKED.into(),
            ));
            return true;
        }
        false
    }

    pub fn toggle_dtr(&mut self, cx: &mut Context<Self>) {
        if self.observe_blocks_serial_control(cx) {
            return;
        }
        let level = !self.serial_lines(cx).0;
        if self.serial_op(cx, |s| s.set_dtr(level)).is_some() {
            self.serial_overrides.dtr = Some(level);
        }
        cx.notify();
    }

    pub fn toggle_rts(&mut self, cx: &mut Context<Self>) {
        if self.observe_blocks_serial_control(cx) {
            return;
        }
        let level = !self.serial_lines(cx).1;
        if self.serial_op(cx, |s| s.set_rts(level)).is_some() {
            self.serial_overrides.rts = Some(level);
        }
        cx.notify();
    }

    pub fn send_break(&mut self, cx: &mut Context<Self>) {
        if self.observe_blocks_serial_control(cx) {
            return;
        }
        self.serial_op(cx, |s| s.send_break(Duration::from_millis(250)));
        cx.notify();
    }

    pub fn set_baud(&mut self, baud: u32, cx: &mut Context<Self>) {
        if self.observe_blocks_serial_control(cx) {
            return;
        }
        if self.serial_op(cx, |s| s.set_baud_rate(baud)).is_some() {
            self.serial_overrides.baud = Some(baud);
        }
        self.popover = None;
        cx.notify();
    }

    /// The next faster (`step` 1) or slower (-1) rate of the menu, from the rate in force.
    pub fn step_baud(&mut self, step: i32, cx: &mut Context<Self>) {
        if self.plan.kind() != StreamKind::Serial || self.ended.is_some() {
            return;
        }
        let now = self.serial_lines(cx).2;
        if let Some(b) = next_baud(now, step) {
            self.set_baud(b, cx);
        }
    }

    // ------------------------------------------------------------ Serial Pro Tools

    fn pro_drawer_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.send_panel
            .handles(cx)
            .into_iter()
            .chain(self.file_send_panel.handles(cx))
            .any(|h| h.is_focused(window))
    }

    fn serial_tap(&self, cx: &App) -> Option<Arc<nekoterm_core::serial::HexTap>> {
        let b = self.byte(cx)?;
        b.downcast_ref::<nekoterm_core::serial::SerialSession>()
            .map(|s| s.hex_tap())
    }

    fn serial_live_counters(&self, cx: &App) -> Option<(u64, u64)> {
        let b = self.byte(cx)?;
        b.downcast_ref::<nekoterm_core::serial::SerialSession>()
            .map(|s| (s.tx_bytes(), s.rx_bytes()))
    }

    /// Compact TX/RX summary for optional mirroring in the bottom status bar.
    pub fn serial_counters_summary(&self, cx: &App) -> Option<String> {
        if self.plan.kind() != StreamKind::Serial || self.ended.is_some() {
            return None;
        }
        if let Some((tx, rx)) = self.serial_live_counters(cx) {
            let mut snap = self.counters.clone();
            snap.sample(tx, rx, Instant::now());
            return Some(snap.pill_label());
        }
        Some(self.counters.pill_label())
    }

    fn poll_serial_telemetry(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        let mut notify = false;
        let mut counters_painted = false;
        if let Some((tx, rx)) = self.serial_live_counters(cx) {
            let (repaint, arm_decay) = self.counters.sample(tx, rx, now);
            if repaint {
                notify = true;
                counters_painted = true;
                self._counter_flush_task = None;
            } else if self.counters.has_unpainted_update() && self._counter_flush_task.is_none() {
                let wait = self.counters.remaining_throttle(now);
                self._counter_flush_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |this, cx| {
                        this._counter_flush_task = None;
                        let now = Instant::now();
                        if let Some((tx, rx)) = this.serial_live_counters(cx) {
                            this.counters.sample(tx, rx, now);
                        }
                        if this.counters.flush_pending(now) {
                            cx.emit(StreamEvent::CountersChanged);
                            cx.notify();
                        }
                    });
                }));
            }
            if let Some(gen_id) = arm_decay {
                self._counter_decay_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(super::pro::RATE_IDLE_DECAY)
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if this.counters.decay_if_idle(gen_id) {
                            cx.emit(StreamEvent::CountersChanged);
                            cx.notify();
                        }
                    });
                }));
            }
        }
        if self.hex.mode.is_hex_visible() {
            let prev_gen = self.hex.last_gen;
            let tap = self.serial_tap(cx);
            let cur_gen = tap.as_ref().map_or(0, |t| t.generation());
            if cur_gen != prev_gen {
                let due = self.hex_last_paint.is_none_or(|p| {
                    now.saturating_duration_since(p) >= super::pro::HEX_REPAINT_MIN
                });
                if due {
                    self.hex.sync_follow(tap.as_ref());
                    self.hex_last_paint = Some(now);
                    self._hex_flush_task = None;
                    notify = true;
                } else if self._hex_flush_task.is_none() {
                    let wait = super::pro::HEX_REPAINT_MIN.saturating_sub(
                        now.saturating_duration_since(self.hex_last_paint.unwrap_or(now)),
                    );
                    self._hex_flush_task = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(wait).await;
                        let _ = this.update(cx, |this, cx| {
                            this._hex_flush_task = None;
                            if this.hex.mode.is_hex_visible() {
                                let tap = this.serial_tap(cx);
                                this.hex.sync_follow(tap.as_ref());
                                this.hex_last_paint = Some(Instant::now());
                                cx.notify();
                            }
                        });
                    }));
                }
            }
        }
        if counters_painted {
            cx.emit(StreamEvent::CountersChanged);
        }
        if notify {
            cx.notify();
        }
    }

    fn schedule_tx_telemetry_refresh(&mut self, cx: &mut Context<Self>) {
        self.poll_serial_telemetry(cx);
        if self._tx_poll_task.is_some() {
            return;
        }
        self._tx_poll_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(30))
                .await;
            let _ = this.update(cx, |this, cx| {
                this._tx_poll_task = None;
                this.poll_serial_telemetry(cx);
            });
        }));
    }

    pub fn reset_counters(&mut self, cx: &mut Context<Self>) {
        if self.plan.kind() != StreamKind::Serial {
            return;
        }
        let (tx, rx) = self.serial_live_counters(cx).unwrap_or((0, 0));
        self.counters.reset_display(tx, rx, Instant::now());
        self._counter_decay_task = None;
        self._counter_flush_task = None;
        cx.emit(StreamEvent::CountersChanged);
        cx.notify();
    }

    pub fn toggle_hex_view(&mut self, cx: &mut Context<Self>) {
        if self.plan.kind() != StreamKind::Serial {
            return;
        }
        self.hex.mode = self.hex.mode.cycle();
        if self.hex.mode.is_hex_visible() {
            let tap = self.serial_tap(cx);
            self.hex.sync_follow(tap.as_ref());
        }
        cx.notify();
    }

    pub fn set_hex_mode(&mut self, mode: super::pro::SerialViewMode, cx: &mut Context<Self>) {
        if self.plan.kind() != StreamKind::Serial {
            return;
        }
        self.hex.mode = mode;
        if mode.is_hex_visible() {
            let tap = self.serial_tap(cx);
            self.hex.sync_follow(tap.as_ref());
        }
        cx.notify();
    }

    pub fn set_hex_filter(
        &mut self,
        filter: nekoterm_core::serial::HexFilter,
        cx: &mut Context<Self>,
    ) {
        self.hex.filter = filter;
        let tap = self.serial_tap(cx);
        self.hex.sync_follow(tap.as_ref());
        cx.notify();
    }

    pub fn hex_follow_active(&self) -> bool {
        self.hex.follow
    }

    pub fn pause_hex_follow(&mut self, cx: &mut Context<Self>) {
        if self.hex.follow {
            self.hex.follow = false;
            cx.notify();
        }
    }

    pub fn toggle_hex_follow(&mut self, cx: &mut Context<Self>) {
        self.hex.follow = !self.hex.follow;
        if self.hex.follow {
            let count = self
                .serial_tap(cx)
                .map_or(0, |t| t.filtered_len(self.hex.filter));
            self.hex.scroll_to_bottom(count);
        }
        cx.notify();
    }

    pub fn copy_hex_dump(&mut self, cx: &mut Context<Self>) {
        let Some(tap) = self.serial_tap(cx) else {
            return;
        };
        let text = tap.copy_hex(self.hex.filter, nekoterm_core::serial::DEFAULT_COPY_HEX_CAP);
        if text.is_empty() {
            self.note("No hex bytes to copy.".into(), false, cx);
        } else {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            self.note("Copied hex dump to clipboard.".into(), false, cx);
        }
        cx.notify();
    }

    pub fn clear_hex_dump(&mut self, cx: &mut Context<Self>) {
        if let Some(tap) = self.serial_tap(cx) {
            tap.clear();
            self.hex.sync_follow(Some(&tap));
        }
        cx.notify();
    }

    pub fn toggle_timestamps(&mut self, cx: &mut Context<Self>) {
        if self.plan.kind() != StreamKind::Serial {
            return;
        }
        self.timestamp_mode = self.timestamp_mode.cycle();
        let mode = self.timestamp_mode;
        if let Some(tv) = &self.term {
            tv.update(cx, |v, cx| v.set_timestamp_mode(mode, cx));
        }
        cx.notify();
    }

    #[cfg(all(test, not(windows)))]
    pub fn timestamp_mode(&self) -> crate::terminal::TimestampMode {
        self.timestamp_mode
    }

    #[cfg(all(test, not(windows)))]
    pub fn hex_view_mode(&self) -> super::pro::SerialViewMode {
        self.hex.mode
    }

    #[cfg(all(test, not(windows)))]
    pub fn send_panel_open(&self) -> bool {
        self.send_panel.open
    }

    #[cfg(all(test, not(windows)))]
    pub fn has_active_file_send(&self) -> bool {
        self.active_file_send.is_some()
    }

    fn reload_serial_macros(&mut self, cx: &mut Context<Self>) {
        let Some(store) = crate::app::services(cx).map(|s| s.store().clone()) else {
            return;
        };
        let bid = self.bookmark_id().map(str::to_string);
        match store.list_serial_macros(bid.as_deref()) {
            Ok(list) => {
                self.send_panel.macros = list;
            }
            Err(e) => {
                self.send_panel.error = Some(format!("Could not load macros: {e}"));
            }
        }
    }

    pub fn toggle_send_hex(&mut self, cx: &mut Context<Self>) {
        if self.plan.kind() != StreamKind::Serial || self.ended.is_some() {
            return;
        }
        self.send_panel.open = !self.send_panel.open;
        if self.send_panel.open {
            self.send_panel.error = None;
            self.send_panel.focus_payload_next = true;
            self.reload_serial_macros(cx);
        } else {
            self.send_panel.save_form_open = false;
            cx.emit(StreamEvent::WantsFocus);
        }
        cx.notify();
    }

    pub fn close_send_panel(&mut self, cx: &mut Context<Self>) {
        if self.send_panel.open {
            self.send_panel.open = false;
            self.send_panel.save_form_open = false;
            self.send_panel.error = None;
            cx.emit(StreamEvent::WantsFocus);
            cx.notify();
        }
    }

    pub fn set_send_kind(&mut self, kind: nekoterm_store::SerialMacroKind, cx: &mut Context<Self>) {
        self.send_panel.kind = kind;
        self.send_panel.error = None;
        cx.notify();
    }

    pub fn set_send_suffix(
        &mut self,
        suffix: nekoterm_core::serial::HexSuffix,
        cx: &mut Context<Self>,
    ) {
        self.send_panel.suffix = suffix;
        self.send_panel.error = None;
        cx.notify();
    }

    pub fn on_send_payload_changed(&mut self, cx: &mut Context<Self>) {
        self.send_panel.error = None;
        self.send_panel.history_idx = None;
        cx.notify();
    }

    pub fn clear_send_panel_error(&mut self, cx: &mut Context<Self>) {
        self.send_panel.error = None;
        cx.notify();
    }

    pub fn step_send_history(&mut self, up: bool, cx: &mut Context<Self>) -> bool {
        let moved = self.send_panel.step_history(up, cx);
        if moved {
            cx.notify();
        }
        moved
    }

    fn send_raw_bytes(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) -> bool {
        if self.observe_blocks_serial_control(cx) {
            return false;
        }
        if self.ended.is_some() {
            self.say("Cannot send: serial session has ended.".into(), cx);
            return false;
        }
        let Some(b) = self.byte(cx) else {
            self.say("Cannot send: serial port is not open.".into(), cx);
            return false;
        };
        let Some(s) = b.downcast_ref::<nekoterm_core::serial::SerialSession>() else {
            return false;
        };
        if s.link() != nekoterm_core::serial::Link::Up {
            self.say(
                "Cannot send while the serial port is disconnected.".into(),
                cx,
            );
            return false;
        }
        match s.try_send_raw(bytes::Bytes::from(bytes)) {
            Ok(()) => {
                self.schedule_tx_telemetry_refresh(cx);
                true
            }
            Err(nekoterm_core::stream::TryWriteError::Full(_)) => {
                self.say("Serial transmit queue is full; try again.".into(), cx);
                false
            }
            Err(nekoterm_core::stream::TryWriteError::Closed) => {
                self.say("Cannot send: serial session is closed.".into(), cx);
                false
            }
        }
    }

    pub fn submit_send_panel(&mut self, cx: &mut Context<Self>) {
        let raw = self.send_panel.payload_field.read(cx).text().to_string();
        let bytes = match super::send_panel::encode_payload(
            self.send_panel.kind,
            &raw,
            self.send_panel.suffix,
        ) {
            Ok(b) => b,
            Err(e) => {
                self.send_panel.error = Some(e);
                cx.notify();
                return;
            }
        };
        if self.send_raw_bytes(bytes, cx) {
            self.send_panel.push_history(raw);
            self.send_panel.error = None;
            cx.notify();
        }
    }

    pub fn toggle_save_macro_form(&mut self, cx: &mut Context<Self>) {
        if self.plan.private {
            self.say("Cannot save macros from a Private tab.".into(), cx);
            return;
        }
        self.send_panel.save_form_open = !self.send_panel.save_form_open;
        if self.send_panel.save_form_open {
            self.send_panel.save_for_bookmark = self.bookmark_id().is_some();
            self.send_panel.focus_name_next = true;
        }
        self.send_panel.error = None;
        cx.notify();
    }

    pub fn close_save_macro_form(&mut self, cx: &mut Context<Self>) {
        self.send_panel.save_form_open = false;
        self.send_panel.focus_payload_next = true;
        self.send_panel.error = None;
        cx.notify();
    }

    pub fn set_macro_scope_bookmark(&mut self, scoped: bool, cx: &mut Context<Self>) {
        self.send_panel.save_for_bookmark = scoped && self.bookmark_id().is_some();
        cx.notify();
    }

    pub fn save_current_macro(&mut self, cx: &mut Context<Self>) {
        if self.plan.private {
            self.say("Cannot save macros from a Private tab.".into(), cx);
            return;
        }
        let name = self
            .send_panel
            .name_field
            .read(cx)
            .text()
            .trim()
            .to_string();
        let payload = self.send_panel.payload_field.read(cx).text().to_string();
        if let Err(e) = super::send_panel::encode_payload(
            self.send_panel.kind,
            &payload,
            self.send_panel.suffix,
        ) {
            self.send_panel.error = Some(e);
            cx.notify();
            return;
        }
        let Some(store) = crate::app::services(cx).map(|s| s.store().clone()) else {
            self.send_panel.error = Some("Macro storage is unavailable.".into());
            cx.notify();
            return;
        };
        let input = nekoterm_store::SerialMacroInput {
            name,
            kind: self.send_panel.kind,
            payload,
            suffix: super::send_panel::suffix_to_store(self.send_panel.suffix),
            bookmark_id: if self.send_panel.save_for_bookmark {
                self.bookmark_id().map(str::to_string)
            } else {
                None
            },
            sort_order: self.send_panel.macros.len() as i64,
        };
        match store.create_serial_macro(&input) {
            Ok(_) => {
                self.send_panel
                    .name_field
                    .update(cx, |f, cx| f.set_text("", cx));
                self.send_panel.save_form_open = false;
                self.send_panel.error = None;
                self.reload_serial_macros(cx);
                cx.notify();
            }
            Err(e) => {
                self.send_panel.error = Some(e.to_string());
                cx.notify();
            }
        }
    }

    pub fn run_saved_macro(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(m) = self.send_panel.macros.iter().find(|m| m.id == id).cloned() else {
            return;
        };
        let sfx = super::send_panel::suffix_from_store(m.suffix);
        match super::send_panel::encode_payload(m.kind, &m.payload, sfx) {
            Ok(bytes) => {
                self.send_raw_bytes(bytes, cx);
            }
            Err(e) => {
                self.say(format!("Could not send macro: {e}"), cx);
            }
        }
    }

    pub fn delete_saved_macro(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.plan.private {
            self.say("Cannot remove macros from a Private tab.".into(), cx);
            return;
        }
        let Some(store) = crate::app::services(cx).map(|s| s.store().clone()) else {
            return;
        };
        match store.delete_serial_macro(id) {
            Ok(_) => {
                self.reload_serial_macros(cx);
                cx.notify();
            }
            Err(e) => {
                self.send_panel.error = Some(format!("Could not remove macro: {e}"));
                cx.notify();
            }
        }
    }

    pub fn toggle_send_file(&mut self, cx: &mut Context<Self>) {
        if self.plan.kind() != StreamKind::Serial || self.ended.is_some() {
            return;
        }
        self.file_send_panel.open = !self.file_send_panel.open;
        self.file_send_panel.error = None;
        if self.file_send_panel.open {
            self.file_send_panel.focus_first_next = true;
        } else {
            cx.emit(StreamEvent::WantsFocus);
        }
        cx.notify();
    }

    pub fn close_file_send_panel(&mut self, cx: &mut Context<Self>) {
        if self.file_send_panel.open {
            self.file_send_panel.open = false;
            self.file_send_panel.error = None;
            cx.emit(StreamEvent::WantsFocus);
            cx.notify();
        }
    }

    pub fn clear_file_send_error(&mut self, cx: &mut Context<Self>) {
        self.file_send_panel.error = None;
        cx.notify();
    }

    pub fn set_file_send_eol(&mut self, eol: nekoterm_core::serial::Eol, cx: &mut Context<Self>) {
        self.file_send_panel.tx_eol = eol;
        self.file_send_panel.error = None;
        cx.notify();
    }

    pub fn browse_file_to_send(&mut self, cx: &mut Context<Self>) {
        crate::path_pick::browse_path(
            cx,
            true,
            false,
            "Choose a file to send raw over serial",
            |this, path, cx| {
                this.file_send_panel.selected_path = Some(path);
                this.file_send_panel.error = None;
                cx.notify();
            },
            |this, problem, cx| {
                this.file_send_panel.error = Some(problem);
                cx.notify();
            },
        );
    }

    pub fn start_paced_file_send(&mut self, cx: &mut Context<Self>) {
        if self.observe_blocks_serial_control(cx) {
            return;
        }
        if self.ended.is_some() {
            self.file_send_panel.error = Some("Serial session has ended.".into());
            cx.notify();
            return;
        }
        if self.active_file_send.is_some() {
            self.file_send_panel.error = Some("A raw file send is already running.".into());
            cx.notify();
            return;
        }
        let Some(path) = self.file_send_panel.selected_path.clone() else {
            self.file_send_panel.error = Some("Choose a file first.".into());
            cx.notify();
            return;
        };
        let cfg = match self.file_send_panel.build_config(cx) {
            Ok(c) => c,
            Err(e) => {
                self.file_send_panel.error = Some(e);
                cx.notify();
                return;
            }
        };
        let Some(b) = self.byte(cx) else {
            self.file_send_panel.error = Some("Serial port is not open.".into());
            cx.notify();
            return;
        };
        let Some(s) = b.downcast_ref::<nekoterm_core::serial::SerialSession>() else {
            return;
        };
        if s.link() != nekoterm_core::serial::Link::Up {
            self.file_send_panel.error =
                Some("Cannot send while the serial port is disconnected.".into());
            cx.notify();
            return;
        }
        let display_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(crate::inband_ui::sanitize_filename)
            .unwrap_or_else(|| crate::inband_ui::sanitize_path_display(&path));
        match s.send_file_paced(path, cfg) {
            Ok((handle, mut rx)) => {
                self.file_send_panel.open = false;
                self.file_send_panel.error = None;
                let task = cx.spawn(async move |this, cx| {
                    use nekoterm_core::serial::PacedSendEvent;
                    while let Some(ev) = rx.recv().await {
                        let keep = this
                            .update(cx, |this, cx| match ev {
                                PacedSendEvent::Progress {
                                    bytes_sent,
                                    total_bytes,
                                    rate_bps,
                                } => {
                                    if let Some(a) = this.active_file_send.as_mut() {
                                        a.bytes_sent = bytes_sent;
                                        a.total_bytes = Some(total_bytes);
                                        a.rate_bps = rate_bps;
                                    }
                                    this.poll_serial_telemetry(cx);
                                    cx.notify();
                                    true
                                }
                                PacedSendEvent::Finished { bytes_sent } => {
                                    this.active_file_send = None;
                                    this.poll_serial_telemetry(cx);
                                    this.note(
                                        format!(
                                            "Sent {} raw over serial.",
                                            crate::inband_ui::format_bytes(bytes_sent)
                                        ),
                                        false,
                                        cx,
                                    );
                                    cx.notify();
                                    false
                                }
                                PacedSendEvent::Cancelled { bytes_sent } => {
                                    this.active_file_send = None;
                                    this.poll_serial_telemetry(cx);
                                    this.note(
                                        format!(
                                            "Raw file send cancelled after {}.",
                                            crate::inband_ui::format_bytes(bytes_sent)
                                        ),
                                        false,
                                        cx,
                                    );
                                    cx.notify();
                                    false
                                }
                                PacedSendEvent::Failed { error, .. } => {
                                    this.active_file_send = None;
                                    this.poll_serial_telemetry(cx);
                                    this.say(error, cx);
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if !keep {
                            break;
                        }
                    }
                });
                self.active_file_send = Some(super::file_send_ui::ActiveFileSend {
                    display_name,
                    bytes_sent: 0,
                    total_bytes: None,
                    rate_bps: 0.0,
                    handle,
                    _task: task,
                });
                cx.emit(StreamEvent::WantsFocus);
                cx.notify();
            }
            Err(e) => {
                self.file_send_panel.error = Some(format!("Could not start file send: {e}"));
                cx.notify();
            }
        }
    }

    pub fn cancel_paced_file_send(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = self.active_file_send.take() {
            active.cancel();
            self.note("Raw file send cancelled.".into(), false, cx);
            cx.notify();
        }
    }

    // ------------------------------------------------------------ drawing

    /// The session is down (ended, or never started): the disconnect banner is showing and its
    /// letters are live. Derived from `ended`, never a flag of its own.
    fn down(&self) -> bool {
        self.ended.is_some()
    }

    /// The edit form is open: only while down, so a new attempt can never leave a form behind.
    fn edit_open(&self) -> bool {
        self.down_state.edit_open(self.down())
    }

    /// An open form holds the keyboard like a prompt does.
    pub fn has_prompt(&self) -> bool {
        self.edit_open()
    }

    fn transport(&self) -> Transport {
        match self.plan.kind() {
            StreamKind::Telnet => Transport::Telnet,
            StreamKind::Serial => Transport::Serial,
        }
    }

    fn reason(&self, cx: &App) -> Option<Reason> {
        let end = self.ended.as_ref()?;
        Some(Reason::from_end(
            self.transport(),
            end,
            self.live_status(cx).was_connected(),
        ))
    }

    fn form_kind(&self) -> FormKind {
        match &self.plan.target {
            StreamTarget::Serial(_) => FormKind::Serial,
            StreamTarget::Telnet { session, .. } => FormKind::Telnet {
                has_user: session.login.is_some(),
            },
        }
    }

    /// Feed a key to the quiet rule (every key while down, held ones too). True when it counts as a
    /// deliberate press; a too-soon one raises the note.
    fn press_gate(&mut self, cx: &mut Context<Self>) -> bool {
        self.down_state.press_gate(self.down(), cx)
    }

    /// Repaint once after `d` (a note or a wait that runs out).
    fn repaint_after(&self, d: Duration, cx: &mut Context<Self>) {
        crate::session_down::repaint_after(d, cx);
    }

    /// The root put a question to the user before it would reconnect (the bookmark changed since the tab
    /// opened): the dialog is modal, so the wait ends here and a cancelled question gives the banner back
    /// at once instead of after [`disconnect::RECONNECT_WAIT`].
    pub fn reconnect_question_open(&mut self, cx: &mut Context<Self>) {
        self.down_state.asked = None;
        if self.auto_reconnect.is_attempting() || self.auto_reconnect.is_counting_down() {
            self.auto_reconnect.cancel();
            self._auto_reconnect_task = None;
        }
        cx.notify();
    }

    /// The banner letters are inert while a reconnect asked of the root has not started.
    fn reconnecting(&self) -> bool {
        self.down_state.reconnecting(Instant::now())
    }

    /// Reconnect (R, Enter, the button): an edited tab retries what was edited; any other asks the
    /// root, which reloads the bookmark. Both wait out the retry back-off.
    fn ask_reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_retry() {
            return;
        }
        self.on_manual_reconnect(cx);
        self.trigger_reconnect(false, window, cx);
    }

    fn trigger_reconnect(&mut self, auto: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.down_state.answer_banner(self.down());
        if self.down_state.edited() {
            self.start(StartKind::RestartSame, window, cx);
            return;
        }
        self.down_state.ask(Instant::now());
        cx.emit(StreamEvent::ReconnectRequested { auto });
        self.repaint_after(disconnect::RECONNECT_WAIT, cx);
        cx.notify();
    }

    /// `key`: the letter that asked for it (the form takes its echo back out), `None` for a click.
    fn run_action(
        &mut self,
        a: Action,
        key: Option<char>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !disconnect::letters_active(self.down(), self.edit_open(), self.reconnecting()) {
            return;
        }
        match a {
            Action::Reconnect => self.ask_reconnect(window, cx),
            Action::Edit => self.open_edit(key.unwrap_or('e'), window, cx),
            Action::Close => {
                self.auto_reconnect.cancel();
                self._auto_reconnect_task = None;
                self.down_state.answer_banner(self.down());
                cx.emit(StreamEvent::Close)
            }
        }
    }

    fn open_edit(&mut self, opener: char, window: &mut Window, cx: &mut Context<Self>) {
        if !self.down() {
            return;
        }
        self.auto_reconnect.cancel();
        self._auto_reconnect_task = None;
        self.down_state.banner_aside = false;
        let kind = self.form_kind();
        let initial: Vec<String> = match &self.plan.target {
            StreamTarget::Telnet { session: t, .. } => vec![
                t.host.clone(),
                t.port.to_string(),
                t.login_user().to_string(),
            ],
            StreamTarget::Serial(s) => vec![s.port.clone()],
        };
        self.down_state.edit = Some(EditForm::open(
            kind,
            &initial,
            opener,
            |this: &mut StreamView, ev, window, cx| this.on_edit_event(ev, window, cx),
            window,
            cx,
        ));
        cx.emit(StreamEvent::WantsFocus);
        cx.notify();
    }

    fn on_edit_event(&mut self, ev: &FieldEvent, window: &mut Window, cx: &mut Context<Self>) {
        match self.down_state.handle_edit_event(self.down(), ev, cx) {
            EditAction::Submit => self.submit_edit(window, cx),
            EditAction::Cancel => self.close_edit(cx),
            EditAction::None => {}
        }
    }

    fn close_edit(&mut self, cx: &mut Context<Self>) {
        if self.down_state.close_edit(self.down()) {
            cx.emit(StreamEvent::WantsFocus);
            cx.notify();
        }
    }

    fn submit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.down_state.validate_edit(self.down(), cx) {
            Some(Ok(t)) => self.retry_edited(t, window, cx),
            Some(Err(_)) => cx.notify(),
            None => {}
        }
    }

    /// Connect again to an edited target, in this same tab. A one-off: the bookmark is not changed,
    /// and the saved login password (bound to the old destination) is dropped, not sent to the new one.
    fn retry_edited(&mut self, t: disconnect::Target, window: &mut Window, cx: &mut Context<Self>) {
        if !self.down() {
            return;
        }
        self._auto_reconnect_task = None;
        self.down_state.answer_banner(self.down());
        self.plan.release_password();
        self.plan.set_password(None);
        self.plan.external = Default::default();
        match &mut self.plan.target {
            StreamTarget::Telnet { session: tel, .. } => {
                tel.host = t.host;
                tel.port = t.port;
                if let Some(l) = tel.login.as_mut() {
                    l.username = t.user;
                }
            }
            StreamTarget::Serial(s) => {
                if s.port != t.host {
                    // Another port: what was toggled on the old port's bar does not follow.
                    self.serial_overrides = plan::SerialOverrides::default();
                }
                s.port = t.host;
            }
        }
        let host = self.plan.host();
        self.plan.label = host.clone();
        cx.emit(StreamEvent::TitleChanged);
        // The log of this attempt describes the edited target.
        if let Some(l) = self.settings.log.as_mut() {
            l.host = host;
            l.title = self.plan.label.clone();
        }
        self.start(StartKind::Edited, window, cx);
    }

    /// Test hook: the session ended (the connection was lost).
    #[cfg(all(test, not(windows)))]
    pub(crate) fn end_for_test(&mut self) {
        self.ended = Some(SessionEnd::Lost("test".into()));
    }

    /// Test hook: retarget this tab as "Edit and retry" does (marks the tab down first).
    #[cfg(all(test, not(windows)))]
    pub(crate) fn edit_target_for_test(
        &mut self,
        host: &str,
        port: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ended.is_none() {
            self.ended = Some(SessionEnd::Lost("test".into()));
        }
        let t = disconnect::Target {
            host: host.into(),
            port,
            user: String::new(),
        };
        self.retry_edited(t, window, cx);
    }

    fn on_banner_click(&mut self, c: Click, window: &mut Window, cx: &mut Context<Self>) {
        match c {
            Click::Act(a) => self.run_action(a, None, window, cx),
            Click::CancelAutoReconnect => self.cancel_auto_reconnect(cx),
            Click::Submit => self.submit_edit(window, cx),
            Click::Back => self.close_edit(cx),
            Click::ToggleDetails => {
                self.down_state.details_open = !self.down_state.details_open;
                cx.notify();
            }
            // Only an RDP pane offers a certificate review.
            Click::TrustCertificate | Click::CloseReview | Click::PlainSsh => {}
        }
    }

    fn banner(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.banner_shown();
        let reason = self.reason(cx)?;
        let theme = self.theme.clone();
        let (family, size) = (self.settings.font.family.clone(), self.settings.font_size);
        Some(self.with_banner(reason, |m| {
            crate::banner::down_banner(
                &theme,
                family,
                size,
                m,
                cx,
                |this: &mut StreamView, c, window, cx| this.on_banner_click(c, window, cx),
            )
        }))
    }

    /// Bring a banner set aside with "not now" back.
    fn bring_banner_back(&mut self, cx: &mut Context<Self>) {
        self.down_state
            .bring_banner_back(self.down(), Instant::now());
        cx.emit(StreamEvent::ClaimKeyboard);
        cx.notify();
    }

    /// The banner comes up now (in the pane or the window): the quiet rule counts from here.
    fn banner_shown(&mut self) {
        self.down_state.banner_shown(self.down(), Instant::now());
    }

    /// The banner's question id while the session is down (one per down period).
    fn banner_id(&self) -> Option<QuestionId> {
        self.down_state.banner_id(self.down())
    }

    /// The banner as a question (`pane_question`): it fits when the pane below the bar is big
    /// enough for it.
    pub fn question(&self, cx: &App) -> Option<Question> {
        let id = self.banner_id()?;
        let reason = self.reason(cx)?;
        let shape = self.with_banner(reason, |m| crate::banner::down_banner_shape(&m));
        // The edit form is always a window: a banner holds no text field.
        let kind = if self.edit_open() {
            Kind::EditRetry
        } else {
            Kind::Disconnected
        };
        let fits = kind != Kind::EditRetry
            && self.pane_size.is_none_or(|s| {
                crate::pane_question::fits(
                    &shape,
                    self.settings.font_size,
                    f32::from(s.width),
                    f32::from(s.height) - BAR_HEIGHT,
                )
            });
        Some(Question {
            id,
            kind,
            fits,
            set_aside: self.down_state.banner_aside && !self.edit_open(),
        })
    }

    /// The handle the window's dialog tracks.
    pub fn dialog_focus(&self) -> FocusHandle {
        self.dialog_focus.clone()
    }

    /// Where the keyboard goes while the banner is in the window: the edit form, else the dialog.
    pub fn question_focus(&self, cx: &App) -> FocusHandle {
        self.down_state
            .banner_question_focus(self.down(), &self.dialog_focus, cx)
    }

    /// Every handle of the banner in the window.
    pub fn question_handles(&self, cx: &App) -> Vec<FocusHandle> {
        self.down_state
            .banner_question_handles(self.down(), &self.dialog_focus, cx)
    }

    /// The last banner the user acted on.
    pub fn answered(&self) -> Option<QuestionId> {
        self.down_state.answered
    }

    /// The dialog's body for banner `id`, or None when that banner is not up any more.
    pub fn window_body(&mut self, id: QuestionId, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.banner_id() != Some(id) {
            return None;
        }
        self.banner_shown();
        let reason = self.reason(cx)?;
        let theme = self.theme.clone();
        let (family, size) = (self.settings.font.family.clone(), self.settings.font_size);
        Some(self.with_banner(reason, |m| {
            crate::banner::window_banner_body(
                id,
                &theme,
                family,
                size,
                m,
                cx,
                StreamView::banner_id,
                StreamView::on_banner_click,
            )
        }))
    }

    /// A key in the window's dialog for banner `id`: Esc goes back from the form, else sets the
    /// banner aside; the letters and Enter act as in the pane; nothing reaches the terminal.
    pub fn window_key(
        &mut self,
        id: QuestionId,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.down_state.handle_banner_window_key(
            id,
            self.down(),
            false,
            self.auto_reconnect.is_counting_down(),
            ev,
            cx,
        ) {
            BannerWindowKey::CloseEdit => self.close_edit(cx),
            BannerWindowKey::CancelAutoReconnect => self.cancel_auto_reconnect(cx),
            BannerWindowKey::SetAside => {
                cx.emit(StreamEvent::WantsFocus);
                cx.notify();
            }
            BannerWindowKey::RunAction(a, key) => self.run_action(a, key, window, cx),
            BannerWindowKey::EnterReconnect => self.ask_reconnect(window, cx),
            BannerWindowKey::CloseReview
            | BannerWindowKey::PassToField
            | BannerWindowKey::Swallow => {}
        }
    }

    /// What the banner shows, handed to `f` (the drawing or the fit rule).
    fn with_banner<R>(&self, reason: Reason, f: impl FnOnce(DownBanner<'_>) -> R) -> R {
        let shown = reason.shown();
        let wait = self
            .down_state
            .retry_at()
            .map(|r| r.saturating_duration_since(Instant::now()))
            .filter(|d| !d.is_zero())
            .map(|d| d.as_secs() + 1);
        let mut notes = Vec::new();
        let mut more = Vec::new();
        if self.down_state.failures() >= 2 {
            more.push(format!(
                "Failed {} times in a row.",
                self.down_state.failures()
            ));
        }
        if self.resends_password {
            more.push("Reconnecting sends the saved password again.".into());
        }
        if self
            .down_state
            .gate
            .as_ref()
            .is_some_and(|g| g.note_visible(Instant::now()))
        {
            notes.push(disconnect::TOO_SOON.to_string());
        }
        if let Some(msg) = self.auto_reconnect.stopped_message() {
            more.push(msg.to_string());
        }
        let reconnect_to = match &self.plan.target {
            StreamTarget::Telnet { session: t, .. } => disconnect::target_label(&t.host, t.port),
            StreamTarget::Serial(s) => disconnect::target_label(&s.port, 0),
        };
        let form = self.down_state.edit.as_ref().filter(|_| self.edit_open());
        let hint = disconnect::form_hint(self.plan.bookmark_id.is_some(), self.plan.private);
        f(DownBanner {
            shown: &shown,
            notes,
            more,
            reconnect_to,
            pending: self.reconnecting(),
            wait,
            auto_reconnect: self.auto_reconnect.countdown(Instant::now()),
            form,
            hint,
            cert: None,
            review_open: false,
            open_pins: false,
            details_open: self.down_state.details_open,
            try_again: false,
            plain_ssh: false,
        })
    }

    /// The compact mark in place of a banner the pane is too small for.
    fn question_mark(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let kind = if self.edit_open() {
            Kind::EditRetry
        } else {
            Kind::Disconnected
        };
        crate::banner::question_mark(kind, pal, cx, |this, _w, cx| {
            if this.down_state.banner_aside {
                this.bring_banner_back(cx);
            } else {
                cx.emit(StreamEvent::ClaimKeyboard);
            }
        })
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
        self.bar_button_padded(id, label, on, 7.0, pal, cx, f)
    }

    fn bar_button_compact(
        &self,
        id: &'static str,
        label: String,
        on: bool,
        pal: &Palette,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        self.bar_button_padded(id, label, on, 5.0, pal, cx, f)
    }

    #[allow(clippy::too_many_arguments)]
    fn bar_button_padded(
        &self,
        id: &'static str,
        label: String,
        on: bool,
        pad_x: f32,
        pal: &Palette,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let p = *pal;
        div()
            .id(id)
            .flex_none()
            .px(px(pad_x))
            .h(px(BAR_HEIGHT - 6.0))
            .flex_items_center()
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(if on { p.accent } else { p.border }))
            .bg(hsla(if on { p.accent } else { p.raised }))
            .text_color(hsla(if on { p.accent_text } else { p.text }))
            .text_size(px(T_SMALL))
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(if on { p.accent } else { p.hover })))
            // A click on the bar must not take the keyboard from the terminal.
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _e, _w, cx| f(this, cx)))
            .child(label)
            .into_any_element()
    }

    fn bar(&self, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let serial = self.plan.kind() == StreamKind::Serial;
        let live = self.ended.is_none();
        let st = self.live_status(cx);
        let (dtr, rts, baud) = self.serial_lines(cx);
        // A line changed on this bar differs from the bookmark; a reconnect keeps it (audit 5 F3).
        let changed = self.serial_changed_marks();
        let (dot, text) = match &self.ended {
            Some(_) if st.was_connected() => (pal.warn, "Disconnected".to_string()),
            Some(_) => (pal.danger, "Not connected".to_string()),
            None if st.is_link_down() => (pal.warn, status_text(&st, serial)),
            None if st.is_connected() => (pal.ok, status_text(&st, serial)),
            None => (pal.text_dim, status_text(&st, serial)),
        };
        let mut left = div()
            .hbox_center()
            .gap(px(6.0))
            .flex_1()
            .min_w_0()
            .overflow_hidden();
        left = left
            .child(div().flex_none().text_color(hsla(dot)).child("\u{25cf}"))
            .child(div().flex_none().text_color(hsla(pal.text)).child(text));
        // Place TX/RX counters before the truncatable target path so counters stay visible at
        // narrow widths (e.g. 1000px window with sidebar + notices/logging).
        if serial && live {
            let p = *pal;
            left = left.child(
                div()
                    .id("bar-counters")
                    .flex_none()
                    .px(px(5.0))
                    .h(px(BAR_HEIGHT - 6.0))
                    .flex_items_center()
                    .rounded(px(R_CONTROL))
                    .bg(hsla(p.raised))
                    .border_1()
                    .border_color(hsla(p.border))
                    .text_color(hsla(p.text_dim))
                    .text_size(px(T_SMALL))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                    .tooltip(crate::ui::tooltip::tooltip(self.counters.tooltip(), p))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _e, _w, cx| this.reset_counters(cx)))
                    .child(self.counters.pill_label()),
            );
        }
        left = left.child(crate::ui::tooltip::with_tooltip(
            div()
                .id("bar-target")
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(hsla(pal.text_dim))
                .child(middle_ellipsis(
                    &crate::ui::display::title_text(&self.plan.target(), ""),
                    28,
                )),
            crate::ui::display::title_text(&self.plan.target(), ""),
            *pal,
        ));
        let mut right = div().hbox_center().gap(px(6.0)).flex_none();
        let logging = self
            .term
            .as_ref()
            .map(|t| t.read(cx).log_status())
            .filter(|_| live);
        if let Some(st) = logging
            && let Some(badge) = st.badge()
        {
            let name = st.file_name().unwrap_or_default();
            right = right.child(
                div()
                    .flex_none()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(pal.danger))
                    .child(format!(
                        "{badge} {}",
                        crate::ui::display::title_text(&name, "log")
                    )),
            );
        }
        if !self.history.is_empty() {
            right = right.child(self.bar_button(
                "bar-notices",
                format!("Notices ({})", self.history.len()),
                self.popover == Some(Popover::Notices),
                pal,
                cx,
                |t, cx| t.toggle_notice_history(cx),
            ));
        }
        if serial && live {
            // Keep DTR, RTS, BREAK, and `<n> baud ▾` as the exact 4 rightmost elements (same widths,
            // padding, and order) so `scripts/e2e-serial.sh` coordinates remain unchanged.
            right = right
                .child(self.bar_button_compact(
                    "bar-hex",
                    "Hex".into(),
                    self.hex.mode.is_hex_visible(),
                    pal,
                    cx,
                    |t, cx| t.toggle_hex_view(cx),
                ))
                .child(self.bar_button_compact(
                    "bar-timestamps",
                    self.timestamp_mode.label().into(),
                    self.timestamp_mode != crate::terminal::TimestampMode::Off,
                    pal,
                    cx,
                    |t, cx| t.toggle_timestamps(cx),
                ))
                .child(self.bar_button_compact(
                    "bar-send-hex",
                    "Send hex".into(),
                    self.send_panel.open,
                    pal,
                    cx,
                    |t, cx| t.toggle_send_hex(cx),
                ))
                .child(self.bar_button_compact(
                    "bar-send-file",
                    "Send raw...".into(),
                    self.file_send_panel.open || self.active_file_send.is_some(),
                    pal,
                    cx,
                    |t, cx| t.toggle_send_file(cx),
                ))
                .child(self.bar_button(
                    "bar-dtr",
                    format!("DTR {}{}", if dtr { "on" } else { "off" }, changed.0),
                    dtr,
                    pal,
                    cx,
                    |t, cx| t.toggle_dtr(cx),
                ))
                .child(self.bar_button(
                    "bar-rts",
                    format!("RTS {}{}", if rts { "on" } else { "off" }, changed.1),
                    rts,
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
                    format!("{baud} baud{} \u{25be}", changed.2),
                    self.popover == Some(Popover::Baud),
                    pal,
                    cx,
                    |t, cx| t.toggle_baud_menu(cx),
                ));
        } else if !serial {
            right = right.child(self.bar_button(
                "bar-details",
                "Details".into(),
                self.popover == Some(Popover::Details),
                pal,
                cx,
                |t, cx| t.toggle_details(cx),
            ));
        }
        div()
            .id("stream-bar")
            .hbox_center()
            .justify_between()
            .gap(px(8.0))
            .flex_none()
            .w_full()
            .h(px(BAR_HEIGHT))
            .px(px(8.0))
            .bg(hsla(pal.panel))
            .border_b_1()
            .border_color(hsla(pal.border))
            .text_size(px(T_SMALL))
            .child(left)
            .child(right)
            .into_any_element()
    }

    fn popover(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let which = self.popover?;
        let baud_now = self.serial_lines(cx).2;
        let mut col = div()
            .id("stream-popover")
            .absolute()
            .top(px(BAR_HEIGHT + 2.0))
            .right(px(8.0))
            .vbox()
            .gap(px(2.0))
            .p(px(8.0))
            .min_w(px(220.0))
            .float_frame(pal, R_CARD)
            .text_size(px(T_SMALL))
            .text_color(hsla(pal.text))
            .occlude();
        match which {
            Popover::Baud => {
                for b in BAUDS {
                    let cur = b == baud_now;
                    col = col.child(
                        div()
                            .id(("baud", b as usize))
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(R_CONTROL))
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
            Popover::Notices => {
                col = col.child(
                    div()
                        .text_color(hsla(pal.accent_fg))
                        .child("Messages from NekoTerm in this tab"),
                );
                if self.history.is_empty() {
                    col = col.child(div().text_color(hsla(pal.text_dim)).child("None."));
                }
                for n in self.history.iter().rev().take(20) {
                    col = col.child(div().max_w(px(460.0)).child(n.clone()));
                }
                if self.history.len() > 20 {
                    col = col.child(div().text_color(hsla(pal.text_dim)).child(format!(
                        "{} older messages not shown.",
                        self.history.len() - 20
                    )));
                }
            }
            Popover::Details => {
                let row = |k: &str, v: String| {
                    div()
                        .hbox()
                        .gap(px(10.0))
                        .justify_between()
                        .child(div().text_color(hsla(pal.text_dim)).child(k.to_string()))
                        .child(div().child(v))
                };
                let yes = |b: bool| if b { "yes" } else { "no" }.to_string();
                col = col.child(
                    div()
                        .text_color(hsla(pal.accent_fg))
                        .child("Telnet session"),
                );
                let st = self.live_status(cx);
                match &st.negotiated {
                    Some(n) => {
                        col = col
                            .child(row(
                                "Echo",
                                if n.remote_echo {
                                    "by the server"
                                } else {
                                    "local: NekoTerm shows what you type"
                                }
                                .to_string(),
                            ))
                            .child(row("Binary, receiving", yes(n.binary_rx)))
                            .child(row("Binary, sending", yes(n.binary_tx)))
                            .child(row("Window size (NAWS)", yes(n.naws)))
                            .child(row(
                                "Terminal type",
                                match (self.plan.telnet(), n.ttype) {
                                    (Some(t), true) => format!("asked for, sent: {}", t.term),
                                    _ => "not asked for by the server".to_string(),
                                },
                            ))
                            .child(row("Suppress go-ahead", yes(n.sga)));
                        if n.negotiation_dropped > 0 || n.negotiation_timeouts > 0 {
                            col = col.child(row(
                                "Ignored / timed out",
                                format!("{} / {}", n.negotiation_dropped, n.negotiation_timeouts),
                            ));
                        }
                    }
                    None => {
                        col = col
                            .child(
                                div()
                                    .text_color(hsla(pal.text_dim))
                                    .child("Nothing negotiated yet."),
                            )
                            .child(row("Echo", "local until the server takes over".to_string()))
                    }
                }
                if let Some(l) = st.login {
                    col = col.child(row("Automatic login", login_text(l).to_string()));
                }
            }
        }
        Some(col.into_any_element())
    }

    fn notice_bar(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        crate::banner::notice_stack(
            self.notices
                .iter()
                .map(String::as_str)
                .enumerate()
                .rev()
                .take(4),
            crate::banner::NoticeAnchor::TopLeft(BAR_HEIGHT),
            Some("NekoTerm"),
            "notice",
            "notice-x",
            pal,
            cx,
            |this: &mut StreamView, i, cx| {
                if i < this.notices.len() {
                    this.notices.remove(i);
                }
                cx.notify();
            },
        )
    }
}

impl crate::reconnect::AutoReconnectHost for StreamView {
    fn auto_reconnect(&self) -> &crate::reconnect::AutoReconnect {
        &self.auto_reconnect
    }

    fn take_auto_reconnect_due(&mut self, generation: u64, now: Instant) -> bool {
        self.auto_reconnect.take_due(generation, now)
    }

    fn clear_auto_reconnect_task(&mut self) {
        self._auto_reconnect_task = None;
    }

    fn cancel_auto_reconnect(&mut self, cx: &mut Context<Self>) {
        StreamView::cancel_auto_reconnect(self, cx);
    }

    fn bound_window(&self) -> Option<gpui::WindowId> {
        self.bound_window
    }

    fn auto_reconnect_can_tick(&self) -> bool {
        self.down() && !self.edit_open()
    }

    fn auto_reconnect_can_fire(&self) -> bool {
        self.down() && !self.edit_open() && !self.reconnecting() && self.may_retry()
    }

    fn trigger_auto_reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_reconnect(true, window, cx);
    }

    fn trigger_auto_reconnect_headless(&mut self, cx: &mut Context<Self>) {
        self.down_state.answer_banner(self.down());
        self.down_state.ask(Instant::now());
        cx.emit(StreamEvent::ReconnectRequested { auto: true });
        self.repaint_after(disconnect::RECONNECT_WAIT, cx);
        cx.notify();
    }
}

impl Render for StreamView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.bound_window != Some(window.window_handle().window_id()) {
            self.rebind_window_subs(window, cx);
        }
        if self.send_panel.focus_payload_next {
            self.send_panel.focus_payload_next = false;
            if self.send_panel.open && crate::ui::focus::terminal_accepts_input(window, cx) {
                let h = self.send_panel.payload_field.read(cx).focus_handle(cx);
                window.focus(&h);
            }
        }
        if self.send_panel.focus_name_next {
            self.send_panel.focus_name_next = false;
            if self.send_panel.open
                && self.send_panel.save_form_open
                && crate::ui::focus::terminal_accepts_input(window, cx)
            {
                let h = self.send_panel.name_field.read(cx).focus_handle(cx);
                window.focus(&h);
            }
        }
        if self.file_send_panel.focus_first_next {
            self.file_send_panel.focus_first_next = false;
            if self.file_send_panel.open && crate::ui::focus::terminal_accepts_input(window, cx) {
                let h = self
                    .file_send_panel
                    .inter_byte_field
                    .read(cx)
                    .focus_handle(cx);
                window.focus(&h);
            }
        }
        let pal = palette::current(cx);
        let t = self.theme.clone();
        let bgc = nekoterm_store::Color::new(t.background.r, t.background.g, t.background.b);
        let is_serial = self.plan.kind() == StreamKind::Serial;
        let live = self.ended.is_none();
        let mut root = div()
            .id("stream-view")
            .relative()
            .size_full()
            .vbox()
            .bg(self.settings.host_fill(hsla(bgc), self.term.is_some()))
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key));
        root = root.child(self.bar(&pal, cx));
        let mut body = div().flex_1().min_h_0().w_full().vbox();
        if let Some(term) = &self.term
            && (!is_serial || self.hex.mode.is_terminal_visible())
        {
            body = body.child(div().flex_1().min_h_0().w_full().child(term.clone()));
        }
        if is_serial && self.hex.mode.is_hex_visible() {
            let tap = self.serial_tap(cx);
            let hex_el = super::hex_view::render_hex_panel(
                &self.hex,
                tap,
                self.settings.font.family.clone(),
                &pal,
                cx,
            );
            if self.hex.mode == super::pro::SerialViewMode::Split {
                body = body.child(
                    div()
                        .flex_none()
                        .h(gpui::relative(0.42))
                        .min_h(px(110.0))
                        .w_full()
                        .child(hex_el),
                );
            } else {
                body = body.child(div().flex_1().min_h_0().w_full().child(hex_el));
            }
        }
        if let Some(w) = &self.ext_wait {
            body = body.child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .text_color(hsla(pal.text_dim))
                    .child(format!("Waiting for {}...", w.manager))
                    .child(
                        crate::ui::widgets::Btn::secondary("stream-lookup-cancel", "Cancel", &pal)
                            .on(cx.listener(|this, _, _, cx| this.cancel_lookup(cx))),
                    ),
            );
        }
        root = root.child(body);
        if is_serial && live {
            if let Some(active) = &self.active_file_send {
                root = root.child(super::file_send_ui::render_file_send_progress(
                    active, &pal, cx,
                ));
            }
            if self.file_send_panel.open {
                let can_start = !self.observe
                    && self.active_file_send.is_none()
                    && !self.live_status(cx).is_link_down();
                root = root.child(super::file_send_ui::render_file_send_panel(
                    &self.file_send_panel,
                    can_start,
                    &pal,
                    cx,
                ));
            }
            if self.send_panel.open {
                let can_send = !self.observe && !self.live_status(cx).is_link_down();
                root = root.child(super::send_panel::render_send_panel(
                    &self.send_panel,
                    self.plan.private,
                    self.bookmark_id().is_some(),
                    can_send,
                    &pal,
                    cx,
                ));
            }
        }
        // A banner this pane is too small for is shown in the window (the root draws it when the
        // pane is the focused one) and the pane keeps a compact mark in its place.
        if self.question(cx).is_some_and(|q| !q.fits) {
            self.banner_shown();
            root = root.child(self.question_mark(&pal, cx));
        } else if let Some(b) = self.banner(cx) {
            root = root.child(b);
        }
        if let Some(n) = self.notice_bar(&pal, cx) {
            root = root.child(n);
        }
        // Last, so a popover opened from the bar is never covered by a notice.
        if let Some(p) = self.popover(&pal, cx) {
            root = root.child(p);
        }
        root
    }
}

impl Drop for StreamView {
    fn drop(&mut self) {
        self._auto_reconnect_task = None;
        self._counter_decay_task = None;
        self._counter_flush_task = None;
        self._tx_poll_task = None;
        self._hex_flush_task = None;
        if let Some(active) = self.active_file_send.take() {
            active.cancel();
        }
        self.auto_reconnect.cancel();
        self.plan.release_password();
    }
}

fn stream_target_changed(prev: &StreamPlan, prev_edited: bool, next: &StreamPlan) -> bool {
    if prev_edited || prev.private != next.private {
        return true;
    }
    match (&prev.target, &next.target) {
        (StreamTarget::Telnet { session: a, .. }, StreamTarget::Telnet { session: b, .. }) => {
            a.host != b.host || a.port != b.port || a.login_user() != b.login_user()
        }
        (StreamTarget::Serial(a), StreamTarget::Serial(b)) => a.port != b.port,
        _ => true,
    }
}

/// A tab's own message as a toast: "tab: message".
fn toast_text(tab: &str, message: &str) -> String {
    format!("{tab}: {message}")
}

/// A serial bookmark whose settings (baud, DTR, RTS, anything) differ from the plan the tab ran:
/// what was changed on the bar no longer applies.
fn serial_bookmark_changed(prev: &StreamPlan, next: &StreamPlan) -> bool {
    match (prev.serial(), next.serial()) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_message_as_a_toast_names_the_tab() {
        assert_eq!(
            toast_text("router", "Automatic login: timed out."),
            "router: Automatic login: timed out."
        );
    }

    #[test]
    fn an_edited_serial_bookmark_drops_the_bar_changes() {
        let mk = |baud: u32, dtr: Option<bool>| {
            let mut p = test_telnet_plan("x", 23);
            p.target = StreamTarget::Serial(nekoterm_store::model::SerialSession {
                port: "/dev/ttyUSB0".into(),
                baud,
                dtr,
                ..Default::default()
            });
            p
        };
        let a = mk(9600, None);
        assert!(!serial_bookmark_changed(&a, &mk(9600, None)));
        assert!(serial_bookmark_changed(&a, &mk(115_200, None)), "baud");
        assert!(serial_bookmark_changed(&a, &mk(9600, Some(false))), "DTR");
        assert!(!serial_bookmark_changed(&a, &test_telnet_plan("x", 23)));
    }
    #[test]
    fn enter_waits_longer_after_each_failed_attempt() {
        let secs = |n| retry_delay(n).as_millis();
        assert_eq!(secs(0), 400, "a session that ended after it connected");
        assert_eq!(secs(1), 1000);
        assert_eq!(secs(2), 2000);
        assert_eq!(secs(3), 5000);
        assert_eq!(secs(4), 10_000);
        assert_eq!(secs(500), 10_000, "and stays there");
        assert!(retry_delay(0) >= RETRY_MIN);
    }

    #[test]
    fn a_long_name_keeps_both_ends() {
        assert_eq!(middle_ellipsis("/dev/ttyUSB0", 48), "/dev/ttyUSB0");
        let p = "/dev/serial/by-id/usb-FTDI_FT232R_USB_UART_A50285BI-if00-port0";
        let m = middle_ellipsis(p, 30);
        assert_eq!(m.chars().count(), 30, "{m}");
        assert!(
            m.starts_with("/dev/serial/b") && m.ends_with("-if00-port0"),
            "{m}"
        );
        assert!(m.contains('\u{2026}'));
        assert_eq!(middle_ellipsis("abcdef", 6), "abcdef");
        assert_eq!(middle_ellipsis("abcdefg", 6), "abc\u{2026}fg");
        // Wide text is counted in characters, not bytes, and never split inside one.
        assert_eq!(
            middle_ellipsis(
                "\u{30c6}\u{30b9}\u{30c8}\u{30c6}\u{30b9}\u{30c8}\u{30c6}",
                5
            )
            .chars()
            .count(),
            5
        );
    }

    #[test]
    fn the_baud_menu_steps_from_the_rate_in_force() {
        assert_eq!(next_baud(115_200, 1), Some(230_400));
        assert_eq!(next_baud(115_200, -1), Some(57_600));
        assert_eq!(
            next_baud(100_000, 1),
            Some(115_200),
            "a rate typed into the bookmark"
        );
        assert_eq!(next_baud(100_000, -1), Some(57_600));
        assert_eq!(next_baud(921_600, 1), None);
        assert_eq!(next_baud(300, -1), None);
    }

    fn test_telnet_plan(host: &str, port: u16) -> StreamPlan {
        StreamPlan {
            target: StreamTarget::Telnet {
                session: nekoterm_store::model::TelnetSession {
                    host: host.into(),
                    port,
                    ..Default::default()
                },
                password: None,
            },
            label: host.into(),
            bookmark_id: None,
            trust: None,
            log: None,
            terminal: Default::default(),
            notices: Vec::new(),
            private: false,
            external: Default::default(),
        }
    }

    #[test]
    fn stream_target_changed_detects_endpoint_and_edited_changes() {
        let a = test_telnet_plan("one.example", 23);
        let same = test_telnet_plan("one.example", 23);
        assert!(!stream_target_changed(&a, false, &same));
        assert!(stream_target_changed(&a, true, &same));

        let diff_host = test_telnet_plan("two.example", 23);
        assert!(stream_target_changed(&a, false, &diff_host));

        let diff_port = test_telnet_plan("one.example", 2323);
        assert!(stream_target_changed(&a, false, &diff_port));

        let mut diff_priv = same.clone();
        diff_priv.private = true;
        assert!(stream_target_changed(&a, false, &diff_priv));
    }

    #[cfg(not(windows))]
    fn set_auto_reconnect_global(cx: &mut gpui::VisualTestContext, enabled: bool) {
        cx.update(|_, app| {
            let mut s = nekoterm_store::settings::AppSettings::default();
            crate::reconnect::set_enabled(&mut s, enabled);
            app.set_global(crate::app::SettingsGlobal(Arc::new(s)));
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn stream_view_disabling_setting_and_may_retry_block_auto_reconnect(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = StreamView::new(
                test_telnet_plan("one.example", 23),
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                w,
                cx,
            );
            v.term = None;
            v._sub = None;
            v._obs = None;
            v.ended = Some(SessionEnd::Lost("drop".into()));
            v
        });
        set_auto_reconnect_global(cx, true);

        let requested = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let req_c = requested.clone();
        cx.update(|_, app| {
            app.subscribe(&view, move |_, ev: &StreamEvent, _| {
                if matches!(ev, StreamEvent::ReconnectRequested { .. }) {
                    req_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .detach();
        });

        // 1. Respects may_retry(): when retry_at is in the future, fire_auto_reconnect does not fire.
        let gen_id = view.update(cx, |v, _| {
            v.auto_reconnect.on_connected();
            v.down_state
                .set_retry_at_for_test(Some(Instant::now() + Duration::from_secs(30)));
            let (g, _) = v
                .auto_reconnect
                .on_disconnect(
                    Transport::Telnet,
                    &Reason::ConnectionLost("drop".into()),
                    true,
                    false,
                    Instant::now(),
                )
                .expect("arm");
            g
        });
        cx.update(|w, app| {
            view.update(app, |v, cx| {
                crate::reconnect::fire_auto_reconnect(v, gen_id, w, cx)
            });
        });
        assert_eq!(requested.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(view.read_with(cx, |v, _| v.auto_reconnect.is_counting_down()));

        // 2. Disabling ui.auto_reconnect cancels the active countdown cleanly.
        set_auto_reconnect_global(cx, false);
        cx.update(|w, app| {
            view.update(app, |v, cx| {
                crate::reconnect::fire_auto_reconnect(v, gen_id, w, cx)
            });
        });
        assert!(!view.read_with(cx, |v, _| v.auto_reconnect.is_counting_down()));
        assert_eq!(requested.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn stream_view_restart_with_new_destination_resets_ever_connected(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = StreamView::new(
                test_telnet_plan("one.example", 23),
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                w,
                cx,
            );
            v.term = None;
            v._sub = None;
            v._obs = None;
            v.ended = Some(SessionEnd::Lost("drop".into()));
            v
        });
        set_auto_reconnect_global(cx, true);

        view.update(cx, |v, _| v.auto_reconnect.on_connected());
        assert!(view.read_with(cx, |v, _| v.auto_reconnect.ever_connected()));

        cx.update(|w, app| {
            view.update(app, |v, cx| {
                v.restart(test_telnet_plan("two.example", 23), w, cx);
                v.term = None;
                v._sub = None;
                v._obs = None;
                v.on_end(SessionEnd::Lost("drop".into()), cx);
            });
        });

        assert!(!view.read_with(cx, |v, _| v.auto_reconnect.ever_connected()));
        assert!(!view.read_with(cx, |v, _| v.auto_reconnect.is_counting_down()));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn stream_view_edit_and_retry_forgets_the_bookmark(cx: &mut gpui::TestAppContext) {
        let mut plan = test_telnet_plan("one.example", 23);
        plan.bookmark_id = Some("bm-host-a".into());
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = StreamView::new(
                plan,
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                w,
                cx,
            );
            v.term = None;
            v._sub = None;
            v._obs = None;
            v.ended = Some(SessionEnd::Lost("drop".into()));
            v
        });
        assert_eq!(
            view.read_with(cx, |v, _| v.bookmark_id().map(str::to_string)),
            Some("bm-host-a".to_string())
        );
        cx.update(|w, app| {
            view.update(app, |v, cx| v.edit_target_for_test("two.example", 1, w, cx));
        });
        assert!(view.read_with(cx, |v, _| v.is_edited()));
        assert_eq!(
            view.read_with(cx, |v, _| v.bookmark_id().map(str::to_string)),
            None
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn stream_view_clears_carried_grid_on_target_or_privacy_change(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            StreamView::new(
                test_telnet_plan("one.example", 23),
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                w,
                cx,
            )
        });
        let carried = view.read_with(cx, |v, cx| {
            v.term
                .as_ref()
                .expect("term")
                .read(cx)
                .terminal()
                .expect("terminal")
                .term
                .clone()
        });

        // Target change (different host) clears any carried grid instead of passing it to the new host.
        cx.update(|w, app| {
            view.update(app, |v, cx| {
                v.term = None;
                v._sub = None;
                v._obs = None;
                v.ended = Some(SessionEnd::Lost("drop".into()));
                v.kept = Some(carried.clone());
                v.restart(test_telnet_plan("two.example", 23), w, cx);
                assert!(v.kept.is_none());
                assert!(
                    !v.term
                        .as_ref()
                        .expect("new term")
                        .read(cx)
                        .terminal()
                        .expect("terminal")
                        .has_text(),
                    "target change must not carry the previous host's terminal grid"
                );
            });
        });

        // Privacy change clears carried grid too.
        cx.update(|w, app| {
            view.update(app, |v, cx| {
                v.term = None;
                v._sub = None;
                v._obs = None;
                v.ended = Some(SessionEnd::Lost("drop".into()));
                v.kept = Some(carried.clone());
                let mut priv_plan = test_telnet_plan("two.example", 23);
                priv_plan.private = true;
                v.restart(priv_plan, w, cx);
                assert!(v.kept.is_none());
                assert!(
                    !v.term
                        .as_ref()
                        .expect("new term")
                        .read(cx)
                        .terminal()
                        .expect("terminal")
                        .has_text(),
                    "privacy change must not carry the previous terminal grid"
                );
            });
        });

        // Edit and retry clears carried grid too.
        cx.update(|w, app| {
            view.update(app, |v, cx| {
                v.term = None;
                v._sub = None;
                v._obs = None;
                v.ended = Some(SessionEnd::Lost("drop".into()));
                v.kept = Some(carried);
                v.edit_target_for_test("three.example", 23, w, cx);
                assert!(v.kept.is_none());
                assert!(
                    !v.term
                        .as_ref()
                        .expect("new term")
                        .read(cx)
                        .terminal()
                        .expect("terminal")
                        .has_text(),
                    "edit and retry must not carry the previous terminal grid"
                );
            });
        });
    }

    #[cfg(not(windows))]
    fn test_serial_plan(port: &str, private: bool) -> StreamPlan {
        StreamPlan {
            target: StreamTarget::Serial(nekoterm_store::model::SerialSession {
                port: port.into(),
                baud: 115_200,
                ..Default::default()
            }),
            label: port.into(),
            bookmark_id: None,
            trust: None,
            log: None,
            terminal: Default::default(),
            notices: Vec::new(),
            private,
            external: Default::default(),
        }
    }

    /// A telnet view whose password is a reference, about to start.
    #[cfg(not(windows))]
    fn referenced_telnet<'a>(
        cx: &'a mut gpui::TestAppContext,
        fake: &Arc<crate::ext_connect::fakes::Fake>,
        unattended: bool,
    ) -> (gpui::Entity<StreamView>, &'a mut gpui::VisualTestContext) {
        let session = nekoterm_store::Session::Telnet(nekoterm_store::model::TelnetSession {
            host: "127.0.0.1".into(),
            port: 1,
            login: Some(
                serde_json::from_value(serde_json::json!({"username": "u"})).expect("login"),
            ),
            ..Default::default()
        });
        let (services, ready) = crate::ext_connect::fakes::approved(fake, session);
        let crate::connect::flow::Prepared::Stream(mut plan) = ready else {
            panic!("stream");
        };
        plan.external.unattended = unattended;
        cx.update(|app| app.set_global(services));
        cx.add_window_view(|_, cx| {
            StreamView::new_for_test(
                *plan,
                TermSettings::default(),
                Arc::new(Theme::default()),
                cx,
            )
        })
    }

    #[cfg(not(windows))]
    fn lookup_done(view: &gpui::Entity<StreamView>, cx: &mut gpui::VisualTestContext) {
        let end = Instant::now() + Duration::from_secs(10);
        cx.run_until_parked();
        while view.read_with(cx, |v, _| v.ext_wait.is_some()) {
            assert!(Instant::now() < end, "still waiting");
            std::thread::sleep(Duration::from_millis(5));
            cx.run_until_parked();
        }
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn an_unattended_telnet_start_ends_with_the_reason_of_a_failed_lookup(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = Arc::new(crate::ext_connect::fakes::Fake::default());
        let (view, cx) = referenced_telnet(cx, &fake, true);
        cx.update(|w, app| view.update(app, |v, cx| v.start(StartKind::Fresh, w, cx)));
        lookup_done(&view, cx);
        view.read_with(cx, |v, _| {
            assert!(v.term.is_none(), "nothing was dialled");
            assert!(
                matches!(&v.ended, Some(SessionEnd::Failed(why)) if why.contains("could not give")),
                "{:?}",
                v.ended
            );
        });
        assert_eq!(fake.count(), 1);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn a_refused_telnet_login_names_the_manager_only_for_its_own_password(
        cx: &mut gpui::TestAppContext,
    ) {
        for (fake, named) in [
            (Arc::new(crate::ext_connect::fakes::Fake::default()), false),
            (crate::ext_connect::fakes::Fake::giving("x"), true),
        ] {
            let (view, cx) = referenced_telnet(cx, &fake, false);
            cx.update(|w, app| view.update(app, |v, cx| v.start(StartKind::Fresh, w, cx)));
            lookup_done(&view, cx);
            view.update(cx, |v, cx| {
                v.note_login(LoginState::Refused, cx);
                let blames = |n: &String| n.contains("was refused by the server");
                assert_eq!(v.history.iter().any(blames), named, "{:?}", v.history);
                let managers = |n: &String| blames(n) || n.contains("could not give");
                assert!(!v.notices.iter().any(managers), "a toast is enough");
            });
        }
    }

    /// A tab that waits for a lookup: a second reconnect nobody confirmed changes nothing, and
    /// closing the tab stops the lookup.
    #[cfg(not(windows))]
    #[gpui::test]
    fn a_waiting_telnet_tab_ignores_a_second_reconnect_and_closing_stops_the_lookup(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = crate::ext_connect::fakes::Fake::giving("x");
        let (view, cx) = referenced_telnet(cx, &fake, false);
        let cancel = view.update_in(cx, |v, w, cx| {
            v.start(StartKind::Fresh, w, cx);
            let cancel = |v: &StreamView| {
                let wait = v.ext_wait.as_ref().expect("waiting");
                wait._cancel.cancel_handle().expect("cancel")
            };
            let first = cancel(v);
            assert!(!v.is_ended());
            let mut again = test_telnet_plan("127.0.0.1", 1);
            again.external = v.plan.external.clone();
            v.restart(again, w, cx);
            assert!(!first.is_cancelled(), "the running lookup goes on");
            // Confirmed: the old lookup stops and a new one starts.
            v.mark_reconnect();
            let mut again = test_telnet_plan("127.0.0.1", 1);
            again.external = v.plan.external.clone();
            v.restart(again, w, cx);
            assert!(first.is_cancelled());
            let second = cancel(v);
            assert!(!second.is_cancelled());
            second
        });
        drop(view);
        cx.update(|w, app| {
            w.replace_root(app, |_, _| gpui::EmptyView);
        });
        cx.run_until_parked();
        assert!(cancel.is_cancelled(), "closing stops the lookup");
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn cancelling_the_wait_ends_a_telnet_tab_and_nothing_is_dialled(cx: &mut gpui::TestAppContext) {
        let fake = crate::ext_connect::fakes::Fake::giving("x");
        let (view, cx) = referenced_telnet(cx, &fake, false);
        cx.update(|w, app| {
            view.update(app, |v, cx| {
                v.start(StartKind::Fresh, w, cx);
                assert!(v.ext_wait.is_some());
                v.cancel_lookup(cx);
                assert!(v.ext_wait.is_none());
            })
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(v.term.is_none());
            assert!(v.ended.is_some());
            assert!(v.plan.password().is_none());
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn stream_view_hex_split_toggle_and_modes(cx: &mut gpui::TestAppContext) {
        // 1. Serial StreamView cycles Terminal -> Split -> HexOnly -> Terminal cleanly.
        let (serial_view, cx_s) = cx.add_window_view(|w, cx| {
            let mut v = StreamView::new_for_test(
                test_serial_plan("/dev/ttyUSB0", false),
                TermSettings::default(),
                Arc::new(Theme::default()),
                cx,
            );
            v.rebind_window_subs(w, cx);
            v
        });
        assert_eq!(
            serial_view.read_with(cx_s, |v, _| v.hex_view_mode()),
            super::super::pro::SerialViewMode::Terminal
        );
        serial_view.update(cx_s, |v, cx| v.toggle_hex_view(cx));
        assert_eq!(
            serial_view.read_with(cx_s, |v, _| v.hex_view_mode()),
            super::super::pro::SerialViewMode::Split
        );
        cx_s.run_until_parked();
        serial_view.update(cx_s, |v, cx| v.toggle_hex_view(cx));
        assert_eq!(
            serial_view.read_with(cx_s, |v, _| v.hex_view_mode()),
            super::super::pro::SerialViewMode::HexOnly
        );
        cx_s.run_until_parked();
        serial_view.update(cx_s, |v, cx| v.toggle_hex_view(cx));
        assert_eq!(
            serial_view.read_with(cx_s, |v, _| v.hex_view_mode()),
            super::super::pro::SerialViewMode::Terminal
        );

        // 2. Telnet StreamView cleanly ignores hex view toggle.
        let (telnet_view, cx_t) = cx.add_window_view(|w, cx| {
            let mut v = StreamView::new_for_test(
                test_telnet_plan("one.example", 23),
                TermSettings::default(),
                Arc::new(Theme::default()),
                cx,
            );
            v.rebind_window_subs(w, cx);
            v
        });
        telnet_view.update(cx_t, |v, cx| v.toggle_hex_view(cx));
        assert_eq!(
            telnet_view.read_with(cx_t, |v, _| v.hex_view_mode()),
            super::super::pro::SerialViewMode::Terminal
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn stream_view_timestamps_toggle_and_grid_gutter(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            StreamView::new(
                test_serial_plan("/dev/nonexistent-nekoterm-test-port", false),
                TermSettings::default(),
                Arc::new(Theme::default()),
                Some(gpui::size(px(800.0), px(400.0))),
                w,
                cx,
            )
        });
        cx.run_until_parked();
        let cols_off = view.read_with(cx, |v, cx| {
            v.term
                .as_ref()
                .and_then(|t| t.read(cx).layout())
                .map(|l| l.cols)
        });

        view.update(cx, |v, cx| v.toggle_timestamps(cx));
        assert_eq!(
            view.read_with(cx, |v, _| v.timestamp_mode()),
            crate::terminal::TimestampMode::WallClock
        );
        cx.run_until_parked();
        let cols_wall = view.read_with(cx, |v, cx| {
            v.term
                .as_ref()
                .and_then(|t| t.read(cx).layout())
                .map(|l| l.cols)
        });
        if let (Some(off), Some(wall)) = (cols_off, cols_wall) {
            assert!(
                wall < off,
                "timestamp gutter should shrink grid cols: off={off}, wall={wall}"
            );
        }

        view.update(cx, |v, cx| v.toggle_timestamps(cx));
        assert_eq!(
            view.read_with(cx, |v, _| v.timestamp_mode()),
            crate::terminal::TimestampMode::Delta
        );
        view.update(cx, |v, cx| v.toggle_timestamps(cx));
        assert_eq!(
            view.read_with(cx, |v, _| v.timestamp_mode()),
            crate::terminal::TimestampMode::Off
        );
        cx.run_until_parked();
        let cols_restored = view.read_with(cx, |v, cx| {
            v.term
                .as_ref()
                .and_then(|t| t.read(cx).layout())
                .map(|l| l.cols)
        });
        assert_eq!(cols_restored, cols_off);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn stream_view_send_hex_and_macros_respect_observe_and_private(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = StreamView::new_for_test(
                test_serial_plan("/dev/ttyUSB0", true),
                TermSettings::default(),
                Arc::new(Theme::default()),
                cx,
            );
            v.rebind_window_subs(w, cx);
            v
        });

        let base_handles = view.read_with(cx, |v, cx| v.handles(cx).len());
        view.update(cx, |v, cx| v.toggle_send_hex(cx));
        assert!(view.read_with(cx, |v, _| v.send_panel_open()));
        let open_handles = view.read_with(cx, |v, cx| v.handles(cx).len());
        assert!(
            open_handles > base_handles,
            "opening send-hex drawer must register TextField focus handles"
        );

        // Private tab refuses opening the save-macro form, saving a macro, and deleting a macro.
        view.update(cx, |v, cx| v.toggle_save_macro_form(cx));
        assert!(!view.read_with(cx, |v, _| v.send_panel.save_form_open));
        view.update(cx, |v, cx| v.save_current_macro(cx));
        assert!(
            view.read_with(cx, |v, _| v
                .history
                .iter()
                .any(|m| m.contains("Private tab"))),
            "private tab must refuse saving macros with a clear notice"
        );
        let dir = tempfile::tempdir().unwrap();
        let store = nekoterm_store::Store::open_in_dir(dir.path()).unwrap();
        let services = crate::app::Services::new(store);
        let saved_macro = services
            .store()
            .create_serial_macro(&nekoterm_store::SerialMacroInput {
                name: "KeepMe".into(),
                kind: nekoterm_store::SerialMacroKind::Hex,
                payload: "01 03".into(),
                ..Default::default()
            })
            .unwrap();
        cx.update(|_, app| app.set_global(services.clone()));
        view.update(cx, |v, cx| v.delete_saved_macro(&saved_macro.id, cx));
        assert!(
            services.store().get_serial_macro(&saved_macro.id).is_ok(),
            "private tab must never delete saved macros from SQLite"
        );
        assert!(
            view.read_with(cx, |v, _| v
                .history
                .iter()
                .any(|m| m.contains("Cannot remove macros from a Private tab"))),
            "private tab must explain why macro removal was refused"
        );

        // Observe mode blocks Send-Hex and Paced File Send with a notice.
        let notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let notices_c = notices.clone();
        cx.update(|_, app| {
            app.subscribe(&view, move |_, ev: &StreamEvent, _| {
                if let StreamEvent::Notice(n) = ev {
                    notices_c.lock().unwrap().push(n.clone());
                }
            })
            .detach();
        });
        view.update(cx, |v, cx| {
            v.set_observe(true, cx);
            v.send_panel
                .payload_field
                .update(cx, |f, cx| f.set_text("01 03", cx));
            v.submit_send_panel(cx);
            v.start_paced_file_send(cx);
        });
        let seen = notices.lock().unwrap().clone();
        assert!(
            seen.iter()
                .filter(|n| n.as_str() == crate::watch_only::SERIAL_BLOCKED)
                .count()
                >= 2,
            "observe mode must block both Send-Hex and Paced File Send: {seen:?}"
        );

        // Closing drawer removes its focus handles cleanly.
        view.update(cx, |v, cx| v.close_send_panel(cx));
        assert!(!view.read_with(cx, |v, _| v.send_panel_open()));
        assert_eq!(
            view.read_with(cx, |v, cx| v.handles(cx).len()),
            base_handles
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn stream_view_on_end_and_restart_cancel_active_file_send(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = StreamView::new_for_test(
                test_serial_plan("/dev/ttyUSB0", false),
                TermSettings::default(),
                Arc::new(Theme::default()),
                cx,
            );
            v.rebind_window_subs(w, cx);
            v
        });

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("slow.bin");
        std::fs::write(&file_path, b"line1\nline2\nline3\n").unwrap();

        // Install a dummy running paced send using a real thread/handle via SerialSession on a bad port
        // or test directly with cancel_paced_file_send & on_end lifecycle.
        let (pair_s, _pair_ev) = nekoterm_core::stream::open_serial(
            "/dev/nonexistent-nekoterm-test-port",
            nekoterm_core::serial::SerialOptions::new(115_200),
        );
        let serial = pair_s
            .downcast_ref::<nekoterm_core::serial::SerialSession>()
            .expect("serial");
        let cfg = nekoterm_core::serial::PacedSendConfig {
            inter_line_delay: Duration::from_secs(5),
            ..Default::default()
        };
        let (handle, _rx) = serial.send_file_paced(file_path, cfg).unwrap();

        view.update(cx, |v, cx| {
            v.toggle_send_hex(cx);
            v.toggle_send_file(cx);
            assert!(v.send_panel_open());
            assert!(v.file_send_panel.open);
            v.active_file_send = Some(super::super::file_send_ui::ActiveFileSend {
                display_name: "slow.bin".into(),
                bytes_sent: 0,
                total_bytes: Some(18),
                rate_bps: 0.0,
                handle,
                _task: cx.spawn(async move |_, _| {}),
            });
            assert!(v.has_active_file_send());
            v.on_end(SessionEnd::Lost("unplug".into()), cx);
        });
        assert!(
            !view.read_with(cx, |v, _| v.has_active_file_send()),
            "on_end must cancel and clear any active paced raw file send"
        );
        assert!(
            !view.read_with(cx, |v, _| v.send_panel_open()),
            "on_end must close the send-hex drawer so stale focus handles are dropped"
        );
        assert!(
            !view.read_with(cx, |v, _| v.file_send_panel.open),
            "on_end must close the file-send drawer so stale focus handles are dropped"
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn stream_view_enabling_observe_cancels_active_file_send(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = StreamView::new_for_test(
                test_serial_plan("/dev/ttyUSB0", false),
                TermSettings::default(),
                Arc::new(Theme::default()),
                cx,
            );
            v.rebind_window_subs(w, cx);
            v
        });

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("observe.bin");
        std::fs::write(&file_path, b"line1\nline2\n").unwrap();

        let (pair_s, _pair_ev) = nekoterm_core::stream::open_serial(
            "/dev/nonexistent-nekoterm-test-port",
            nekoterm_core::serial::SerialOptions::new(115_200),
        );
        let serial = pair_s
            .downcast_ref::<nekoterm_core::serial::SerialSession>()
            .expect("serial");
        let (handle, _rx) = serial
            .send_file_paced(
                file_path,
                nekoterm_core::serial::PacedSendConfig {
                    inter_line_delay: Duration::from_secs(5),
                    ..Default::default()
                },
            )
            .unwrap();

        view.update(cx, |v, cx| {
            v.active_file_send = Some(super::super::file_send_ui::ActiveFileSend {
                display_name: "observe.bin".into(),
                bytes_sent: 0,
                total_bytes: Some(12),
                rate_bps: 0.0,
                handle,
                _task: cx.spawn(async move |_, _| {}),
            });
            assert!(v.has_active_file_send());
            v.set_observe(true, cx);
        });
        assert!(
            !view.read_with(cx, |v, _| v.has_active_file_send()),
            "enabling Observe mode must cancel and clear an in-flight paced raw file send"
        );
        assert!(
            view.read_with(cx, |v, _| v
                .history
                .iter()
                .any(|m| m.contains("Observe mode enabled"))),
            "cancelling on Observe mode must inform the user"
        );
    }
}
