//! Optional login automation: wait for a prompt, send a user name or password.
//!
//! The prompt text comes from the server and is untrusted: it is only ever *compared* against
//! the patterns the user configured (case-insensitive). Escape sequences are removed first (an
//! OSC window title that says `Password:` is not a prompt), then control bytes are ignored. The
//! text is never passed to the secret callback, logged, or put into an error. The callback
//! receives which field is wanted, nothing else. Each step fires once; the whole script has a
//! time limit and a limit on how much output is scanned, after which automation stops and the
//! session carries on as an ordinary interactive one.
//!
//! Matching happens once per received chunk, after the chunk's negotiation has been applied, so
//! a `WILL ECHO` that arrives in the same segment as the prompt counts.
//!
//! **Order and state.** An answer is queued behind whatever the user already typed (it goes
//! through the same input queue), and [`LoginState::Done`] is reported only after the last
//! answer was written to the socket; until then the state is [`LoginState::Sending`].
//!
//! **Passwords and echo.** By default ([`LoginScript::require_remote_echo`]) a `Password` step
//! is not sent until the server has taken over echo (negotiated `WILL ECHO`): a server that
//! would echo the password back in clear text gets none. The state is
//! [`LoginState::WaitingForEcho`] meanwhile and [`LoginState::Refused`] when the time limit
//! passes without it. Turning the requirement off sends the password regardless; if the server
//! then echoes it, the echo is ordinary output and is written to output logs.
//!
//! The callback runs on the reader thread; it must return quickly (look up a prepared value).

use crate::log::strip::Stripper;
use std::time::{Duration, Instant};
use zeroize::Zeroize;

/// A secret string that is wiped when dropped and never printed.
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Secret {
        Secret(s.into())
    }
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// What a step needs from the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginField {
    Username,
    Password,
    /// A custom step, by the label given in the script.
    Other(String),
}

#[derive(Debug, Clone)]
pub struct LoginStep {
    /// Any of these (case-insensitive) at the end of the output triggers the step.
    pub expect: Vec<String>,
    pub field: LoginField,
}

#[derive(Debug, Clone)]
pub struct LoginScript {
    pub steps: Vec<LoginStep>,
    /// Give up after this long from the connection.
    pub timeout: Duration,
    /// Send a `Password` step only once the server has negotiated `WILL ECHO` (default true).
    pub require_remote_echo: bool,
}

impl LoginScript {
    /// `login:` / `username:` then `password:`.
    pub fn user_password() -> LoginScript {
        LoginScript {
            steps: vec![
                LoginStep {
                    expect: vec![
                        "login:".into(),
                        "username:".into(),
                        "user name:".into(),
                        "user:".into(),
                    ],
                    field: LoginField::Username,
                },
                LoginStep {
                    expect: vec!["password:".into(), "passcode:".into()],
                    field: LoginField::Password,
                },
            ],
            timeout: Duration::from_secs(30),
            require_remote_echo: true,
        }
    }
}

/// Supplies the value for a field; `None` cancels the automation.
pub type SecretProvider = Box<dyn FnMut(&LoginField) -> Option<Secret> + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginState {
    /// Watching the output for the next prompt.
    Waiting,
    /// A password prompt was seen but the server has not taken over echo; nothing is sent yet.
    WaitingForEcho,
    /// An answer is queued and not yet written to the socket.
    Sending,
    /// Every step was answered and written.
    Done,
    /// The provider declined (returned `None`), or the answer could not be queued.
    Cancelled,
    TimedOut,
    /// Too much output went by without the prompts appearing.
    GaveUp,
    /// The password was not sent: the server never took over echo before the time limit.
    Refused,
}

const TAIL: usize = 256;
const MAX_SCAN: usize = 64 * 1024;

/// An answer to send: bytes before telnet encoding, and the tag that reports its delivery.
pub(crate) struct Answer {
    pub bytes: Vec<u8>,
    pub tag: u32,
}

pub(crate) struct Login {
    script: LoginScript,
    provider: SecretProvider,
    step: usize,
    tail: Vec<u8>,
    scanned: usize,
    started: Instant,
    pub(crate) state: LoginState,
    stripper: Stripper,
    scratch: Vec<u8>,
    inflight: u32,
}

