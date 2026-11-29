//! Does closing a pane, a tab or the window need a "still has a running session" question?
//!
//! A remote session (SSH, telnet, serial) always does: closing drops a connection that may hold
//! state the user cannot get back. A local shell does only while it runs something: a shell
//! waiting at its prompt has nothing to lose. The OS says which (`platform::foreground`); where it
//! cannot say (no answer for this process, or a system that has no such call), the question is
//! asked, as it always was.

/// What the app knows about the session in a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
    /// SSH, telnet or serial.
    Remote,
    /// A local shell, with what the OS said about its terminal's foreground.
    Local(Foreground),
}

/// The foreground of a local shell's terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Foreground {
    /// The shell itself is in the foreground: it is at its prompt.
    Shell,
    /// Another program runs in the foreground (a child of the shell).
    Child,
    /// The OS could not say.
    Unknown,
}

impl Foreground {
    /// From `platform::foreground`: `None` is "could not say".
    pub fn from_os(f: Option<&nekoterm_core::platform::Foreground>) -> Foreground {
        match f {
            Some(f) if f.shell_is_foreground => Foreground::Shell,
            Some(_) => Foreground::Child,
            None => Foreground::Unknown,
        }
    }
}

/// Is a question needed to close this session? `live`: the session has not ended (an ended one
/// has nothing to lose, whatever it was).
pub fn needs_question(live: bool, session: Session) -> bool {
    live && match session {
        Session::Remote => true,
        Session::Local(f) => f != Foreground::Shell,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ended_session_never_asks() {
        for s in [
            Session::Remote,
            Session::Local(Foreground::Child),
            Session::Local(Foreground::Unknown),
        ] {
            assert!(!needs_question(false, s), "{s:?}");
        }
    }

    #[test]
    fn a_remote_session_always_asks() {
        assert!(needs_question(true, Session::Remote));
    }

    #[test]
    fn a_local_shell_at_its_prompt_does_not_ask() {
        assert!(!needs_question(true, Session::Local(Foreground::Shell)));
    }

    #[test]
    fn a_local_shell_running_a_program_asks() {
        assert!(needs_question(true, Session::Local(Foreground::Child)));
    }

    #[test]
    fn a_local_shell_the_os_cannot_look_into_asks() {
        assert!(needs_question(true, Session::Local(Foreground::Unknown)));
    }

    #[test]
    fn the_os_answer_maps_to_the_foreground() {
        use nekoterm_core::platform::{Foreground as Os, OsDir};
        let os = |shell| Os {
            group: 7,
            shell_is_foreground: shell,
            cwd: OsDir::from_os(std::path::PathBuf::from("/")),
        };
        assert_eq!(Foreground::from_os(Some(&os(true))), Foreground::Shell);
        assert_eq!(Foreground::from_os(Some(&os(false))), Foreground::Child);
        assert_eq!(Foreground::from_os(None), Foreground::Unknown);
    }
}
