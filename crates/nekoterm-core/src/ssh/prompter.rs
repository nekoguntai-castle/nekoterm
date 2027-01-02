//! The caller's side of interactive authentication. The core never reads a
//! terminal or blocks on UI: every question goes through this async trait.

use super::options::AuthMethod;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Deserializer};
use std::fmt;
use std::path::PathBuf;
use zeroize::Zeroize;

/// A secret string: zeroised on drop, never printed.
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Secret {
        Secret(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Move the text out, leaving this secret empty. For handing it to a protocol layer that
    /// wants an owned `String`, without leaving a second copy behind in this one.
    pub(crate) fn take(mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl Clone for Secret {
    fn clone(&self) -> Self {
        Secret(self.0.clone())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(Secret)
    }
}

/// Which hop of the chain a question is about. The target is the last hop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Zero based position in the chain (jump hosts first, target last).
    pub index: usize,
    pub total: usize,
}

impl Hop {
    /// `host:port`, plus "hop 2 of 3" when there is more than one.
    pub fn describe(&self) -> String {
        if self.total > 1 {
            format!(
                "{}:{} (hop {} of {})",
                self.host,
                self.port,
                self.index + 1,
                self.total
            )
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Text the remote server controls (keyboard-interactive name, instructions and prompts,
/// banners). It is sanitised when it is built (control, bidi and zero-width characters
/// removed, length and line count capped), and the type is the marker: a UI must show it
/// as "the server says ...", never as its own title or label, because a hostile server can
/// ask for "Key passphrase" or "Password for alice@target".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Untrusted(String);

/// Limits for [`Untrusted`] text.
pub const MAX_NAME_CHARS: usize = 80;
pub const MAX_PROMPT_CHARS: usize = 200;
pub const MAX_INSTRUCTION_LINES: usize = 12;
pub const MAX_LINE_CHARS: usize = 200;
pub const MAX_PROMPTS: usize = 8;

pub(crate) fn is_hidden_char(c: char) -> bool {
    // Bidi embedding/override/isolate, zero-width and joiner characters, BOM, line and
    // paragraph separators, interlinear annotation and tag characters.
    matches!(c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
        | '\u{2028}' | '\u{2029}' | '\u{061C}' | '\u{180E}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0000}'..='\u{E007F}'
        // Soft hyphen, combining grapheme joiner and the Hangul fillers: invisible, or blank.
        | '\u{00AD}' | '\u{034F}' | '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}')
}

impl Untrusted {
    /// Single line (name, prompt): newlines become spaces, at most `max_chars` characters.
    pub fn line(raw: &str, max_chars: usize) -> Untrusted {
        let mut out = String::new();
        let mut n = 0;
        for c in raw.chars() {
            let c = if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            };
            if c.is_control() || is_hidden_char(c) {
                continue;
            }
            if n >= max_chars {
                out.push('\u{2026}');
                break;
            }
            out.push(c);
            n += 1;
        }
        Untrusted(out.trim().to_string())
    }

    /// Multi-line text (instructions, banner): at most `max_lines` lines of `MAX_LINE_CHARS`.
    pub fn text(raw: &str, max_lines: usize) -> Untrusted {
        let mut lines: Vec<String> = Vec::new();
        let mut truncated = false;
        for l in raw.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
            if lines.len() >= max_lines {
                truncated = true;
                break;
            }
            lines.push(Untrusted::line(l, MAX_LINE_CHARS).0);
        }
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        if truncated {
            lines.push("\u{2026}".into());
        }
        Untrusted(lines.join("\n"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn lines(&self) -> std::str::Lines<'_> {
        self.0.lines()
    }
}

impl fmt::Display for Untrusted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone)]
pub struct PasswordRequest {
    pub hop: Hop,
    /// 1 for the first try, then 2, 3 after a refusal.
    pub attempt: u32,
    /// Something the user typed for an earlier method of this login (a keyboard-interactive
    /// answer) was refused by the server, so this question follows a refusal even at attempt 1.
    /// Holds the (sanitised) question that answer was for, one prompt per line, so the wording can
    /// tell a refused password from a refused one-time code.
    pub refused_before: Option<String>,
}

/// The user name is not known: asked after the host key is verified and before any authentication.
#[derive(Debug, Clone)]
pub struct UserRequest {
    pub hop: Hop,
    /// The local account name: what an empty answer means.
    pub suggestion: String,
}

/// What a typed user name means: empty takes `suggestion`; anything that is not a plausible name
/// is refused with a sentence for the person.
pub fn user_answer(typed: &str, suggestion: &str) -> Result<String, &'static str> {
    let name = typed.trim();
    let name = if name.is_empty() { suggestion } else { name };
    if name.is_empty() {
        return Err("Enter a user name.");
    }
    if name.contains(':') {
        return Err(
            "A user name cannot contain a colon. A password is not typed here: NekoTerm asks for it next.",
        );
    }
    if !super::names::valid_user(name) {
        return Err(
            "That is not a valid user name: no spaces, control or shell characters, and it cannot start with a dash.",
        );
    }
    Ok(name.to_string())
}

#[derive(Debug, Clone)]
pub struct PassphraseRequest {
    pub hop: Hop,
    pub key_path: PathBuf,
    pub attempt: u32,
}

/// The SOCKS5 / HTTP proxy asks for its password (only when the proxy has a username and no
/// password was put in the options).
#[derive(Debug, Clone)]
pub struct ProxyPasswordRequest {
    pub proxy_host: String,
    pub proxy_port: u16,
    pub username: String,
}

#[derive(Debug, Clone)]
pub struct KbdPrompt {
    /// Server-controlled.
    pub text: Untrusted,
    /// False for secrets (show masked input).
    pub echo: bool,
}

/// A keyboard-interactive round. Everything the server wrote is [`Untrusted`].
#[derive(Debug, Clone)]
pub struct KbdIntRequest {
    pub hop: Hop,
    pub name: Untrusted,
    pub instructions: Untrusted,
    pub prompts: Vec<KbdPrompt>,
}

#[derive(Debug, Clone)]
pub struct UnknownHost {
    pub hop: Hop,
    pub key_type: String,
    /// `SHA256:...` as OpenSSH prints it.
    pub fingerprint: String,
    /// Fingerprints of other key types already known for this host.
    pub other_known_types: Vec<String>,
    /// A private connection: accepting trusts the key for this tab only; `known_hosts` is not written.
    pub session_only: bool,
}

#[derive(Debug, Clone)]
pub struct ChangedHostKey {
    pub hop: Hop,
    pub key_type: String,
    pub new_fingerprint: String,
    /// What known_hosts has: `(line number, key type, fingerprint)`.
    pub known: Vec<(usize, String, String)>,
    /// Lines among `known` that cover this host through a wildcard pattern. They are never
    /// edited: accepting adds a separate entry for this host and the pattern line stays.
    pub pattern_lines: Vec<usize>,
    pub known_hosts_path: PathBuf,
    /// A private connection: accepting trusts the key for this tab only; `known_hosts` is not written.
    pub session_only: bool,
}

/// Progress notifications for the UI.
#[derive(Debug, Clone)]
pub enum Progress {
    Connecting {
        host: String,
        port: u16,
        hop: usize,
        hops: usize,
    },
    Handshake {
        host: String,
    },
    Authenticating {
        user: String,
        method: &'static str,
    },
    /// The server took what `method` sent and wants another method too ("partial success"). A
    /// refusal after this is not about that answer.
    PartialSuccess {
        hop: Hop,
        method: AuthMethod,
    },
    /// Server banner (RFC 4252 5.4), sanitised and capped. The text is the server's, not ours.
    Banner {
        hop: Hop,
        text: Untrusted,
    },
    /// Something local the user should know (an ignored known_hosts line, ...).
    Warning(String),
    /// A host key was added without a question (`StrictHostKeyChecking accept-new` or `no`):
    /// the sentence says which policy did it and what became of the key. The user must be able to
    /// read it after the connection is up, so a UI shows it as a notice, not only in the log.
    HostKeyAdded(String),
    /// A FIDO2 hardware security key requires physical user presence (touch/tap).
    /// `comment` is untrusted text from the SSH agent, sanitised via [`Untrusted::line`].
    SecurityKeyTouch {
        hop: Hop,
        key_type: String,
        fingerprint: String,
        comment: Untrusted,
    },
    /// The security key touch wait has finished (signed, refused, timed out, or cancelled).
    SecurityKeyDone {
        hop: Hop,
    },
    /// This connection waits for another connection's security-key touch: the agent signs one at a
    /// time, so its own touch request (and its timeout) comes when that one is over.
    SecurityKeyQueued {
        hop: Hop,
    },
    Connected,
}

/// Implemented by the UI. All methods return `None` / `false` to cancel / refuse.
///
/// Every request names the [`Hop`] that is asking, so a UI can say which jump host wants a
/// password. Server-controlled text only ever arrives as [`Untrusted`].
pub trait Prompter: Send + Sync + 'static {
    fn password(&self, req: PasswordRequest) -> BoxFuture<'_, Option<Secret>>;
    fn key_passphrase(&self, req: PassphraseRequest) -> BoxFuture<'_, Option<Secret>>;
    /// The password of the SOCKS5 / HTTP proxy, asked for at the moment the proxy is dialled, so a
    /// caller that keeps secrets under a lease need not copy it into [`ConnectOptions`] for the
    /// whole life of the attempt. Only asked when the proxy has a username and
    /// `Proxy::*::password` is `None`; the default answers `None` (no password is known: the
    /// proxy gets an empty one). `Err`: there should be one and it could not be read. The
    /// connection fails with that text and the proxy is sent no credentials.
    fn proxy_password(
        &self,
        _req: ProxyPasswordRequest,
    ) -> BoxFuture<'_, Result<Option<Secret>, String>> {
        Box::pin(async { Ok(None) })
    }
    /// The user name, when none is known (`Endpoint::ask_user`). `None` cancels the connection. The
    /// default cancels, so a caller that cannot ask never connects as a guessed user.
    fn user_name(&self, _req: UserRequest) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { None })
    }
    /// One answer per prompt, in order.
    fn keyboard_interactive(&self, req: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>>;
    /// Return true to trust the key and record it in known_hosts.
    fn confirm_unknown_host(&self, info: UnknownHost) -> BoxFuture<'_, bool>;
    /// Return true only after the user read the warning; the old entries are then replaced.
    fn confirm_changed_host_key(&self, info: ChangedHostKey) -> BoxFuture<'_, bool>;
    fn progress(&self, _p: Progress) {}
    /// Whether a `None` answer means the user cancelled. A prompter that has no user to ask
    /// answers false: then a secret it cannot give only rules out what needed it (that key,
    /// that method), and the login goes on with what is left.
    fn is_interactive(&self) -> bool {
        true
    }
}

