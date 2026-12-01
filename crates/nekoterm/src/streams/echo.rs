//! Local echo for telnet.
//!
//! A telnet server that has not taken over echo (RFC 857: it never sent `WILL ECHO`) does not show
//! what the user types, so NekoTerm does. The model is the smaller of the two options: character at a
//! time. Every typed printable character is drawn at once and sent at once (the server sees the same
//! stream it would see from a raw terminal); Backspace erases only what was typed on this line since the
//! server last wrote anything; Enter draws a line break. There is no line buffer to get out of step
//! with the server's own line editing.
//!
//! When the server does take over echo (`StateChanged(Negotiated)` with `remote_echo`), nothing is
//! echoed. The login automation's answers never come through here (they are written by the engine), so
//! a saved password is never drawn; and typed text at a prompt that looks like a password prompt is not
//! drawn either, with a notice that the server is not hiding input.

use nekoterm_core::stream::StateChange;
use nekoterm_core::telnet::LoginState;

/// What typing produced besides the bytes sent to the server.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Typed {
    /// Bytes to draw locally (never logged as output).
    pub echo: Vec<u8>,
    /// A message from NekoTerm itself, for the notice bar.
    pub notice: Option<String>,
}

pub const NOT_HIDING: &str = "The server did not take over echo, so it is not hiding what you type at this password prompt. NekoTerm does not draw it either, but the server and the network see it in clear text.";
pub const NOT_HIDING_LOGIN: &str =
    "The server did not take over echo, so it may show the saved password as it is sent.";

#[derive(Debug, Default)]
pub struct LocalEcho {
    /// The server echoes (`WILL ECHO` accepted).
    remote: bool,
    /// The login automation is writing an answer.
    login_sending: bool,
    /// Characters drawn on this line since the server last wrote.
    col: usize,
    /// The last (unfinished) line the server wrote.
    tail: Vec<u8>,
    /// `tail` looks like a password prompt.
    at_password: bool,
    /// The password notice was given for this prompt.
    told: bool,
}

impl LocalEcho {
    /// Echo is being drawn locally now.
    pub fn is_local(&self) -> bool {
        !self.remote && !self.login_sending
    }

    /// A state change from the session; may produce a notice.
    pub fn on_state(&mut self, ch: &StateChange) -> Option<String> {
        match ch {
            StateChange::Connecting | StateChange::Connected => {
                *self = LocalEcho::default();
                None
            }
            StateChange::Negotiated(n) => {
                self.remote = n.remote_echo;
                None
            }
            StateChange::Login(l) => {
                self.login_sending = *l == LoginState::Sending;
                // Only the password step, and only when the answer really goes out while the server
                // is not echoing (the engine withholds it otherwise): the user-name step is not a secret.
                (self.login_sending && !self.remote && self.at_password)
                    .then(|| NOT_HIDING_LOGIN.to_string())
            }
            _ => None,
        }
    }

    /// Output from the server: it owns the line now.
    pub fn on_output(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.col = 0;
        self.tail.extend_from_slice(data);
        if let Some(i) = self.tail.iter().rposition(|b| *b == b'\n' || *b == b'\r') {
            self.tail.drain(..=i);
        }
        if self.tail.len() > 200 {
            let cut = self.tail.len() - 200;
            self.tail.drain(..cut);
        }
        let new = looks_like_password_prompt(&self.tail);
        if new != self.at_password {
            self.told = false;
        }
        self.at_password = new;
    }

    /// What the user typed (keys, text, paste), already accepted for sending.
    pub fn typed(&mut self, data: &[u8]) -> Typed {
        let mut out = Typed::default();
        if !self.is_local() {
            // The server echoes, or an answer is being sent: nothing is drawn. Backspace and Enter
            // still reset the line bookkeeping.
            self.col = 0;
            return out;
        }
        let mut i = 0;
        while i < data.len() {
            let b = data[i];
            i += 1;
            match b {
                0x1b => i = skip_escape(data, i),
                b'\r' | b'\n' => {
                    out.echo.extend_from_slice(b"\r\n");
                    self.col = 0;
                    self.at_password = false;
                    self.tail.clear();
                    self.told = false;
                    // CR LF typed together is one line break.
                    if b == b'\r' && data.get(i) == Some(&b'\n') {
                        i += 1;
                    }
                }
                0x7f | 0x08 => {
                    if self.col > 0 {
                        out.echo.extend_from_slice(b"\x08 \x08");
                        self.col -= 1;
                    }
                }
                // Ctrl+U: kill the line typed so far.
                0x15 => {
                    for _ in 0..self.col {
                        out.echo.extend_from_slice(b"\x08 \x08");
                    }
                    self.col = 0;
                }
                0x00..=0x1f => {}
                _ => {
                    if self.at_password {
                        if !self.told {
                            self.told = true;
                            out.notice = Some(NOT_HIDING.to_string());
                        }
                        continue;
                    }
                    out.echo.push(b);
                    if b < 0x80 || b & 0xc0 != 0x80 {
                        self.col += 1;
                    }
                }
            }
        }
        out
    }
}

