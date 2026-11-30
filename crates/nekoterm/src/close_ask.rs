//! Does closing a pane, a tab or the window need a "still has a running session" question?
//!
//! A remote session (SSH, telnet, serial) always does: closing drops a connection that may hold
//! state the user cannot get back. A local shell does unless there is positive evidence that it
//! is idle. The terminal's foreground process group alone is not that evidence: PowerShell
//! cmdlets and loops, `cmd` batch builtins and a shell function run inside the shell process,
//! a background job (`make &`) is not in the foreground group, a program `exec`ed by the shell
//! keeps the shell's process id, and the OS answer can be a moment old. So the question is skipped
//! only when all three agree:
//!
//! * shell integration says the shell is at its prompt and no command has started (the prompt
//!   mark is the last mark, no output mark after it), and it has sent a command mark (C) at least
//!   once in this session, so a missing C means something (PowerShell without PSReadLine never
//!   sends C; a nested PowerShell prompt sends no marks at all);
//! * the OS says the shell itself is in the terminal's foreground;
//! * no other live process is in the shell's session (Unix; a background job), or, on Windows,
//!   no live process the shell started, on any console (a GUI program, a `Start-Job` worker).
//!
//! Without shell integration there is no evidence, and the question is asked, as it always was.
//! Not seen: work a PowerShell does on other threads of its own process (`Start-ThreadJob`,
//! runspaces) once its prompt is back, and a program whose parent already ended.

/// What the app knows about the session in a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
    /// SSH, telnet or serial.
    Remote,
    /// A local shell.
    Local(LocalLook),
}

/// What was seen of a local shell. Each part says "idle" only on evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalLook {
    pub foreground: Foreground,
    pub prompt: Prompt,
    pub others: Others,
}

/// The foreground of a local shell's terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Foreground {
    /// The shell itself is in the foreground (also what a program `exec`ed by it looks like).
    Shell,
    /// Another program runs in the foreground (a child of the shell).
    Child,
    /// The OS could not say.
    Unknown,
}

impl Foreground {
    /// From `platform::shell_in_foreground`: `None` is "could not say". Not from
    /// `platform::foreground`, which also needs the foreground's directory and so says nothing
    /// for a PowerShell (rc.4 on-screen item 8: an idle PowerShell tab always asked).
    pub fn from_os(shell_in_foreground: Option<bool>) -> Foreground {
        match shell_in_foreground {
            Some(true) => Foreground::Shell,
            Some(false) => Foreground::Child,
            None => Foreground::Unknown,
        }
    }
}

/// What shell integration (the prompt marks) says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// The last mark is a prompt and no command has started since: the shell waits for input.
    Waiting,
    /// A command started (or ended and the next prompt is not shown yet).
    Busy,
    /// No marks: the shell has no integration, or has not shown a prompt yet (a profile script
    /// or an `exec`ed program is running), or the marks were forgotten.
    Unknown,
}

/// Other programs in the shell's session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Others {
    None,
    Some,
    Unknown,
}

impl From<nekoterm_core::platform::SessionProcs> for Others {
    fn from(p: nekoterm_core::platform::SessionProcs) -> Others {
        use nekoterm_core::platform::SessionProcs as P;
        match p {
            P::None => Others::None,
            P::Some => Others::Some,
            P::Unknown => Others::Unknown,
        }
    }
}

/// Is a question needed to close this session? `live`: the session has not ended (an ended one
/// has nothing to lose, whatever it was).
pub fn needs_question(live: bool, session: Session) -> bool {
    live && match session {
        Session::Remote => true,
        Session::Local(l) => {
            !(l.foreground == Foreground::Shell
                && l.prompt == Prompt::Waiting
                && l.others == Others::None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: LocalLook = LocalLook {
        foreground: Foreground::Shell,
        prompt: Prompt::Waiting,
        others: Others::None,
    };

    fn local(l: LocalLook) -> Session {
        Session::Local(l)
    }

    #[test]
    fn an_ended_session_never_asks() {
        for s in [
            Session::Remote,
            local(IDLE),
            local(LocalLook {
                foreground: Foreground::Child,
                ..IDLE
            }),
        ] {
            assert!(!needs_question(false, s), "{s:?}");
        }
    }

    #[test]
    fn a_remote_session_always_asks() {
        assert!(needs_question(true, Session::Remote));
    }

    #[test]
    fn a_prompt_mark_with_the_shell_in_the_foreground_and_nothing_else_running_is_the_only_idle_case()
     {
        assert!(!needs_question(true, local(IDLE)));
        // Every other combination asks.
        let fgs = [Foreground::Shell, Foreground::Child, Foreground::Unknown];
        let prompts = [Prompt::Waiting, Prompt::Busy, Prompt::Unknown];
        let others = [Others::None, Others::Some, Others::Unknown];
        let mut skipped = 0;
        for foreground in fgs {
            for prompt in prompts {
                for o in others {
                    let l = LocalLook {
                        foreground,
                        prompt,
                        others: o,
                    };
                    if !needs_question(true, local(l)) {
                        skipped += 1;
                        assert_eq!(l, IDLE);
                    }
                }
            }
        }
        assert_eq!(skipped, 1);
    }

    #[test]
    fn a_background_job_asks_even_at_a_prompt() {
        let l = LocalLook {
            others: Others::Some,
            ..IDLE
        };
        assert!(needs_question(true, local(l)));
    }

    #[test]
    fn in_process_work_with_no_prompt_mark_asks() {
        // A PowerShell loop or Start-Sleep: the shell is the foreground, nothing else runs, and
        // shell integration has not said the shell is waiting.
        for prompt in [Prompt::Unknown, Prompt::Busy] {
            let l = LocalLook { prompt, ..IDLE };
            assert!(needs_question(true, local(l)), "{prompt:?}");
        }
    }

    #[test]
    fn a_program_in_the_foreground_asks_even_with_a_stale_prompt_mark() {
        let l = LocalLook {
            foreground: Foreground::Child,
            ..IDLE
        };
        assert!(needs_question(true, local(l)));
    }

    #[test]
    fn a_shell_nobody_could_look_into_asks() {
        for l in [
            LocalLook {
                foreground: Foreground::Unknown,
                ..IDLE
            },
            LocalLook {
                others: Others::Unknown,
                ..IDLE
            },
        ] {
            assert!(needs_question(true, local(l)));
        }
    }

    #[test]
    fn the_os_answer_maps_to_the_foreground() {
        assert_eq!(Foreground::from_os(Some(true)), Foreground::Shell);
        assert_eq!(Foreground::from_os(Some(false)), Foreground::Child);
        assert_eq!(Foreground::from_os(None), Foreground::Unknown);
    }
}
