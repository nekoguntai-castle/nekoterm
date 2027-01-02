//! What a telnet or serial tab knows about its connection (from `StateChanged` events). NekoTerm's own
//! notices are never drawn into the terminal grid: see `StreamView`'s notice bar.

use nekoterm_core::stream::StateChange;
use nekoterm_core::telnet::{LoginState, Negotiated};

/// Exclusive link lifecycle of a stream session (contradictory states like `connecting && connected`
/// or `relinked` without ever connecting are unrepresentable).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LinkState {
    #[default]
    Idle,
    /// `Connecting` seen, `Connected` not yet.
    Connecting,
    /// The transport is up (input is accepted). `relinked`: serial device came back at least once.
    Connected { relinked: bool },
    /// Serial: the device went away after connecting and is being waited for.
    LinkDown { relinked: bool },
}

/// Connection state of a stream session. One value per tab, updated only from the event stream.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamStatus {
    pub link: LinkState,
    /// Telnet: the options negotiated so far.
    pub negotiated: Option<Negotiated>,
    /// Telnet: where login automation is.
    pub login: Option<LoginState>,
    /// Mosh and Eternal Terminal: where the link is, as the engine last said.
    pub link_phase: Option<nekoterm_core::resilient::LinkPhase>,
}

impl StreamStatus {
    pub fn apply(&mut self, ch: &StateChange) {
        match ch {
            StateChange::Connecting => self.link = LinkState::Connecting,
            StateChange::Connected => self.link = LinkState::Connected { relinked: false },
            StateChange::LinkDown => {
                self.link = LinkState::LinkDown {
                    relinked: self.relinked(),
                };
            }
            StateChange::LinkUp => self.link = LinkState::Connected { relinked: true },
            StateChange::Negotiated(n) => self.negotiated = Some(*n),
            StateChange::Login(l) => self.login = Some(*l),
            StateChange::Link(p) => self.link_phase = Some(p.clone()),
            _ => {}
        }
    }

    pub fn is_connecting(&self) -> bool {
        matches!(self.link, LinkState::Connecting)
    }

    /// The transport is currently up and accepting input.
    pub fn is_connected(&self) -> bool {
        matches!(self.link, LinkState::Connected { .. })
    }

    /// Serial: the device is currently unplugged and being waited for.
    pub fn is_link_down(&self) -> bool {
        matches!(self.link, LinkState::LinkDown { .. })
    }

    /// The transport reached `Connected` at least once (stays true while serial is `LinkDown`, so
    /// an unplug that ends the session is classified as "Disconnected", not "Not connected").
    pub fn was_connected(&self) -> bool {
        matches!(
            self.link,
            LinkState::Connected { .. } | LinkState::LinkDown { .. }
        )
    }

    pub fn relinked(&self) -> bool {
        matches!(
            self.link,
            LinkState::Connected { relinked: true } | LinkState::LinkDown { relinked: true }
        )
    }

    /// The login automation reached a state it will not leave.
    pub fn login_finished(&self) -> bool {
        matches!(
            self.login,
            Some(
                LoginState::Done
                    | LoginState::Cancelled
                    | LoginState::TimedOut
                    | LoginState::GaveUp
                    | LoginState::Refused
            )
        )
    }
}

/// Is the stream at its terminal, so that typed input reaches the program and not a login
/// automation or a dead link? `login_planned`: the plan has a login automation (a user name or a
/// saved password to answer with). Then the pane is at its terminal only once the automation
/// reached a state it will not leave; before it has said anything (`login == None`) it is not.
pub fn at_terminal(st: &StreamStatus, login_planned: bool) -> bool {
    if !st.is_connected() {
        return false;
    }
    if login_planned {
        return st.login_finished();
    }
    !matches!(
        st.login,
        Some(LoginState::Waiting | LoginState::WaitingForEcho | LoginState::Sending)
    )
}