impl Login {
    pub(crate) fn new(script: LoginScript, provider: SecretProvider, now: Instant) -> Login {
        let state = if script.steps.is_empty() {
            LoginState::Done
        } else {
            LoginState::Waiting
        };
        Login {
            script,
            provider,
            step: 0,
            tail: Vec::new(),
            scanned: 0,
            started: now,
            state,
            stripper: Stripper::new(),
            scratch: Vec::new(),
            inflight: 0,
        }
    }

    /// Still looking at the output.
    pub(crate) fn active(&self) -> bool {
        matches!(self.state, LoginState::Waiting | LoginState::WaitingForEcho)
    }

    pub(crate) fn sending(&self) -> bool {
        self.state == LoginState::Sending
    }

    pub(crate) fn remaining(&self, now: Instant) -> Option<Duration> {
        self.active().then(|| {
            self.script
                .timeout
                .saturating_sub(now.duration_since(self.started))
        })
    }

    pub(crate) fn reset_start(&mut self, now: Instant) {
        self.started = now;
    }

    pub(crate) fn tick(&mut self, now: Instant) {
        if self.active() && now.duration_since(self.started) >= self.script.timeout {
            self.state = if self.state == LoginState::WaitingForEcho {
                LoginState::Refused
            } else {
                LoginState::TimedOut
            };
            self.tail.clear();
        }
    }

    /// Take in output text: escape sequences are removed, then only printable ASCII is kept,
    /// lowercased (prompts with colours or stray control bytes still match).
    pub(crate) fn feed_text(&mut self, run: &[u8], now: Instant) {
        self.tick(now);
        // Also buffer incoming bytes while `Sending` if another step remains: a fast local server
        // can reply with the next prompt before the writer thread calls `mark_written`.
        let accept = self.active() || (self.sending() && self.step < self.script.steps.len());
        if !accept || run.is_empty() {
            return;
        }
        self.scanned = self.scanned.saturating_add(run.len());
        if self.scanned > MAX_SCAN {
            self.state = LoginState::GaveUp;
            self.tail.clear();
            return;
        }
        self.scratch.clear();
        self.stripper.feed(run, &mut self.scratch);
        let _ = self.stripper.take_overlong();
        for &b in &self.scratch {
            if (0x20..0x7f).contains(&b) {
                self.tail.push(b.to_ascii_lowercase());
            } else if b == b'\n' || b == b'\r' {
                self.tail.push(b' ');
            }
        }
        if self.tail.len() > TAIL {
            let cut = self.tail.len() - TAIL;
            self.tail.drain(..cut);
        }
    }

    /// Decide, with everything the last chunk carried applied: does the output end in the next
    /// prompt, and may the answer go out? `echo_on`: the server negotiated WILL ECHO.
    pub(crate) fn resolve(&mut self, echo_on: bool, now: Instant) -> Option<Answer> {
        self.tick(now);
        if !self.active() {
            return None;
        }
        let trimmed_len = self
            .tail
            .iter()
            .rposition(|&b| b != b' ')
            .map_or(0, |p| p + 1);
        let tail = &self.tail[..trimmed_len];
        let step = &self.script.steps[self.step];
        let hit = step.expect.iter().any(|p| {
            let p = p.trim().to_ascii_lowercase();
            !p.is_empty() && tail.ends_with(p.as_bytes())
        });
        if !hit {
            self.state = LoginState::Waiting;
            return None;
        }
        let field = step.field.clone();
        if field == LoginField::Password && self.script.require_remote_echo && !echo_on {
            self.state = LoginState::WaitingForEcho;
            return None;
        }
        self.tail.clear();
        match (self.provider)(&field) {
            None => {
                self.state = LoginState::Cancelled;
                None
            }
            Some(secret) => {
                self.step += 1;
                self.state = LoginState::Sending;
                self.inflight = self.step as u32;
                let mut v = secret.expose().as_bytes().to_vec();
                v.push(b'\r');
                Some(Answer {
                    bytes: v,
                    tag: self.inflight,
                })
            }
        }
    }

