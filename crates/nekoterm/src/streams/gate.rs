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
    tail: Mutex<Tail>,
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

/// Position on the unfinished output line captured *before* sending input to the session, so
/// post-send [`InputGate::commit_at`] / [`InputGate::typed_at`] cannot wipe a new line (such as a
/// fast `Password: ` prompt) that arrived between send and commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineSnap {
    line_gen: u64,
    line_len: usize,
}

impl InputGate {
    /// A log was started: the next hidden stretch gets its own marker in it. The unfinished output
    /// line is kept: the gate sees all output, and a prompt on screen still asks for what it asks.
    pub fn reset(&self) {
        self.stretch.store(false, Ordering::SeqCst);
    }

    /// Snapshot the current unfinished output line before sending input to the session.
    pub fn snapshot(&self) -> LineSnap {
        let t = lock(&self.tail);
        LineSnap {
            line_gen: t.line_gen,
            line_len: t.line.len(),
        }
    }

    /// Session output goes by: remember the unfinished last line, as printed text (escape
    /// sequences, window titles and directory reports are not text), and where the shell's prompt
    /// marks say it is.
    pub fn output(&self, bytes: &[u8]) {
        lock(&self.tail).feed(bytes);
    }

    /// The user typed `data` (keys, a paste) when the unfinished output line was at `snap`.
    /// A line break, Ctrl+C or Ctrl+D answers that prompt only if no newer output line has arrived
    /// since `snap`. Printable text marks where typing began on that same line; pure control
    /// chords and escape sequences (Ctrl+B, arrows, etc.) do not arm `typed_at`.
    pub fn typed_at(&self, data: &[u8], snap: LineSnap) {
        let mut t = lock(&self.tail);
        if t.line_gen != snap.line_gen {
            return;
        }
        if data
            .iter()
            .any(|b| matches!(b, b'\r' | b'\n' | 0x03 | 0x04))
        {
            if t.at_prompt || t.after_b {
                t.prompt_ended_unmarked = true;
            }
            t.at_prompt = false;
            t.after_b = false;
            t.new_line();
        } else if t.typed_at.is_none() && has_printable_input(data) {
            t.typed_at = Some(snap.line_len.min(t.line.len()));
        }
    }

    /// The user typed `data` (keys, a paste) against the current line.
    #[cfg(test)]
    pub fn typed(&self, data: &[u8]) {
        let snap = self.snapshot();
        self.typed_at(data, snap);
    }

    /// Does the unfinished output line ask for a password? Only text a program printed counts:
    /// with prompt marks, nothing between the start of a prompt (A) and the start of a command's
    /// output (C), which is the shell's prompt and the command line being edited; never what was
    /// printed after the user started typing on the line (the echo).
    pub fn awaiting_secret(&self) -> bool {
        let t = lock(&self.tail);
        if t.command_seen && t.at_prompt {
            return false;
        }
        let end = t.typed_at.unwrap_or(t.line.len()).min(t.line.len());
        secret_words(&t.line[..end])
    }

    /// Is what is typed now hidden (a password)? No side effects: the rule [`InputGate::decide`]
    /// uses (echo off, or a prompt that asks for a password). The paste question asks it too.
    pub fn is_hidden(&self, f: &Facts) -> bool {
        hidden_by(self.awaiting_secret(), f)
    }

    /// Does the terminal itself hide what is typed (echo off)? The prompt text is not asked: this
    /// is what broadcast typing goes by, where a wrong "yes" drops keys from other panes.
    pub fn echo_off(&self, f: &Facts) -> bool {
        hidden_by(false, f)
    }

