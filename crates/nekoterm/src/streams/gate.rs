//! Typed input and the session log: when what the user types must not be written down.
//!
//! Input logging is opt-in, and even then a password must never reach the disk. The log may record a
//! keystroke only while the terminal shows it. What is knowable differs by session kind:
//!
//! * Local shell (Unix): the terminal's own settings, read from the PTY master at the time of the
//!   keystroke. Typed text is hidden when ECHO is off while the line is still read in canonical
//!   mode (`sudo`, `read -s`, `ssh`, `passwd`). A line editor such as readline clears ECHO too but
//!   leaves canonical mode, so ordinary typing at a shell prompt is still logged. The prompt text
//!   rule (below) applies as well, because a program that takes over the terminal (ssh to another
//!   host, tmux, screen, `script`) leaves the local pty in raw mode, and only the wording tells.
//!   Windows: ConPTY does not expose this, so a local Windows shell relies on the prompt text only.
//! * SSH: nothing about the remote terminal is visible. NekoTerm's own password and passphrase
//!   prompts are dialogs and never reach the terminal, so what they take is never logged. A
//!   password typed at a prompt the remote program draws (`sudo`) is recognised only by the prompt
//!   text: the last, unfinished line of output mentions a password, passphrase or passcode. That is
//!   a best-effort rule, not a guarantee (a custom prompt text, or typing ahead of the prompt).
//! * Telnet: the same prompt text rule, and also not while the server has taken over echo during
//!   login automation (the engine's negotiated state and login state).
//! * Serial: the prompt text rule only.
//!
//! One marker line, [`MARKER`], is written into the log at the start of each hidden stretch, so a
//! reader of the log knows input is missing and why. Pastes go through the same path as keys.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// The line the log gets once per stretch of hidden input.
pub const MARKER: &str = "[input not logged: echo off]";

/// Longest unfinished output line remembered for the prompt text rule.
const TAIL_MAX: usize = 160;

#[derive(Default)]
pub struct InputGate {
    /// The unfinished last line of the output (the prompt, when there is one).
    tail: Mutex<Vec<u8>>,
    /// A hidden stretch is under way (the marker has been written for it).
    stretch: AtomicBool,
}

/// What is known about the session when a key is typed.
#[derive(Clone, Copy, Debug, Default)]
pub struct Facts {
    pub kind: Option<nekoterm_core::stream::SessionKind>,
    /// A local PTY: is the typed text hidden by the terminal settings? `None`: unknown.
    pub pty_hidden: Option<bool>,
    /// Telnet: the server took over echo.
    pub remote_echo: bool,
    /// Telnet: login automation is still running.
    pub login_active: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Record it.
    Log,
    /// Do not record it. `first`: the first of a stretch, write the marker.
    Hidden { first: bool },
}

/// The rule: `prompt` is "the unfinished output line asks for a password".
pub fn hidden_by(prompt: bool, f: &Facts) -> bool {
    use nekoterm_core::stream::SessionKind as K;
    match f.kind {
        // The terminal's word that input is hidden counts, and so does the prompt text: a
        // raw-mode program (tmux, `script`, ssh to another host) leaves the local pty "not
        // hidden" while the program inside asks for a password.
        Some(K::Pty) => f.pty_hidden.unwrap_or(false) || prompt,
        Some(K::Telnet) => prompt || (f.remote_echo && f.login_active),
        _ => prompt,
    }
}

fn secret_words(line: &[u8]) -> bool {
    let l = line.to_ascii_lowercase();
    ["password", "passphrase", "passcode", "passwd"]
        .iter()
        .any(|w| l.windows(w.len()).any(|x| x == w.as_bytes()))
}

impl InputGate {
    /// A log was started: the next hidden stretch gets its own marker in it. The unfinished output
    /// line is kept: the gate sees all output, and a prompt on screen still asks for what it asks.
    pub fn reset(&self) {
        self.stretch.store(false, Ordering::SeqCst);
    }