/// Refuses everything: for non-interactive use where only key/agent auth and
/// already-known hosts should work.
pub struct DenyPrompter;

impl Prompter for DenyPrompter {
    fn password(&self, _: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        Box::pin(async { None })
    }
    fn key_passphrase(&self, _: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
        Box::pin(async { None })
    }
    fn keyboard_interactive(&self, _: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
        Box::pin(async { None })
    }
    fn confirm_unknown_host(&self, _: UnknownHost) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
    fn confirm_changed_host_key(&self, _: ChangedHostKey) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
    fn is_interactive(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_user_name_is_taken_trimmed_and_empty_means_the_suggestion() {
        assert_eq!(user_answer("alice", "me").as_deref(), Ok("alice"));
        assert_eq!(user_answer("  alice \n", "me").as_deref(), Ok("alice"));
        assert_eq!(user_answer("", "me").as_deref(), Ok("me"));
        assert_eq!(user_answer("   ", "me").as_deref(), Ok("me"));
        assert!(user_answer("", "").is_err(), "nothing to fall back on");
        for bad in [
            "-oProxyCommand=x",
            "a b",
            "a;b",
            "a\nb",
            "alice:hunter2",
            ":x",
        ] {
            assert!(user_answer(bad, "me").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn untrusted_strips_control_bidi_and_zero_width() {
        let evil = "Pass\u{202E}drow\u{200B}\u{2066}\x1b[2J\x07\u{FEFF}:\u{E0041}";
        let u = Untrusted::line(evil, MAX_PROMPT_CHARS);
        assert_eq!(u.as_str(), "Passdrow[2J:");
        assert!(
            !u.as_str()
                .chars()
                .any(|c| c.is_control() || is_hidden_char(c))
        );
        assert_eq!(Untrusted::line("a\nb\r\nc\td", 50).as_str(), "a b  c d");
    }

    #[test]
    fn untrusted_caps_length_and_lines() {
        let long = "x".repeat(10_000);
        let u = Untrusted::line(&long, MAX_PROMPT_CHARS);
        assert_eq!(u.as_str().chars().count(), MAX_PROMPT_CHARS + 1);
        let many = (0..500)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let t = Untrusted::text(&many, MAX_INSTRUCTION_LINES);
        assert_eq!(t.lines().count(), MAX_INSTRUCTION_LINES + 1);
        let wide = Untrusted::text(&"y".repeat(5000), 3);
        assert!(wide.as_str().chars().count() <= MAX_LINE_CHARS + 1);
    }
}