    /// Commit a previously peeked `hidden` decision once the session has accepted `data`, using the
    /// line snapshot taken before sending so a newly arrived output line is never cleared.
    pub fn commit_at(&self, hidden: bool, data: &[u8], snap: LineSnap) -> Decision {
        // The line ends: the next prompt is a new one.
        let ends = data
            .iter()
            .any(|b| matches!(b, b'\r' | b'\n' | 0x03 | 0x04));
        self.typed_at(data, snap);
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

    /// Should this typed chunk be recorded? Also forgets the line as [`InputGate::typed`] does.
    #[cfg(test)]
    pub fn decide(&self, data: &[u8], f: &Facts) -> Decision {
        let snap = self.snapshot();
        let hidden = self.is_hidden(f);
        self.commit_at(hidden, data, snap)
    }
}

/// Returns `true` if `data` contains any printable character outside terminal escape sequences
/// (CSI, OSC, DCS/SOS/PM/APC, SS3, or single-byte ESC chords). Pure control chords (such as
/// Ctrl+B) and navigation/function-key escape sequences return `false`.
fn has_printable_input(data: &[u8]) -> bool {
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if b == 0x1b {
            i += 1;
            if i >= data.len() {
                break;
            }
            match data[i] {
                b'[' => {
                    i += 1;
                    while i < data.len() {
                        let cb = data[i];
                        i += 1;
                        if (0x40..=0x7e).contains(&cb) {
                            break;
                        }
                    }
                }
                b']' | b'P' | b'X' | b'^' | b'_' => {
                    i += 1;
                    while i < data.len() {
                        if data[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if data[i] == 0x1b && i + 1 < data.len() && data[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                b'O' => {
                    // SS3 sequence: ESC O <final>
                    i = (i + 2).min(data.len());
                }
                _ => {
                    i += 1;
                }
            }
            continue;
        }
        if b >= 0x20 && b != 0x7f {
            return true;
        }
        i += 1;
    }
    false
}

/// Where the reader of the output is inside an escape sequence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Read {
    #[default]
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    /// DCS, SOS, PM, APC: a string up to ST.
    Str,
    StrEscape,
}

/// The unfinished output line and what the reader knows about it.
#[derive(Debug, Default)]
struct Tail {
    /// The unfinished printed text of the unfinished line (at most [`TAIL_MAX`] bytes, the end of it).
    line: Vec<u8>,
    esc: Read,
    /// First numeric parameter of the CSI being read, whether digits were seen, whether `;`/`:`
    /// has appeared, and whether a private/intermediate prefix byte appeared.
    csi_param: u16,
    csi_has_param: bool,
    csi_sep: bool,
    csi_private: bool,
    /// The start of the OSC being read (enough to tell an OSC 133 mark).
    osc: Vec<u8>,
    /// A command-output mark (OSC 133 C) arrived: the marks tell prompt from output. A shell that
    /// sends prompts but never C (PowerShell without PSReadLine) is read as if it sent no marks.
    command_seen: bool,
    /// Between a prompt's start (A or B) and a command's output (C): the shell's own prompt and
    /// the command line being edited.
    at_prompt: bool,
    /// `133;B` (command input start) arrived for the current prompt without an intervening
    /// `133;C`/`133;D`.
    after_b: bool,
    /// An open prompt ended via Enter/Ctrl-C/Ctrl-D or an output linefeed after `133;B` without
    /// `133;C`/`133;D`. If a new `133;A` arrives while still set, the active shell does not emit
    /// command marks and `command_seen` is reset.
    prompt_ended_unmarked: bool,
    /// The length of `line` when the user started typing on it: the rest is echo.
    typed_at: Option<usize>,
    /// Incremented every time a new line starts, so a post-send commit never clears a newer line.
    line_gen: u64,
}

impl Tail {
    fn new_line(&mut self) {
        self.line.clear();
        self.typed_at = None;
        self.line_gen = self.line_gen.wrapping_add(1);
    }

    #[inline]
    fn is_kept(b: u8) -> bool {
        !(b < 0x20 && b != b'\t' || b == 0x7f)
    }

    /// Append a slice known to contain no ESC (`0x1b`), `\n`, or `\r`.
    fn push_plain(&mut self, slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        let mut tail = slice;
        if slice.len() >= 2 * TAIL_MAX {
            let mut kept = 0usize;
            for (idx, &b) in slice.iter().enumerate().rev() {
                if Self::is_kept(b) {
                    kept += 1;
                    if kept == 2 * TAIL_MAX {
                        self.line.clear();
                        if self.typed_at.is_some() {
                            self.typed_at = Some(0);
                        }
                        tail = &slice[idx..];
                        break;
                    }
                }
            }
        }
        if tail.iter().all(|&b| Self::is_kept(b)) {
            self.line.extend_from_slice(tail);
        } else {
            for &b in tail {
                if Self::is_kept(b) {
                    self.line.push(b);
                }
            }
        }
        if self.line.len() > 2 * TAIL_MAX {
            let cut = self.line.len() - TAIL_MAX;
            self.line.drain(..cut);
            self.typed_at = self.typed_at.map(|t| t.saturating_sub(cut));
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // Fast path: plain output (no ESC) skips straight to the last line break.
        if self.esc == Read::Ground && memchr::memchr(0x1b, bytes).is_none() {
            let tail = match memchr::memrchr2(b'\n', b'\r', bytes) {
                Some(nl) => {
                    if self.after_b && memchr::memchr(b'\n', &bytes[..=nl]).is_some() {
                        self.prompt_ended_unmarked = true;
                    }
                    self.new_line();
                    &bytes[nl + 1..]
                }
                None => bytes,
            };
            self.push_plain(tail);
            return;
        }
        let mut i = 0;
        while i < bytes.len() {
            match self.esc {
                Read::Ground => match memchr::memchr3(0x1b, b'\n', b'\r', &bytes[i..]) {
                    None => {
                        self.push_plain(&bytes[i..]);
                        break;
                    }
                    Some(off) => {
                        self.push_plain(&bytes[i..i + off]);
                        let hit = bytes[i + off];
                        i += off + 1;
                        if hit == 0x1b {
                            self.esc = Read::Escape;
                        } else {
                            if hit == b'\n' && self.after_b {
                                self.prompt_ended_unmarked = true;
                            }
                            self.new_line();
                        }
                    }
                },
                Read::Escape => {
                    let b = bytes[i];
                    i += 1;
                    self.esc = match b {
                        b'[' => {
                            self.csi_param = 0;
                            self.csi_has_param = false;
                            self.csi_sep = false;
                            self.csi_private = false;
                            Read::Csi
                        }
                        b']' => {
                            self.osc.clear();
                            Read::Osc
                        }
                        b'P' | b'X' | b'^' | b'_' => Read::Str,
                        0x1b => Read::Escape,
                        _ => Read::Ground,
                    };
                }
                Read::Csi => {
                    let b = bytes[i];
                    i += 1;
                    self.esc = match b {
                        0x40..=0x7e => {
                            let clear_line = match b {
                                b'H' | b'f' | b'G' | b'A' | b'B' | b'E' | b'F' | b'd' => true,
                                b'J' | b'K' => {
                                    !self.csi_private
                                        && self.csi_has_param
                                        && matches!(self.csi_param, 1..=3)
                                }
                                _ => false,
                            };
                            if clear_line {
                                self.new_line();
                            }
                            Read::Ground
                        }
                        b'0'..=b'9' => {
                            if !self.csi_private && !self.csi_sep {
                                self.csi_has_param = true;
                                self.csi_param = self
                                    .csi_param
                                    .saturating_mul(10)
                                    .saturating_add(u16::from(b - b'0'));
                            }
                            Read::Csi
                        }
                        b';' | b':' => {
                            self.csi_sep = true;
                            Read::Csi
                        }
                        0x3c..=0x3f | 0x20..=0x2f => {
                            self.csi_private = true;
                            Read::Csi
                        }
                        0x1b => Read::Escape,
                        _ => Read::Csi,
                    };
                }
                Read::Osc => match memchr::memchr2(0x07, 0x1b, &bytes[i..]) {
                    None => {
                        let take = (8 - self.osc.len()).min(bytes.len() - i);
                        self.osc.extend_from_slice(&bytes[i..i + take]);
                        break;
                    }
                    Some(off) => {
                        let take = (8 - self.osc.len()).min(off);
                        self.osc.extend_from_slice(&bytes[i..i + take]);
                        let hit = bytes[i + off];
                        i += off + 1;
                        if hit == 0x07 {
                            self.end_osc();
                            self.esc = Read::Ground;
                        } else {
                            self.esc = Read::OscEscape;
                        }
                    }
                },
                Read::OscEscape => {
                    let b = bytes[i];
                    i += 1;
                    self.end_osc();
                    self.esc = if b == b'\\' {
                        Read::Ground
                    } else {
                        Read::Escape
                    };
                }
                Read::Str => match memchr::memchr(0x1b, &bytes[i..]) {
                    None => break,
                    Some(off) => {
                        i += off + 1;
                        self.esc = Read::StrEscape;
                    }
                },
                Read::StrEscape => {
                    let b = bytes[i];
                    i += 1;
                    self.esc = if b == b'\\' { Read::Ground } else { Read::Str };
                }
            }
        }
    }

    /// An OSC ended: a prompt mark moves the reader between the prompt and a command's output.
    fn end_osc(&mut self) {
        let Some(kind) = self.osc.strip_prefix(b"133;").and_then(|r| r.first()) else {
            return;
        };

        match kind {
            b'A' => {
                if self.prompt_ended_unmarked {
                    self.command_seen = false;
                }
                self.at_prompt = true;
                self.after_b = false;
                self.prompt_ended_unmarked = false;
                self.new_line();
            }
            b'B' => {
                self.at_prompt = true;
                self.after_b = true;
                self.new_line();
            }
            b'C' => {
                self.command_seen = true;
                self.at_prompt = false;
                self.after_b = false;
                self.prompt_ended_unmarked = false;
                self.new_line();
            }
            b'D' => {
                self.at_prompt = false;
                self.after_b = false;
                self.prompt_ended_unmarked = false;
            }
            _ => {}
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_sequences_and_titles_are_not_prompt_text() {
        // Review of the rc.4 polish: with all output fed to the gate, "password" in a window
        // title (OSC 0) or a directory report (OSC 7) made every pane look like a password prompt.
        let g = InputGate::default();
        g.output(b"\x1b]0;~/.password-store\x07\x1b]7;file://h/home/u/.password-store\x07$ ");
        assert!(
            !g.awaiting_secret(),
            "title and directory are not printed text"
        );
        g.output(b"\r\n\x1b[1mPass\x1b[0mword: ");
        assert!(g.awaiting_secret(), "a styled prompt is still a prompt");
    }

    #[test]
    fn with_prompt_marks_only_a_commands_own_output_counts() {
        // The shell's prompt (a path, a git branch named "password-reset") and the command line
        // the user is editing are not a program asking for a password.
        let g = InputGate::default();
        // The shell has shown that it marks a command's output (C) once already.
        g.output(b"\x1b]133;A\x07$ \x1b]133;B\x07true\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
        g.output(b"\x1b]133;A\x07~/password-reset $ \x1b]133;B\x07");
        assert!(!g.awaiting_secret(), "the prompt");
        g.output(b"echo password");
        assert!(!g.awaiting_secret(), "the command line being typed");
        g.output(b"\r\n\x1b]133;C\x07[sudo] password for me: ");
        assert!(g.awaiting_secret(), "sudo, after the command started");
        g.output(b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07password $ ");
        assert!(!g.awaiting_secret(), "the next prompt");
    }

    #[test]
    fn a_shell_that_never_marks_output_is_read_by_its_text() {
        // PowerShell without PSReadLine sends A and B but never C: a program it runs prints after
        // the B of its prompt, so the marks cannot tell prompt from output. The text decides.
        let g = InputGate::default();
        g.output(b"\x1b]133;A\x07PS> \x1b]133;B\x07");
        g.typed(b"Read-Host -AsSecureString Password\r");
        g.output(b"\r\nPassword: ");
        assert!(g.awaiting_secret());
    }

    #[test]
    fn echo_of_typing_is_not_a_prompt_and_enter_forgets_the_line_without_a_log() {
        let g = InputGate::default();
        g.output(b"Name: ");
        g.typed(b"p");
        g.output(b"password");
        assert!(
            !g.awaiting_secret(),
            "what the user typed came back as echo"
        );
        g.typed(b"\r");
        g.output(b"\r\nPassword: ");
        assert!(g.awaiting_secret());
        // Answered (no session log: only `typed` runs): the prompt is gone at once.
        g.typed(b"hunter2\r");
        assert!(!g.awaiting_secret(), "Enter answered the prompt");
    }

    #[test]
    fn broadcast_goes_by_echo_off_only() {
        // A prompt text is only a hint for the paste question; broadcast drops keys from other
        // panes on a "yes", so it asks the terminal's echo flag alone.
        use nekoterm_core::stream::SessionKind as K;
        let g = InputGate::default();
        g.output(b"Password: ");
        let mut f = Facts {
            kind: Some(K::Ssh),
            ..Default::default()
        };
        assert!(g.is_hidden(&f), "the paste question sees the prompt");
        assert!(!g.echo_off(&f), "broadcast does not");
        f.kind = Some(K::Pty);
        f.pty_hidden = Some(true);
        assert!(g.echo_off(&f));
    }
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

    #[test]
    fn fast_password_prompt_arriving_before_commit_is_not_wiped_by_enter() {
        let g = InputGate::default();
        let f = facts(K::Ssh);
        g.output(b"login: alice");
        let snap = g.snapshot();
        let hidden = g.is_hidden(&f);
        assert!(!hidden);
        // Remote responds immediately with the password prompt before `commit_at` runs.
        g.output(b"\r\nPassword: ");
        assert_eq!(g.commit_at(hidden, b"\r", snap), Decision::Log);
        assert!(
            g.awaiting_secret(),
            "commit_at for the previous line's Enter must not wipe the newly arrived password prompt"
        );
        let snap2 = g.snapshot();
        let hidden2 = g.is_hidden(&f);
        assert!(hidden2);
        assert_eq!(
            g.commit_at(hidden2, b"secret\r", snap2),
            Decision::Hidden { first: true }
        );
    }

    #[test]
    fn fast_path_handles_bulk_newlines_lone_cr_and_utf8() {
        let g = InputGate::default();
        // Bulk plain output with many lines ending in a prompt.
        let mut bulk = b"line one\npassword\n".repeat(500);
        bulk.extend_from_slice(b"Password: ");
        g.output(&bulk);
        assert!(g.awaiting_secret());

        // Lone CR clears the previous prompt.
        g.output(b"progress 10%\rprogress 20%");
        assert!(!g.awaiting_secret());

        // Control chars (other than tab) and DEL are ignored, UTF-8 kept.
        g.output(b"\rPass\x00\x07\x7fword\xc3\xa9: ");
        assert!(g.awaiting_secret());

        // Huge single line (> 2 * TAIL_MAX) with no newlines drops earlier "password".
        let mut huge = b"password: ".to_vec();
        g.output(&huge);
        g.typed(b"u");
        huge.clear();
        huge.resize(2000, b'a');
        g.output(&huge);
        assert!(!g.awaiting_secret());
    }

    #[test]
    fn split_osc_133_and_escape_chunks_match_whole_feed() {
        let stream =
            b"\x1b]133;A\x1b\\prompt$ \x1b]133;B\x07cmd\r\n\x1b]133;C\x07\x1b[32mPass\x1b[0mword: ";
        for split in 1..stream.len() {
            let g = InputGate::default();
            g.output(&stream[..split]);
            g.output(&stream[split..]);
            assert!(g.awaiting_secret(), "split at {split}");
        }
        // DCS string containing "Password:" is ignored across splits.
        let dcs = b"\x1bPPassword: \x1b\\$ ";
        for split in 1..dcs.len() {
            let g = InputGate::default();
            g.output(&dcs[..split]);
            g.output(&dcs[split..]);
            assert!(!g.awaiting_secret(), "dcs split at {split}");
        }
    }

    #[test]
    fn nested_osc_133_without_c_still_detects_password_prompts() {
        let g = InputGate::default();
        let f = facts(K::Pty);
        // Outer shell emits full OSC 133 A/B/C/D marks.
        g.output(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        assert_eq!(g.decide(b"ssh inner\r", &f), Decision::Log);
        g.output(b"\r\n\x1b]133;C\x07");

        // Nested shell emits A and B, never C.
        g.output(b"\x1b]133;A\x07PS> \x1b]133;B\x07");
        assert!(!g.awaiting_secret());
        // Enter ends the prompt even without 133;C, so the next prompt is detected immediately.
        assert_eq!(g.decide(b"Read-Host -AsSecureString\r", &f), Decision::Log);
        g.output(b"\r\nPassword: ");
        assert!(
            g.awaiting_secret(),
            "Enter cleared at_prompt so nested prompt without 133;C must be detected"
        );
        assert_eq!(g.decide(b"hunter2", &f), Decision::Hidden { first: true });
        assert_eq!(g.decide(b"\r", &f), Decision::Hidden { first: false });

        // Subsequent prompt in the nested shell arrives without any intervening 133;C/D:
        // command_seen must reset so even output without typed Enter is checked by prompt text.
        g.output(b"\r\n\x1b]133;A\x07PS> \x1b]133;B\x07");
        g.output(b"cmd\r\nPassword: ");
        assert!(
            g.awaiting_secret(),
            "command_seen reset after nested prompt ended without 133;C/D"
        );
    }

    #[test]
    fn csi_cursor_and_erase_sequences_start_a_fresh_line_and_control_chords_do_not_arm_typed_at() {
        let g = InputGate::default();
        let f = facts(K::Pty);
        // User types on a line, then tmux switches panes with CSI cursor-move (H) and draws Password:
        g.output(b"Name: ");
        assert_eq!(g.decide(b"alice", &f), Decision::Log);
        g.output(b"\x1b[2;1HPassword: ");
        assert!(
            g.awaiting_secret(),
            "CSI cursor position must clear prior typed_at before Password: "
        );
        assert_eq!(g.decide(b"s3cret\r", &f), Decision::Hidden { first: true });

        // Other line/screen-changing CSI finals also start a fresh line.
        for seq in [
            b"\x1b[1;1f".as_slice(),
            b"\x1b[1J",
            b"\x1b[2J",
            b"\x1b[3J",
            b"\x1b[1K",
            b"\x1b[2K",
            b"\x1b[3K",
            b"\x1b[1G",
            b"\x1b[1A",
            b"\x1b[1B",
            b"\x1b[1E",
            b"\x1b[1F",
            b"\x1b[1d",
        ] {
            let g2 = InputGate::default();
            g2.output(b"$ ");
            g2.typed(b"x");
            g2.output(seq);
            g2.output(b"Password: ");
            assert!(
                g2.awaiting_secret(),
                "CSI sequence {:?} must reset typed_at",
                seq
            );
        }

        // Pure control chords (Ctrl-B) and arrow escape sequences must not arm typed_at.
        let g3 = InputGate::default();
        g3.output(b"$ ");
        assert_eq!(g3.decide(b"\x02", &f), Decision::Log);
        assert_eq!(g3.decide(b"\x1b[A", &f), Decision::Log);
        assert_eq!(g3.decide(b"\x1bOP", &f), Decision::Log);
        g3.output(b"Password: ");
        assert!(
            g3.awaiting_secret(),
            "control chords and escape keys must not mask a following Password: prompt"
        );
        assert_eq!(g3.decide(b"pw\r", &f), Decision::Hidden { first: true });
    }

    #[test]
    fn csi_erase_to_end_does_not_clear_preceding_password_prompt() {
        for seq in [
            b"\x1b[2;1HPassword: \x1b[K".as_slice(),
            b"Password: \x1b[0K",
            b"Password: \x1b[J",
            b"Password: \x1b[0J",
            b"Password: \x1b[?2K",
        ] {
            let g = InputGate::default();
            g.output(seq);
            assert!(
                g.awaiting_secret(),
                "CSI erase-from-cursor {:?} must preserve preceding Password: prompt",
                seq
            );
            // Also verify split chunk feeding produces the same result.
            let g_split = InputGate::default();
            for &byte in seq {
                g_split.output(&[byte]);
            }
            assert!(
                g_split.awaiting_secret(),
                "byte-split CSI erase {:?} must preserve Password: prompt",
                seq
            );
        }

        // Full-line clear + column 1 before Password: after prior typing must still detect prompt.
        let g = InputGate::default();
        g.output(b"$ ");
        g.typed(b"ls");
        g.output(b"\x1b[2K\x1b[1GPassword: ");
        assert!(g.awaiting_secret());
    }
}
