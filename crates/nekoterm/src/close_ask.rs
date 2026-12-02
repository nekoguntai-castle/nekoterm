//! Does closing a pane, a tab or the window need a "still has a running session" question?
//!
//! A remote session (SSH, telnet, serial) always does: closing drops a connection that may hold
//! state the user cannot get back. A local shell does when there is evidence of work:
//!
//! * the OS says another program is in the terminal's foreground (a child of the shell);
//! * another live process is in the shell's session (Unix; a background job such as `make &`),
//!   or, on Windows, a live process the shell started, on any console (a GUI program, a
//!   `Start-Job` worker);
//! * shell integration says a command has started and its prompt has not come back;
//! * or the OS could not say (the foreground or the other processes are unknown).
//!
//! So a local shell that the OS reports in its own foreground with nothing else running closes
//! without a question, with or without shell integration (the owner's new-user review: every
//! PowerShell and cmd tab asked, because shell integration is off until the user sets it up).
//! Without prompt marks this holds only for a pane that started a known shell
//! ([`is_known_shell`]): a pane whose program is an editor, `wsl.exe` or `ssh` looks the same to
//! the OS, and keeps asking.
//! The trade-off, accepted: work a shell does inside its own process looks idle to the OS
//! (PowerShell cmdlets and loops, `cmd` batch builtins, a shell function, `Start-ThreadJob` and
//! runspaces, a program `exec`ed by the shell), and the OS answer can be a moment old. With shell
//! integration on, a started command (C mark without the next prompt) still asks; without it,
//! closing such a tab ends that work without a question.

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
    /// The pane started a known interactive shell ([`is_known_shell`]). Without prompt marks, only
    /// a shell at its prompt looks like "the program in the foreground, nothing else running":
    /// an editor, `wsl.exe`, `ssh` or `python` started as the pane's program looks the same.
    pub known_shell: bool,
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

#[cfg(test)]
thread_local! {
    /// For app tests whose shell sits idle at its prompt but that need the "still running"
    /// question (quit, close): every live session asks.
    pub static ASK_FOR_EVERY_LIVE_SESSION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Is `program` (a path or a name) an interactive shell, one that sits at its prompt when the OS
/// shows it alone in its terminal's foreground? (`wsl.exe` is not: the Linux programs it runs are
/// not Windows processes the OS can see.)
pub fn is_known_shell(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    matches!(
        name,
        "bash"
            | "zsh"
            | "fish"
            | "sh"
            | "dash"
            | "ksh"
            | "mksh"
            | "tcsh"
            | "csh"
            | "nu"
            | "pwsh"
            | "powershell"
            | "cmd"
    )
}

/// Is a question needed to close this session? `live`: the session has not ended (an ended one
/// has nothing to lose, whatever it was).
pub fn needs_question(live: bool, session: Session) -> bool {
    #[cfg(test)]
    if live && ASK_FOR_EVERY_LIVE_SESSION.with(std::cell::Cell::get) {
        return true;
    }
    live && match session {
        Session::Remote => true,
        Session::Local(l) => {
            let at_prompt = match l.prompt {
                Prompt::Waiting => true,
                Prompt::Busy => false,
                Prompt::Unknown => l.known_shell,
            };
            !(l.foreground == Foreground::Shell && l.others == Others::None && at_prompt)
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
        known_shell: true,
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

    /// The owner's new-user review: an idle PowerShell or cmd tab (no shell integration) asked
    /// "still has a running session" on every close.
    #[test]
    fn a_shell_in_its_own_foreground_with_nothing_else_running_closes_without_marks() {
        let l = LocalLook {
            prompt: Prompt::Unknown,
            ..IDLE
        };
        assert!(!needs_question(true, local(l)));
    }

    /// Review finding: a pane whose program is not a shell (an editor, `wsl.exe`, `ssh`,
    /// `python` from a profile) looks exactly like an idle shell to the OS. Without prompt marks
    /// it keeps asking.
    #[test]
    fn a_program_that_is_not_a_known_shell_asks_without_marks() {
        let l = LocalLook {
            prompt: Prompt::Unknown,
            known_shell: false,
            ..IDLE
        };
        assert!(needs_question(true, local(l)));
    }

    #[test]
    fn known_shells_by_path_or_name() {
        for p in [
            "/bin/bash",
            "/usr/bin/zsh",
            "fish",
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            r"C:\Windows\system32\CMD.EXE",
            "/bin/sh",
            "nu",
        ] {
            assert!(is_known_shell(p), "{p}");
        }
        for p in [
            r"C:\Windows\System32\wsl.exe",
            "/usr/bin/vim",
            "ssh",
            "python3",
            "",
        ] {
            assert!(!is_known_shell(p), "{p}");
        }
    }

    #[test]
    fn the_os_saying_idle_and_no_started_command_are_the_only_quiet_cases() {
        let fgs = [Foreground::Shell, Foreground::Child, Foreground::Unknown];
        let prompts = [Prompt::Waiting, Prompt::Busy, Prompt::Unknown];
        let others = [Others::None, Others::Some, Others::Unknown];
        let mut quiet = Vec::new();
        for foreground in fgs {
            for prompt in prompts {
                for o in others {
                    for known_shell in [true, false] {
                        let l = LocalLook {
                            foreground,
                            prompt,
                            others: o,
                            known_shell,
                        };
                        if !needs_question(true, local(l)) {
                            quiet.push(l);
                        }
                    }
                }
            }
        }
        assert_eq!(
            quiet,
            vec![
                IDLE,
                LocalLook {
                    known_shell: false,
                    ..IDLE
                },
                LocalLook {
                    prompt: Prompt::Unknown,
                    ..IDLE
                }
            ]
        );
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
    fn a_started_command_seen_by_shell_integration_asks() {
        // A PowerShell loop or Start-Sleep with integration on: the OS sees only the shell, but
        // the C mark says a command runs.
        let l = LocalLook {
            prompt: Prompt::Busy,
            ..IDLE
        };
        assert!(needs_question(true, local(l)));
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
