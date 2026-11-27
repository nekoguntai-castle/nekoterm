//! What a telnet or serial tab knows about its connection (from `StateChanged` events). NekoTerm's own
//! notices are never drawn into the terminal grid: see `StreamView`'s notice bar.

use nekoterm_core::stream::StateChange;
use nekoterm_core::telnet::{LoginState, Negotiated};

/// Connection state of a stream session. One value per tab, updated only from the event stream.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamStatus {
    /// `Connecting` seen, `Connected` not yet.
    pub connecting: bool,
    /// The transport is up (input is accepted).
    pub connected: bool,
    /// Serial: the device is gone and being waited for.
    pub link_down: bool,
    /// Serial: the device came back at least once after it went away.
    pub relinked: bool,
    /// Telnet: the options negotiated so far.
    pub negotiated: Option<Negotiated>,
    /// Telnet: where login automation is.
    pub login: Option<LoginState>,
}

impl StreamStatus {
    pub fn apply(&mut self, ch: &StateChange) {
        match ch {
            StateChange::Connecting => {
                self.connecting = true;
                self.connected = false;
                self.link_down = false;
            }
            StateChange::Connected => {
                self.connecting = false;
                self.connected = true;
                self.link_down = false;
            }
            StateChange::LinkDown => self.link_down = true,
            StateChange::LinkUp => {
                self.link_down = false;
                self.relinked = true;
            }
            StateChange::Negotiated(n) => self.negotiated = Some(*n),
            StateChange::Login(l) => self.login = Some(*l),
            _ => {}
        }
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
    if st.connecting && !st.connected {
        return "Connecting...".into();
    }
    if st.link_down {
        return "Link down, waiting for the device...".into();
    }
    let mut s = if st.connected {
        "Connected".to_string()
    } else {
        "Not connected".to_string()
    };
    if serial && st.relinked {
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
}