/// Skip the escape sequence whose ESC was just consumed; `i` is the index after it.
fn skip_escape(data: &[u8], i: usize) -> usize {
    match data.get(i) {
        Some(b'[') => {
            let mut j = i + 1;
            while j < data.len() && !(0x40..=0x7e).contains(&data[j]) {
                j += 1;
            }
            (j + 1).min(data.len())
        }
        // SS3 (`ESC O x`: F1..F4, application-mode arrows): the O and one more byte.
        Some(b'O') => (i + 2).min(data.len()),
        // An Alt chord: ESC and one character (a multi-byte character counts as one).
        Some(&b) => {
            let width = match b {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 1,
            };
            (i + width).min(data.len())
        }
        None => i,
    }
}

/// Strip ANSI CSI, OSC, and 2-byte ESC sequences so styled prompts (e.g.
/// `\x1b[1mPassword: \x1b[0m` or `Password: \x1b[K`) are still recognised as password prompts.
fn strip_ansi(tail: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(tail.len());
    let mut i = 0;
    while i < tail.len() {
        if tail[i] != 0x1b {
            out.push(tail[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= tail.len() {
            break;
        }
        match tail[i] {
            b'[' => {
                // CSI: ESC [ <param/intermediate 0x20..=0x3f>* <final 0x40..=0x7e>
                i += 1;
                while i < tail.len() && !(0x40..=0x7e).contains(&tail[i]) {
                    i += 1;
                }
                if i < tail.len() {
                    i += 1;
                }
            }
            b']' => {
                // OSC: ESC ] ... (BEL | ESC \)
                i += 1;
                while i < tail.len() {
                    if tail[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if tail[i] == 0x1b && i + 1 < tail.len() && tail[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            _ => {
                // 2-byte ESC sequence.
                i += 1;
            }
        }
    }
    out
}

/// `Password:`, `password for bob:`, `Enter passphrase?`: the last thing the server wrote asks for a secret.
pub fn looks_like_password_prompt(tail: &[u8]) -> bool {
    let clean = strip_ansi(tail);
    let text: String = clean
        .iter()
        .filter(|b| (0x20..0x7f).contains(*b))
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    let t = text.trim_end();
    (t.ends_with(':') || t.ends_with('?'))
        && ["password", "passphrase", "passcode"]
            .iter()
            .any(|w| t.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::telnet::Negotiated;

    fn neg(remote: bool) -> StateChange {
        StateChange::Negotiated(Negotiated {
            remote_echo: remote,
            binary_rx: false,
            binary_tx: false,
            naws: false,
            ttype: false,
            sga: false,
            negotiation_dropped: 0,
            negotiation_timeouts: 0,
        })
    }

    #[test]
    fn typing_is_drawn_when_the_server_does_not_echo() {
        let mut e = LocalEcho::default();
        assert!(e.is_local());
        assert_eq!(e.typed(b"ls -l").echo, b"ls -l");
        assert_eq!(e.typed(b"\x7f\x7f").echo, b"\x08 \x08\x08 \x08");
        assert_eq!(e.typed(b"\r").echo, b"\r\n");
    }

    #[test]
    fn backspace_never_erases_what_the_server_wrote() {
        let mut e = LocalEcho::default();
        e.on_output(b"login: ");
        assert_eq!(e.typed(b"\x7f").echo, b"");
        e.typed(b"ab");
        // The server writes something: the line is its again.
        e.on_output(b"\r\nnew prompt> ");
        assert_eq!(e.typed(b"\x7f").echo, b"");
        assert_eq!(e.typed(b"x\x7f").echo, b"x\x08 \x08");
    }

    #[test]
    fn nothing_is_drawn_once_the_server_echoes_and_drawing_resumes_if_it_stops() {
        let mut e = LocalEcho::default();
        e.on_state(&neg(true));
        assert!(!e.is_local());
        assert_eq!(e.typed(b"abc").echo, b"");
        e.on_state(&neg(false));
        assert_eq!(e.typed(b"abc").echo, b"abc");
    }

    #[test]
    fn keys_and_control_characters_are_not_drawn() {
        let mut e = LocalEcho::default();
        assert_eq!(e.typed(b"\x1b[A").echo, b"", "an arrow key");
        assert_eq!(e.typed(b"\x1bOP").echo, b"", "F1");
        assert_eq!(e.typed(b"\x03\x04\t").echo, b"", "Ctrl+C, Ctrl+D, Tab");
        assert_eq!(e.typed(b"a\x1b[1;5Cb").echo, b"ab");
        assert_eq!(e.typed("é".as_bytes()).echo, "é".as_bytes());
        assert_eq!(
            e.typed(b"\x7f").echo,
            b"\x08 \x08",
            "one character, two bytes"
        );
        e.typed(b"\r");
        assert_eq!(e.typed(b"abc\x15").echo, b"abc\x08 \x08\x08 \x08\x08 \x08");
        assert_eq!(e.typed(b"\r\n").echo, b"\r\n", "CR LF is one line break");
    }

    #[test]
    fn escape_prefixed_input_is_skipped_by_its_own_length() {
        let mut e = LocalEcho::default();
        // An Alt chord (ESC + one byte) followed by more keys: only the chord is skipped.
        assert_eq!(e.typed(b"\x1bbxy").echo, b"xy");
        assert_eq!(
            e.typed("\x1b\u{e9}z".as_bytes()).echo,
            b"z",
            "Alt + a multi-byte character"
        );
        // SS3 and CSI sequences are skipped whole.
        assert_eq!(e.typed(b"\x1bOPab").echo, b"ab");
        assert_eq!(e.typed(b"\x1b[1;5Cab").echo, b"ab");
        assert_eq!(e.typed(b"\x1b[Aa\x1b[Bb").echo, b"ab");
        // A lone ESC at the end of the chunk, and ESC ESC.
        assert_eq!(e.typed(b"a\x1b").echo, b"a");
        assert_eq!(e.typed(b"\x1b\x1bq").echo, b"q");
    }

    #[test]
    fn the_login_answer_is_never_drawn_and_unhidden_sending_is_announced() {
        let mut e = LocalEcho::default();
        // The user-name step: no warning.
        e.on_output(b"login: ");
        assert_eq!(e.on_state(&StateChange::Login(LoginState::Sending)), None);
        e.on_state(&StateChange::Login(LoginState::Waiting));
        e.on_output(b"\r\nPassword: ");
        let n = e.on_state(&StateChange::Login(LoginState::Sending));
        assert_eq!(n.as_deref(), Some(NOT_HIDING_LOGIN));
        assert!(!e.is_local());
        assert_eq!(e.typed(b"x").echo, b"");
        e.on_state(&StateChange::Login(LoginState::Done));
        assert!(e.is_local());
        // With the server echoing there is nothing to warn about.
        let mut e = LocalEcho::default();
        e.on_state(&neg(true));
        e.on_output(b"Password: ");
        assert_eq!(e.on_state(&StateChange::Login(LoginState::Sending)), None);
    }

    #[test]
    fn a_password_prompt_without_server_echo_draws_nothing_and_says_so_once() {
        let mut e = LocalEcho::default();
        e.on_output(b"\r\nlogin: bob\r\nPassword: ");
        let t = e.typed(b"hunter2");
        assert_eq!(t.echo, b"");
        assert_eq!(t.notice.as_deref(), Some(NOT_HIDING));
        assert_eq!(e.typed(b"more").notice, None, "once per prompt");
        e.typed(b"\r");
        e.on_output(b"Last login: today\r\n$ ");
        assert_eq!(e.typed(b"ls").echo, b"ls");
    }

    #[test]
    fn password_prompts_are_recognised_across_chunks_and_not_over_eagerly() {
        assert!(looks_like_password_prompt(b"Password: "));
        assert!(looks_like_password_prompt(b"bob's password:"));
        assert!(looks_like_password_prompt(b"Enter PASSPHRASE?  "));
        assert!(!looks_like_password_prompt(b"password changed"));
        assert!(!looks_like_password_prompt(b"$ "));
        let mut e = LocalEcho::default();
        e.on_output(b"Pass");
        e.on_output(b"word:");
        assert!(e.at_password);
        e.on_output(b" ok\r\n$ ");
        assert!(!e.at_password);
    }

    #[test]
    fn looks_like_password_prompt_ignores_ansi_escape_sequences() {
        assert!(looks_like_password_prompt(b"\x1b[1mPassword: \x1b[0m"));
        assert!(looks_like_password_prompt(b"Password: \x1b[K"));
        assert!(looks_like_password_prompt(
            b"\x1b]0;router\x07\x1b[33mEnter passphrase?\x1b[0m "
        ));
        let mut e = LocalEcho::default();
        e.on_output(b"\x1b[1mPassword: \x1b[0m");
        let t = e.typed(b"s3cr3t");
        assert!(
            t.echo.is_empty(),
            "styled password prompt must suppress local echo"
        );
    }
}