    /// Session output goes by: remember the unfinished last line. Runs for every chunk of every
    /// session, so it looks at no more than the end of the chunk: one scan back to the last line
    /// break, and at most [`TAIL_MAX`] bytes copied.
    pub fn output(&self, bytes: &[u8]) {
        let mut t = lock(&self.tail);
        let rest = match bytes.iter().rposition(|b| matches!(b, b'\n' | b'\r')) {
            Some(i) => {
                t.clear();
                &bytes[i + 1..]
            }
            None => bytes,
        };
        let rest = &rest[rest.len().saturating_sub(TAIL_MAX)..];
        t.extend_from_slice(rest);
        if t.len() > TAIL_MAX {
            let cut = t.len() - TAIL_MAX;
            t.drain(..cut);
        }
    }

    /// Does the unfinished output line ask for a password?
    pub fn awaiting_secret(&self) -> bool {
        secret_words(&lock(&self.tail))
    }

    /// Is what is typed now hidden (a password)? No side effects: the rule [`InputGate::decide`]
    /// uses, also asked by broadcast typing before it passes a keystroke on.
    pub fn is_hidden(&self, f: &Facts) -> bool {
        hidden_by(self.awaiting_secret(), f)
    }

    /// Should this typed chunk be recorded?
    pub fn decide(&self, data: &[u8], f: &Facts) -> Decision {
        let hidden = hidden_by(self.awaiting_secret(), f);
        // The line ends: the next prompt is a new one.
        let ends = data
            .iter()
            .any(|b| matches!(b, b'\r' | b'\n' | 0x03 | 0x04));
        if ends {
            lock(&self.tail).clear();
        }
        if hidden {
            // A hidden line is one stretch: the next hidden line (a second password attempt)
            // gets its own marker even when nothing was logged in between.
            let first = !self.stretch.swap(!ends, Ordering::SeqCst);
            Decision::Hidden { first }
        } else {
            self.stretch.store(false, Ordering::SeqCst);
            Decision::Log
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::stream::SessionKind as K;

    fn facts(kind: K) -> Facts {
        Facts {
            kind: Some(kind),
            ..Default::default()
        }
    }

    #[test]
    fn a_local_pty_hides_when_the_terminal_says_so() {
        let g = InputGate::default();
        let mut f = facts(K::Pty);
        f.pty_hidden = Some(false);
        g.output(b"$ ");
        assert_eq!(g.decide(b"x", &f), Decision::Log, "the terminal shows it");
        f.pty_hidden = Some(true);
        assert_eq!(g.decide(b"s", &f), Decision::Hidden { first: true });
        assert_eq!(g.decide(b"e", &f), Decision::Hidden { first: false });
        assert_eq!(g.decide(b"\r", &f), Decision::Hidden { first: false });
        f.pty_hidden = Some(false);
        assert_eq!(g.decide(b"ls", &f), Decision::Log);
        f.pty_hidden = Some(true);
        assert_eq!(
            g.decide(b"p", &f),
            Decision::Hidden { first: true },
            "a new stretch gets its own marker"
        );
    }

    #[test]
    fn a_raw_mode_pty_still_hides_after_a_password_prompt() {
        // tmux, screen, `script`, ssh to another host: the local pty reports "not hidden".
        let g = InputGate::default();
        let mut f = facts(K::Pty);
        f.pty_hidden = Some(false);
        g.output(b"Password: ");
        assert_eq!(g.decide(b"hunter2", &f), Decision::Hidden { first: true });
        assert_eq!(g.decide(b"\r", &f), Decision::Hidden { first: false });
        g.output(b"\r\n$ ");
        assert_eq!(g.decide(b"ls\r", &f), Decision::Log);
        g.output(b"\r\nEnter passphrase for key: ");
        assert_eq!(g.decide(b"abc\r", &f), Decision::Hidden { first: true });
        g.output(b"\r\n[sudo] password for me: ");
        assert_eq!(g.decide(b"zzz", &f), Decision::Hidden { first: true });
    }

    #[test]
    fn a_local_pty_with_unknown_settings_falls_back_to_the_prompt_text() {
        let g = InputGate::default();
        let f = facts(K::Pty);
        g.output(b"$ ");
        assert_eq!(g.decide(b"ls\r", &f), Decision::Log);
        g.output(b"\r\n[sudo] password for me: ");
        assert_eq!(g.decide(b"hunter2", &f), Decision::Hidden { first: true });
        assert_eq!(g.decide(b"\r", &f), Decision::Hidden { first: false });
        assert_eq!(
            g.decide(b"whoami\r", &f),
            Decision::Log,
            "the prompt is gone"
        );
    }

    #[test]
    fn ssh_and_serial_use_the_prompt_text() {
        for k in [K::Ssh, K::Serial] {
            let g = InputGate::default();
            let f = facts(k);
            g.output(b"login: ");
            assert_eq!(g.decide(b"root\r", &f), Decision::Log);
            g.output(b"\r\nPassw");
            g.output(b"ord: ");
            assert_eq!(g.decide(b"toor", &f), Decision::Hidden { first: true });
            assert_eq!(g.decide(b"\r", &f), Decision::Hidden { first: false });
            g.output(b"\r\n# ");
            assert_eq!(g.decide(b"id\r", &f), Decision::Log);
        }
    }

    #[test]
    fn a_prompt_in_the_middle_of_a_line_of_text_still_counts_until_the_line_ends() {
        let g = InputGate::default();
        let f = facts(K::Ssh);
        g.output(b"Enter passphrase for key '/home/me/.ssh/id': ");
        assert_eq!(g.decide(b"x", &f), Decision::Hidden { first: true });
        // The server echoes asterisks: still the same line.
        g.output(b"*");
        assert_eq!(g.decide(b"y", &f), Decision::Hidden { first: false });
        // Ctrl+C abandons the prompt.
        assert_eq!(g.decide(&[3], &f), Decision::Hidden { first: false });
        assert_eq!(g.decide(b"ls", &f), Decision::Log);
    }

    #[test]
    fn telnet_hides_input_during_login_automation_with_the_server_echoing() {
        let g = InputGate::default();
        let mut f = facts(K::Telnet);
        f.remote_echo = true;
        f.login_active = true;
        assert_eq!(g.decide(b"admin", &f), Decision::Hidden { first: true });
        f.login_active = false;
        assert_eq!(g.decide(b"ls", &f), Decision::Log);
        // Without a login script the prompt text decides.
        f.remote_echo = false;
        g.output(b"\r\nPassword: ");
        assert_eq!(g.decide(b"pw", &f), Decision::Hidden { first: true });
    }

    #[test]
    fn long_output_keeps_only_the_last_line() {
        let g = InputGate::default();
        g.output(b"password\n");
        g.output(&vec![b'x'; 10_000]);
        assert!(!g.awaiting_secret());
        g.output(b"\nlogin password: ");
        assert!(g.awaiting_secret());
        g.reset();
        assert!(
            g.awaiting_secret(),
            "a new log does not forget the prompt on screen"
        );
    }

    #[test]
    fn is_hidden_gives_the_decision_without_changing_anything() {
        let g = InputGate::default();
        let mut f = facts(K::Pty);
        assert!(!g.is_hidden(&f));
        f.pty_hidden = Some(true);
        assert!(g.is_hidden(&f));
        // Asking does not end the line or start a stretch: the next decide is still the first.
        assert!(g.is_hidden(&f));
        assert_eq!(g.decide(b"pw", &f), Decision::Hidden { first: true });
        // A password prompt in the output counts, with the terminal not saying hidden.
        let g = InputGate::default();
        let f = facts(K::Pty);
        g.output(b"[sudo] password for me: ");
        assert!(g.is_hidden(&f));
        assert!(g.is_hidden(&f), "asking twice does not clear the prompt");
        g.decide(b"\r", &f);
        assert!(!g.is_hidden(&f));
    }
}
