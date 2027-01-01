//! The pane view enum (`Pane`) and its uniform dispatch helpers across local terminals, SSH,
//! stream (telnet/serial), remote desktop (VNC/RDP), and notice tabs.

use crate::notice_view::NoticeView;
use crate::remote_desktop_view::RemoteDesktopView;
use crate::ssh_view::SshView;
use crate::streams::StreamView;
use crate::view::TerminalView;
use gpui::{Entity, FocusHandle, Focusable, IntoElement, Window};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) enum Pane {
    Local(Entity<TerminalView>),
    Ssh(Entity<SshView>),
    /// A telnet or serial tab.
    Stream(Entity<StreamView>),
    /// A VNC or RDP graphical desktop tab.
    RemoteDesktop(Entity<RemoteDesktopView>),
    /// A tab with no session: "What's new", or a Reconnect tab after an update (`notice_view`).
    Notice(Entity<NoticeView>),
}

/// The "needs you" mark of a pane asking `q` (`Pane::needs_you`): the rule of
/// `pane_question::needs_you`, so a security-key touch marks its pane even when it fits.
pub(super) fn pane_needs_you(q: Option<crate::pane_question::Question>) -> bool {
    q.is_some_and(|q| crate::pane_question::needs_you(&q))
}

impl Pane {
    pub(super) fn title(&self, cx: &gpui::App) -> String {
        match self {
            Pane::Local(v) => v.read(cx).title.clone(),
            Pane::Ssh(v) => v.read(cx).title(cx),
            Pane::Stream(v) => v.read(cx).title(cx),
            Pane::RemoteDesktop(v) => v.read(cx).title(),
            Pane::Notice(v) => v.read(cx).title(),
        }
    }
    /// The pane's own sanitised title, as the program or server set it (OSC 0 and 2). Untrusted:
    /// never a tab's label, only secondary text in its tooltip.
    pub(super) fn osc_title(&self, cx: &gpui::App) -> String {
        match self {
            Pane::Notice(_) => String::new(),
            Pane::Ssh(v) if v.read(cx).is_files_pane() => String::new(),
            _ => crate::ui::display::tab_title_text(&self.title(cx), ""),
        }
    }
    /// A pane's title as its own view reports it, sanitised: a file browser's or a notice tab's,
    /// which carry no label of their own.
    pub(super) fn view_label(&self, cx: &gpui::App) -> String {
        crate::ui::display::tab_title_text(&self.title(cx), "tab")
    }
    pub(super) fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        match self {
            Pane::Local(v) => v.focus_handle(cx),
            Pane::Ssh(v) => v.focus_handle(cx),
            Pane::Stream(v) => v.focus_handle(cx),
            Pane::RemoteDesktop(v) => v.focus_handle(cx),
            Pane::Notice(v) => v.focus_handle(cx),
        }
    }
    pub(super) fn element(&self) -> gpui::AnyElement {
        match self {
            Pane::Local(v) => v.clone().into_any_element(),
            Pane::Ssh(v) => v.clone().into_any_element(),
            Pane::Stream(v) => v.clone().into_any_element(),
            Pane::RemoteDesktop(v) => v.clone().into_any_element(),
            Pane::Notice(v) => v.clone().into_any_element(),
        }
    }
    /// Every focus handle this pane can hold (terminal, prompt fields, the connecting screen).
    pub(super) fn handles(&self, cx: &gpui::App) -> Vec<FocusHandle> {
        match self {
            Pane::Local(v) => v.read(cx).handles(cx),
            Pane::Ssh(v) => v.read(cx).handles(cx),
            Pane::Stream(v) => v.read(cx).handles(cx),
            Pane::RemoteDesktop(v) => v.read(cx).handles(cx),
            Pane::Notice(v) => v.read(cx).handles(),
        }
    }
    pub(super) fn has_prompt(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Ssh(v) => v.read(cx).has_prompt(),
            Pane::Stream(v) => v.read(cx).has_prompt(),
            Pane::RemoteDesktop(v) => v.read(cx).has_prompt(),
            Pane::Local(_) | Pane::Notice(_) => false,
        }
    }
    /// Closing this pane needs the "still has a running session" question: a remote session that
    /// is live, or a local shell with a program running in it (`close_ask`).
    pub(super) fn needs_close_question(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Local(v) => v.read(cx).needs_close_question(),
            Pane::Ssh(_) | Pane::Stream(_) | Pane::RemoteDesktop(_) => {
                crate::close_ask::needs_question(
                    self.is_live(cx),
                    crate::close_ask::Session::Remote,
                )
            }
            Pane::Notice(_) => false,
        }
    }
    pub(super) fn is_live(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Local(v) => v.read(cx).is_running(),
            Pane::Ssh(v) => v
                .read(cx)
                .terminal_view()
                .is_some_and(|t| t.read(cx).is_running()),
            Pane::Stream(v) => v
                .read(cx)
                .terminal_view()
                .is_some_and(|t| t.read(cx).is_running()),
            Pane::RemoteDesktop(v) => v.read(cx).is_live(),
            Pane::Notice(_) => false,
        }
    }
    /// The pane's session is live and the keyboard reaches its program: not ended, not
    /// connecting, not showing an in-band transfer/offer/picker banner, and no prompt of the app
    /// (password, passphrase, host key, keyboard-interactive, telnet login automation) is showing.
    /// Only such a pane can receive broadcast typing or quick commands.
    pub(super) fn at_terminal(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Local(v) => {
                let tv = v.read(cx);
                tv.session_live()
                    && !tv.inband_blocks_batch()
                    && !tv.tmux_blocks_input()
                    && !tv.is_observe()
            }
            Pane::Ssh(v) => {
                let s = v.read(cx);
                !s.has_prompt()
                    && !s.is_observe()
                    && s.terminal_view().is_some_and(|t| {
                        let tv = t.read(cx);
                        tv.session_live()
                            && !tv.inband_blocks_batch()
                            && !tv.tmux_blocks_input()
                            && !tv.is_observe()
                    })
            }
            Pane::Stream(v) => {
                let s = v.read(cx);
                s.at_terminal(cx)
                    && !s.is_observe()
                    && s.terminal_view().is_some_and(|t| {
                        let tv = t.read(cx);
                        tv.session_live()
                            && !tv.inband_blocks_batch()
                            && !tv.tmux_blocks_input()
                            && !tv.is_observe()
                    })
            }
            Pane::RemoteDesktop(_) | Pane::Notice(_) => false,
        }
    }
    /// Whether this pane supports Observe mode and per-pane broadcast opt-out (terminal/stream
    /// panes only; Remote Desktop and static Notice panes do not participate in terminal input or
    /// broadcast typing).
    pub(super) fn supports_observe(&self) -> bool {
        matches!(self, Pane::Local(_) | Pane::Ssh(_) | Pane::Stream(_))
    }
    /// Whether Observe mode (read-only pane lock) is active on this pane.
    pub(super) fn is_observe(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Local(v) => v.read(cx).is_observe(),
            Pane::Ssh(v) => v.read(cx).is_observe(),
            Pane::Stream(v) => v.read(cx).is_observe(),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => false,
        }
    }
    /// Set Observe mode (read-only pane lock) on this pane (persists across auto-reconnects).
    pub(super) fn set_observe(&self, on: bool, cx: &mut gpui::App) {
        match self {
            Pane::Local(v) => v.update(cx, |v, cx| v.set_observe(on, cx)),
            Pane::Ssh(v) => v.update(cx, |v, cx| v.set_observe(on, cx)),
            Pane::Stream(v) => v.update(cx, |v, cx| v.set_observe(on, cx)),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => {}
        }
    }
    /// Update the Prod Shield pre-Enter command firewall state on this pane.
    pub(super) fn set_prod_firewall(
        &self,
        active: bool,
        custom_rules: Arc<Vec<String>>,
        cx: &mut gpui::App,
    ) {
        match self {
            Pane::Local(v) => v.update(cx, |v, _| v.set_prod_firewall(active, custom_rules)),
            Pane::Ssh(v) => v.update(cx, |v, cx| v.set_prod_firewall(active, custom_rules, cx)),
            Pane::Stream(v) => v.update(cx, |v, cx| v.set_prod_firewall(active, custom_rules, cx)),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => {}
        }
    }
    /// The logging settings the next session of this pane starts with (the running log is untouched).
    pub(super) fn set_log_spec(
        &self,
        spec: Option<crate::streams::logging::LogSpec>,
        cx: &mut gpui::App,
    ) {
        match self {
            Pane::Local(v) => v.update(cx, |v, _| v.set_log_spec(spec)),
            Pane::Ssh(v) => v.update(cx, |v, _| v.set_log_spec(spec)),
            Pane::Stream(v) => v.update(cx, |v, _| v.set_log_spec(spec)),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => {}
        }
    }
    /// The file browser, when this pane is one and it is up.
    pub(super) fn files(&self, cx: &gpui::App) -> Option<Entity<crate::files::FilesView>> {
        match self {
            Pane::Ssh(v) => v.read(cx).files_view(),
            _ => None,
        }
    }
    /// A file browser with a transfer that failed and nobody has looked at yet.
    pub(super) fn files_attention(&self, cx: &gpui::App) -> bool {
        self.files(cx).is_some_and(|f| f.read(cx).has_attention())
    }
    /// The question this pane asks (host key, password, banner, ...) and whether it fits the pane
    /// (`pane_question`, rc.5 #2).
    pub(super) fn question(&self, cx: &gpui::App) -> Option<crate::pane_question::Question> {
        match self {
            Pane::Ssh(v) => v.read(cx).question(cx),
            Pane::Stream(v) => v.read(cx).question(cx),
            Pane::RemoteDesktop(v) => v.read(cx).question(cx),
            Pane::Local(_) | Pane::Notice(_) => None,
        }
    }
    /// The pane's "needs you" mark (and its tab's attention mark): a question too small for this
    /// pane, or a security-key touch it waits for (`pane_question::needs_you`), or an in-band transfer result that failed or warned and waits to be dismissed.
    pub(super) fn needs_you(&self, cx: &gpui::App) -> bool {
        pane_needs_you(self.question(cx))
            || self
                .terminal(cx)
                .is_some_and(|t| t.read(cx).inband_needs_you())
    }
    /// The handle the window's dialog for this pane's question tracks.
    pub(super) fn dialog_focus(&self, cx: &gpui::App) -> Option<FocusHandle> {
        match self {
            Pane::Ssh(v) => Some(v.read(cx).dialog_focus()),
            Pane::Stream(v) => Some(v.read(cx).dialog_focus()),
            Pane::RemoteDesktop(v) => Some(v.read(cx).dialog_focus()),
            Pane::Local(_) | Pane::Notice(_) => None,
        }
    }
    /// Where the keyboard goes while this pane's question is in the window.
    pub(super) fn question_focus(&self, cx: &gpui::App) -> Option<FocusHandle> {
        match self {
            Pane::Ssh(v) => Some(v.read(cx).question_focus(cx)),
            Pane::Stream(v) => Some(v.read(cx).question_focus(cx)),
            Pane::RemoteDesktop(v) => Some(v.read(cx).question_focus(cx)),
            Pane::Local(_) | Pane::Notice(_) => None,
        }
    }
    /// The handles of this pane's question in the window (its fields, the dialog).
    pub(super) fn question_handles(&self, cx: &gpui::App) -> Vec<FocusHandle> {
        match self {
            Pane::Ssh(v) => v.read(cx).question_handles(cx),
            Pane::Stream(v) => v.read(cx).question_handles(cx),
            Pane::RemoteDesktop(v) => v.read(cx).question_handles(cx),
            Pane::Local(_) | Pane::Notice(_) => Vec::new(),
        }
    }
    /// What this pane records as answered (`pane_question::Answered`).
    pub(super) fn answered(&self, cx: &gpui::App) -> crate::pane_question::Answered {
        use crate::pane_question::Answered;
        match self {
            Pane::Ssh(v) => v.read(cx).answered(),
            Pane::Stream(v) => Answered::of_question(v.read(cx).answered()),
            Pane::RemoteDesktop(v) => Answered::of_question(v.read(cx).answered()),
            Pane::Local(_) | Pane::Notice(_) => Answered::default(),
        }
    }
    /// The body of the window's dialog for question `id` of this pane (None: not open any more).
    pub(super) fn window_body(
        &self,
        id: crate::pane_question::QuestionId,
        cx: &mut gpui::App,
    ) -> Option<gpui::AnyElement> {
        match self {
            Pane::Ssh(v) => v.update(cx, |v, cx| v.window_body(id, cx)),
            Pane::Stream(v) => v.update(cx, |v, cx| v.window_body(id, cx)),
            Pane::RemoteDesktop(v) => v.update(cx, |v, cx| v.window_body(id, cx)),
            Pane::Local(_) | Pane::Notice(_) => None,
        }
    }
    /// A key pressed in the window's dialog for question `id` of this pane.
    pub(super) fn window_key(
        &self,
        id: crate::pane_question::QuestionId,
        ev: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        match self {
            Pane::Ssh(v) => v.update(cx, |v, cx| v.window_key(id, ev, window, cx)),
            Pane::Stream(v) => v.update(cx, |v, cx| v.window_key(id, ev, window, cx)),
            Pane::RemoteDesktop(v) => v.update(cx, |v, cx| v.window_key(id, ev, window, cx)),
            Pane::Local(_) | Pane::Notice(_) => {}
        }
    }
    /// The terminal inside, once there is one.
    pub(super) fn terminal(&self, cx: &gpui::App) -> Option<Entity<TerminalView>> {
        match self {
            Pane::Local(v) => Some(v.clone()),
            Pane::Ssh(v) => v.read(cx).terminal_view(),
            Pane::Stream(v) => v.read(cx).terminal_view(),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => None,
        }
    }
}