    /// The answer with this tag was written to the socket.
    pub(crate) fn mark_written(&mut self, tag: u32) {
        if self.state == LoginState::Sending && tag == self.inflight {
            self.state = if self.step >= self.script.steps.len() {
                LoginState::Done
            } else {
                LoginState::Waiting
            };
        }
    }

    /// The answer could not be queued.
    pub(crate) fn answer_lost(&mut self) {
        if self.state == LoginState::Sending {
            self.state = LoginState::Cancelled;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(provider: SecretProvider) -> Login {
        Login::new(LoginScript::user_password(), provider, Instant::now())
    }

    fn prov() -> SecretProvider {
        Box::new(|f| match f {
            LoginField::Username => Some(Secret::new("bob")),
            LoginField::Password => Some(Secret::new("hunter2")),
            LoginField::Other(_) => None,
        })
    }

    /// One received chunk with the server's echo state, then the decision.
    fn observe(l: &mut Login, run: &[u8], echo: bool, now: Instant) -> Option<Vec<u8>> {
        l.feed_text(run, now);
        l.resolve(echo, now).map(|a| {
            // Delivery is reported by the writer; in these tests it is immediate.
            l.mark_written(a.tag);
            a.bytes
        })
    }

    #[test]
    fn answers_prompts_in_order_even_when_split() {
        let mut l = login(prov());
        let now = Instant::now();
        assert!(observe(&mut l, b"Welcome\r\nmyhost lo", true, now).is_none());
        assert_eq!(
            observe(&mut l, b"gin: ", true, now).as_deref(),
            Some(&b"bob\r"[..])
        );
        assert!(observe(&mut l, b"\r\nPass", true, now).is_none());
        assert_eq!(
            observe(&mut l, b"word: ", true, now).as_deref(),
            Some(&b"hunter2\r"[..])
        );
        assert_eq!(l.state, LoginState::Done);
        assert!(
            observe(&mut l, b"login: ", true, now).is_none(),
            "done means done"
        );
    }

    #[test]
    fn done_means_written_not_queued() {
        let mut l = login(prov());
        let now = Instant::now();
        l.feed_text(b"login: ", now);
        let a = l.resolve(true, now).expect("answer");
        assert_eq!(l.state, LoginState::Sending, "queued is not written");
        l.mark_written(a.tag + 7);
        assert_eq!(l.state, LoginState::Sending, "a stale tag changes nothing");
        l.mark_written(a.tag);
        assert_eq!(l.state, LoginState::Waiting, "one more step to go");
        l.feed_text(b"Password: ", now);
        let a = l.resolve(true, now).expect("answer");
        assert_eq!(l.state, LoginState::Sending);
        l.mark_written(a.tag);
        assert_eq!(l.state, LoginState::Done);
    }

    #[test]
    fn prompt_in_the_middle_of_text_does_not_fire() {
        let mut l = login(prov());
        let now = Instant::now();
        assert!(observe(&mut l, b"enter login: then wait for more text", true, now).is_none());
    }

    #[test]
    fn a_password_prompt_before_the_username_is_ignored() {
        let mut l = login(prov());
        assert!(observe(&mut l, b"Password: ", true, Instant::now()).is_none());
    }

    #[test]
    fn declining_cancels() {
        let mut l = login(Box::new(|_| None));
        assert!(observe(&mut l, b"login: ", true, Instant::now()).is_none());
        assert_eq!(l.state, LoginState::Cancelled);
    }

    #[test]
    fn times_out_and_gives_up() {
        let t0 = Instant::now();
        let mut l = Login::new(LoginScript::user_password(), prov(), t0);
        assert!(observe(&mut l, b"login: ", true, t0 + Duration::from_secs(31)).is_none());
        assert_eq!(l.state, LoginState::TimedOut);
        let mut l = login(prov());
        let junk = vec![b'x'; 70_000];
        assert!(observe(&mut l, &junk, true, Instant::now()).is_none());
        assert_eq!(l.state, LoginState::GaveUp);
    }

    #[test]
    fn the_callback_never_sees_the_prompt_text() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let mut l = login(Box::new(move |f| {
            s2.lock().unwrap().push(format!("{f:?}"));
            Some(Secret::new("x"))
        }));
        observe(&mut l, b"EVIL-PROMPT-TEXT login: ", true, Instant::now());
        let got = seen.lock().unwrap().join(",");
        assert_eq!(got, "Username");
    }

    #[test]
    fn secret_debug_is_redacted() {
        assert_eq!(format!("{:?}", Secret::new("topsecret")), "Secret(***)");
    }

    #[test]
    fn text_inside_escape_sequences_is_not_a_prompt() {
        for hostile in [
            &b"\x1b]0;login: \x07"[..],
            b"\x1b]2;login: \x1b\\",
            b"\x1bP login: \x1b\\",
            b"\xc2\x9d login: \xc2\x9c",
        ] {
            let mut l = login(prov());
            assert!(
                observe(&mut l, hostile, true, Instant::now()).is_none(),
                "{hostile:?}"
            );
            assert_eq!(l.state, LoginState::Waiting, "{hostile:?}");
        }
        // A real prompt after the title still works, split anywhere.
        let mut l = login(prov());
        let now = Instant::now();
        assert!(observe(&mut l, b"\x1b]0;Password: ", true, now).is_none());
        assert!(observe(&mut l, b"\x07host login", true, now).is_none());
        assert_eq!(
            observe(&mut l, b": ", true, now).as_deref(),
            Some(&b"bob\r"[..])
        );
    }

    fn at_password_step() -> (Login, Instant) {
        let mut l = login(prov());
        let now = Instant::now();
        assert!(observe(&mut l, b"login: ", true, now).is_some());
        (l, now)
    }

    #[test]
    fn the_password_waits_for_the_server_to_take_over_echo() {
        let (mut l, now) = at_password_step();
        assert!(observe(&mut l, b"Password: ", false, now).is_none());
        assert_eq!(l.state, LoginState::WaitingForEcho);
        // WILL ECHO arrives (a chunk with no text): now it goes.
        l.feed_text(b"", now);
        assert_eq!(
            l.resolve(true, now).map(|a| a.bytes).as_deref(),
            Some(&b"hunter2\r"[..])
        );
    }

    #[test]
    fn without_echo_the_password_is_refused_when_time_runs_out() {
        let t0 = Instant::now();
        let mut l = login(prov());
        assert!(observe(&mut l, b"login: ", true, t0).is_some());
        assert!(observe(&mut l, b"Password: ", false, t0).is_none());
        assert_eq!(l.state, LoginState::WaitingForEcho);
        l.tick(t0 + Duration::from_secs(31));
        assert_eq!(l.state, LoginState::Refused);
        assert!(
            l.resolve(true, t0 + Duration::from_secs(32)).is_none(),
            "refused means refused"
        );
    }

    #[test]
    fn the_echo_requirement_can_be_turned_off() {
        let mut script = LoginScript::user_password();
        script.require_remote_echo = false;
        let mut l = Login::new(script, prov(), Instant::now());
        let now = Instant::now();
        assert!(observe(&mut l, b"login: ", false, now).is_some());
        assert_eq!(
            observe(&mut l, b"Password: ", false, now).as_deref(),
            Some(&b"hunter2\r"[..])
        );
    }

    #[test]
    fn prompt_arriving_while_sending_is_buffered_and_matched_after_mark_written() {
        let now = Instant::now();
        let mut l = login(prov());
        l.feed_text(b"login: ", now);
        let first = l.resolve(true, now).expect("username sent");
        assert_eq!(first.bytes, b"bob\r");
        assert_eq!(l.state, LoginState::Sending);
        // Fast server replies with `Password: ` BEFORE the writer calls `mark_written`.
        l.feed_text(b"Password: ", now);
        assert!(l.resolve(true, now).is_none(), "must wait for mark_written");
        l.mark_written(first.tag);
        assert_eq!(l.state, LoginState::Waiting);
        let second = l
            .resolve(true, now)
            .expect("buffered password prompt matched");
        assert_eq!(second.bytes, b"hunter2\r");
    }
}