pub fn login_text(l: LoginState) -> &'static str {
    match l {
        LoginState::Waiting => "waiting for the login prompt",
        LoginState::WaitingForEcho => {
            "waiting for the server to take over echo before sending the password"
        }
        LoginState::Sending => "sending the answer",
        LoginState::Done => "answers sent (the server decides whether they were accepted)",
        LoginState::Cancelled => "cancelled (the saved password was not available)",
        LoginState::TimedOut => "timed out waiting for a prompt",
        LoginState::GaveUp => "gave up: the prompts never appeared",
        LoginState::Refused => "the password was not sent: the server never took over echo",
    }
}

/// A short line for the tab's status bar.
pub fn status_text(st: &StreamStatus, serial: bool) -> String {
    if st.is_connecting() {
        return "Connecting...".into();
    }
    if st.is_link_down() {
        return "Link down, waiting for the device...".into();
    }
    let mut s = if st.is_connected() {
        "Connected".to_string()
    } else {
        "Not connected".to_string()
    };
    if serial && st.relinked() {
        s.push_str(" (device reattached)");
    }
    if let Some(l) = st.login.filter(|l| !matches!(l, LoginState::Done)) {
        s.push_str(&format!(" - login: {}", login_text(l)));
    } else if st.login == Some(LoginState::Done) {
        s.push_str(" - login answered");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_follows_the_events() {
        let mut s = StreamStatus::default();
        s.apply(&StateChange::Connecting);
        assert_eq!(status_text(&s, false), "Connecting...");
        s.apply(&StateChange::Connected);
        assert_eq!(status_text(&s, false), "Connected");
        s.apply(&StateChange::LinkDown);
        assert!(status_text(&s, true).starts_with("Link down"));
        s.apply(&StateChange::LinkUp);
        assert_eq!(status_text(&s, true), "Connected (device reattached)");
        s.apply(&StateChange::Login(LoginState::WaitingForEcho));
        assert!(status_text(&s, false).contains("waiting for the server to take over echo"));
        s.apply(&StateChange::Login(LoginState::Done));
        assert!(s.login_finished());
        assert!(status_text(&s, false).ends_with("login answered"));
    }

    #[test]
    fn a_stream_is_at_its_terminal_only_when_up_and_past_any_login_automation() {
        let mut s = StreamStatus::default();
        // Not connected yet.
        assert!(!at_terminal(&s, false));
        s.apply(&StateChange::Connecting);
        assert!(!at_terminal(&s, false));
        s.apply(&StateChange::Connected);
        // No login plan: up is enough (serial, plain telnet).
        assert!(at_terminal(&s, false));
        // A login plan: before the automation said anything the pane is NOT at its terminal
        // (the status copy has login == None until the first event).
        assert_eq!(s.login, None);
        assert!(!at_terminal(&s, true));
        for l in [
            LoginState::Waiting,
            LoginState::WaitingForEcho,
            LoginState::Sending,
        ] {
            s.apply(&StateChange::Login(l));
            assert!(!at_terminal(&s, true), "{l:?}");
            assert!(!at_terminal(&s, false), "{l:?}");
        }
        for l in [
            LoginState::Done,
            LoginState::Cancelled,
            LoginState::TimedOut,
            LoginState::GaveUp,
            LoginState::Refused,
        ] {
            s.apply(&StateChange::Login(l));
            assert!(at_terminal(&s, true), "{l:?}");
        }
        s.apply(&StateChange::LinkDown);
        assert!(!at_terminal(&s, true) && !at_terminal(&s, false));
    }

    #[test]
    fn link_state_tracks_was_connected_and_relinked_without_contradictions() {
        let mut s = StreamStatus::default();
        assert!(!s.was_connected() && !s.is_connected() && !s.is_connecting());
        s.apply(&StateChange::Connecting);
        assert!(s.is_connecting() && !s.was_connected() && !s.is_connected());
        s.apply(&StateChange::Connected);
        assert!(s.was_connected() && s.is_connected() && !s.relinked());
        s.apply(&StateChange::LinkDown);
        assert!(s.was_connected() && !s.is_connected() && s.is_link_down() && !s.relinked());
        s.apply(&StateChange::LinkUp);
        assert!(s.was_connected() && s.is_connected() && !s.is_link_down() && s.relinked());
        s.apply(&StateChange::LinkDown);
        assert!(s.was_connected() && !s.is_connected() && s.is_link_down() && s.relinked());
    }
}
