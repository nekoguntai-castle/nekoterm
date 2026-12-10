//! known_hosts reading and writing: plain, `[host]:port`, wildcard, negated and
//! hashed (`|1|salt|hash`) entries; `@revoked` is honoured, `@cert-authority`
//! lines are ignored (host certificates are not offered). Lines with any other
//! `@marker` are skipped with a warning (an unknown marker may restrict a line, so it
//! must never become a trust line).
//!
//! Writes (`append`, `replace`) hold a lock file next to the target, follow symlinks to
//! the real file, create files 0600 and rewrite through a unique temporary file in the
//! same directory (created exclusively, fsynced, renamed over the target).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::ssh_key::{HashAlg, PublicKey};
use sha1::Sha1;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::util::wildcard_match;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownKey {
    pub line: usize,
    pub key_type: String,
    pub fingerprint: String,
    /// This host is named literally (plain, `[host]:port` or hashed) on the line, so the line
    /// (or this name on it) can be replaced. False: the host is only covered by a wildcard.
    pub literal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    /// The exact key is recorded.
    Known,
    /// Nothing recorded for this host and key type. `other_types` lists keys
    /// of other types that are known (a possible downgrade).
    Unknown {
        other_types: Vec<KnownKey>,
    },
    /// A key of the same type is recorded and differs.
    Changed {
        known: Vec<KnownKey>,
    },
    Revoked,
}

/// [`HostKeyStatus`] plus anything odd found while reading the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub status: HostKeyStatus,
    /// Human-readable notes, e.g. lines skipped because of an unknown marker.
    pub warnings: Vec<String>,
}

fn lookup_names(host: &str, port: u16) -> Vec<String> {
    let host = host.to_lowercase();
    if port == 22 {
        vec![host.clone(), format!("[{host}]:22")]
    } else {
        vec![format!("[{host}]:{port}")]
    }
}

fn hashed_match(entry: &str, names: &[String]) -> bool {
    let mut parts = entry.split('|').skip(2);
    let (Some(salt), Some(hash)) = (parts.next(), parts.next()) else {
        return false;
    };
    let (Ok(salt), Ok(hash)) = (STANDARD.decode(salt), STANDARD.decode(hash)) else {
        return false;
    };
    names.iter().any(|n| {
        Hmac::<Sha1>::new_from_slice(&salt)
            .map(|mac| mac.chain_update(n.as_bytes()).verify_slice(&hash).is_ok())
            .unwrap_or(false)
    })
}

/// Does the first field of a known_hosts line cover this host?
fn field_matches(field: &str, names: &[String]) -> bool {
    let mut matched = false;
    for entry in field.split(',') {
        if entry.starts_with("|1|") {
            if hashed_match(entry, names) {
                matched = true;
            }
            continue;
        }
        let (neg, pat) = match entry.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, entry),
        };
        // Patterns for port 22 may be written with or without brackets.
        if names.iter().any(|n| wildcard_match(pat, n)) {
            if neg {
                return false;
            }
            matched = true;
        }
    }
    matched
}

/// Is this one comma-separated entry an exact (non-pattern) or hashed name of this host?
fn entry_is_literal(entry: &str, names: &[String]) -> bool {
    if entry.starts_with("|1|") {
        return hashed_match(entry, names);
    }
    !entry.starts_with('!')
        && !entry.contains(['*', '?'])
        && names.iter().any(|n| n.eq_ignore_ascii_case(entry))
}

fn field_has_literal(field: &str, names: &[String]) -> bool {
    field.split(',').any(|e| entry_is_literal(e, names))
}

struct Line<'a> {
    number: usize,
    marker: Option<&'a str>,
    hosts: &'a str,
    key: PublicKey,
}

fn parse_lines<'a>(text: &'a str, warnings: &mut Vec<String>) -> Vec<Line<'a>> {
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        // Windows editors (Notepad, PowerShell 5.1 `>`) write a UTF-8 BOM: it is not part of the first line.
        let raw = if i == 0 {
            raw.strip_prefix('\u{feff}').unwrap_or(raw)
        } else {
            raw
        };
        let raw = raw.trim();
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        let mut it = raw.split_whitespace();
        let Some(mut first) = it.next() else { continue };
        let mut marker = None;
        if first.starts_with('@') {
            if first != "@revoked" && first != "@cert-authority" {
                warnings.push(format!(
                    "known_hosts line {} uses the unknown marker {first:?} and was ignored",
                    i + 1
                ));
                continue;
            }
            marker = Some(first);
            let Some(h) = it.next() else { continue };
            first = h;
        }
        let (Some(alg), Some(b64)) = (it.next(), it.next()) else {
            continue;
        };
        let Ok(key) = PublicKey::from_openssh(&format!("{alg} {b64}")) else {
            continue;
        };
        out.push(Line {
            number: i + 1,
            marker,
            hosts: first,
            key,
        });
    }
    out
}

fn same_type(a: &PublicKey, b: &PublicKey) -> bool {
    use russh::keys::Algorithm as A;
    match (a.algorithm(), b.algorithm()) {
        (A::Rsa { .. }, A::Rsa { .. }) => true,
        (x, y) => x == y,
    }
}

fn describe(line: &Line<'_>, names: &[String]) -> KnownKey {
    KnownKey {
        line: line.number,
        key_type: line.key.algorithm().as_str().to_string(),
        fingerprint: line.key.fingerprint(HashAlg::Sha256).to_string(),
        literal: field_has_literal(line.hosts, names),
    }
}

/// The line ending a file uses, taken from its last line ending (a hand-edited file may be
/// mixed; the end is what an append continues). No line ending at all: LF.
fn detect_eol(text: &str) -> &'static str {
    match text.rfind('\n') {
        Some(i) if text[..i].ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

/// The file's raw bytes (empty when missing). A comment in another encoding (a Latin-1 byte
/// from a Windows editor) must not make the file unreadable, so callers decode with
/// [`String::from_utf8_lossy`] for matching and write back the original bytes of lines they keep.
fn read_or_empty(path: &Path) -> std::io::Result<Vec<u8>> {
    match std::fs::read(path) {
        Ok(t) => ensure_text(&t).map(|()| t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Refuse a file that is not 8-bit text. Windows PowerShell 5.1 writes UTF-16 (`>`,
/// `Out-File`): read as UTF-8 it would look empty, every host would be new, `@revoked` lines
/// would not count and an appended UTF-8 line would corrupt the file. Say what to do instead.
fn ensure_text(bytes: &[u8]) -> std::io::Result<()> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) || bytes.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "known_hosts is UTF-16 or not a text file (it has a byte order mark or NUL bytes); \
             convert it to UTF-8",
        ));
    }
    Ok(())
}

/// Look `key` up for `host:port`. A missing file means unknown.
pub fn check(
    path: &Path,
    host: &str,
    port: u16,
    key: &PublicKey,
) -> std::io::Result<HostKeyStatus> {
    check_full(path, host, port, key).map(|r| r.status)
}

/// Like [`check`], also reporting lines that were skipped.
pub fn check_full(
    path: &Path,
    host: &str,
    port: u16,
    key: &PublicKey,
) -> std::io::Result<CheckResult> {
    let bytes = read_or_empty(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let names = lookup_names(host, port);
    let mut warnings = Vec::new();
    let lines = parse_lines(&text, &mut warnings);
    let mut changed = Vec::new();
    let mut others = Vec::new();
    let mut known = false;
    for l in lines.iter().filter(|l| field_matches(l.hosts, &names)) {
        match l.marker {
            Some("@cert-authority") => continue,
            Some("@revoked") => {
                if l.key.key_data() == key.key_data() {
                    return Ok(CheckResult {
                        status: HostKeyStatus::Revoked,
                        warnings,
                    });
                }
                continue;
            }
            _ => {}
        }
        if l.key.key_data() == key.key_data() {
            known = true;
        } else if same_type(&l.key, key) {
            changed.push(describe(l, &names));
        } else {
            others.push(describe(l, &names));
        }
    }
    let status = if known {
        HostKeyStatus::Known
    } else if !changed.is_empty() {
        HostKeyStatus::Changed { known: changed }
    } else {
        HostKeyStatus::Unknown {
            other_types: others,
        }
    };
    Ok(CheckResult { status, warnings })
}

/// Host key algorithms recorded for this host (used to prefer them in kex).
pub fn known_algorithms(path: &Path, host: &str, port: u16) -> Vec<russh::keys::Algorithm> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    if ensure_text(&bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let names = lookup_names(host, port);
    parse_lines(&text, &mut Vec::new())
        .iter()
        .filter(|l| l.marker.is_none() && field_matches(l.hosts, &names))
        .map(|l| l.key.algorithm())
        .collect()
}

fn host_field(host: &str, port: u16, hashed: bool) -> String {
    let name = if port == 22 {
        host.to_lowercase()
    } else {
        format!("[{}]:{port}", host.to_lowercase())
    };
    if !hashed {
        return name;
    }
    let mut salt = [0u8; 20];
    // The OS RNG failing is vanishingly rare; fall back to an unhashed entry.
    if getrandom::fill(&mut salt).is_err() {
        return name;
    }
    let Ok(mac) = Hmac::<Sha1>::new_from_slice(&salt) else {
        return name;
    };
    let hash = mac.chain_update(name.as_bytes()).finalize().into_bytes();
    format!("|1|{}|{}", STANDARD.encode(salt), STANDARD.encode(hash))
}

// ------------------------------------------------------------- safe writing

/// Follow symlinks so writes go to the real file instead of replacing the link.
fn resolve_symlinks(p: &Path) -> PathBuf {
    let mut cur = p.to_path_buf();
    for _ in 0..16 {
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                let Ok(t) = std::fs::read_link(&cur) else {
                    break;
                };
                cur = if t.is_absolute() {
                    t
                } else {
                    cur.parent().unwrap_or(Path::new(".")).join(t)
                };
            }
            _ => break,
        }
    }
    cur
}

/// An exclusive advisory lock (`File::try_lock`: flock on Unix, LockFileEx on Windows) on `<file>.nekoterm-lock`, released on drop.
struct FileLock(std::fs::File);

impl FileLock {
    fn acquire(target: &Path) -> std::io::Result<FileLock> {
        FileLock::acquire_with(target, &crate::platform::restrict_file)
    }

    /// The lock file holds no secrets, so a failed `restrict` is ignored and the file is kept:
    /// removing it could leave two processes holding the lock on different files.
    ///
    /// The (empty) lock file is never deleted, not even after unlocking: another process may have
    /// opened it and be waiting on it, and if this one removed it a third would create a new file
    /// and take a second lock on it, so two writers would run at once. There is no race-free way
    /// to delete a flock/LockFileEx lock file, so it stays; on Windows it is created hidden so it
    /// does not clutter `~\.ssh` (files made by an earlier version keep their attributes).
    fn acquire_with(
        target: &Path,
        restrict: &dyn Fn(&Path) -> std::io::Result<()>,
    ) -> std::io::Result<FileLock> {
        let mut name = target.file_name().unwrap_or_default().to_os_string();
        name.push(".nekoterm-lock");
        let lock_path = target.with_file_name(name);
        let f = open_secret_with(&lock_path, false, true, &|p| {
            let _ = restrict(p);
            Ok(())
        })?;
        let t0 = std::time::Instant::now();
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(FileLock(f)),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if t0.elapsed() > std::time::Duration::from_secs(10) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "timed out waiting for the known_hosts lock",
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn ensure_dir(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && !dir.exists()
    {
        std::fs::create_dir_all(dir)?;
        crate::platform::restrict_dir(dir);
    }
    Ok(())
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Delays between rename attempts (0.63 s in total). On Windows a rename over a file that another
/// process holds open without FILE_SHARE_DELETE (an editor, a backup or virus scanner, a program
/// using default sharing) fails with a sharing violation or access denied until that handle goes
/// away, usually within milliseconds. Bounded; then the last error is returned to the caller.
const RENAME_BACKOFF_MS: [u64; 7] = [10, 20, 40, 80, 120, 160, 200];

fn is_transient_rename_error(e: &std::io::Error) -> bool {
    // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33).
    cfg!(windows)
        && (e.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(e.raw_os_error(), Some(5 | 32 | 33)))
}

fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut delays = RENAME_BACKOFF_MS.iter();
    loop {
        match std::fs::rename(from, to) {
            Err(e) if is_transient_rename_error(&e) => match delays.next() {
                Some(ms) => std::thread::sleep(std::time::Duration::from_millis(*ms)),
                None => return Err(e),
            },
            r => return r,
        }
    }
}

/// Replace `target` with `content` atomically: unique exclusive 0600 temp file in the same
/// directory, fsync, rename. An existing file keeps its permission bits on Unix. On Windows the
/// temp file gets the protected DACL (see `platform`) before any content is written, so a
/// rewrite replaces an existing file with one carrying that DACL (`copy_permissions` is a no-op there).
fn write_atomic_bytes(target: &Path, content: &[u8]) -> std::io::Result<()> {
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let tmp = dir.join(format!(
        ".{}.nekoterm-{}-{}-{nanos}",
        target.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| {
        let mut oo = std::fs::OpenOptions::new();
        oo.write(true).create_new(true);
        let mut f = crate::platform::private_file(&mut oo).open(&tmp)?;
        crate::platform::restrict_file(&tmp)?;
        f.write_all(content)?;
        if let Ok(m) = std::fs::metadata(target) {
            crate::platform::copy_permissions(&m, &f)?;
        }
        f.sync_all()?;
        rename_retrying(&tmp, target)?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Open `path` for writing (appending when `append`), creating it when missing. The create is
/// atomic (`create_new`), so "created" means exactly that this call made the file: only then is
/// `restrict` applied, before anything is written. If `restrict` fails the still empty file is
/// removed and the error returned, so a retry cannot proceed on an unprotected file. A file that
/// already exists is opened as it is and keeps its permissions, unless it is zero-length (a
/// crash may have left it between create and restrict), which is restricted like a new one. On Windows, a share that refuses
/// the ACL change with an error other than "not supported" (for example access denied) makes
/// known_hosts writes fail there.
fn open_secret(
    path: &Path,
    append: bool,
    restrict: &dyn Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<std::fs::File> {
    open_secret_with(path, append, false, restrict)
}

/// [`open_secret`]; `hidden` creates the file with the Windows hidden attribute.
fn open_secret_with(
    path: &Path,
    append: bool,
    hidden: bool,
    restrict: &dyn Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<std::fs::File> {
    let mut oo = std::fs::OpenOptions::new();
    if append {
        oo.append(true);
    } else {
        oo.write(true);
    }
    oo.create_new(true);
    if hidden {
        crate::platform::hidden_file(&mut oo);
    }
    match crate::platform::private_file(&mut oo).open(path) {
        Ok(f) => {
            if let Err(e) = restrict(path) {
                drop(f);
                let _ = std::fs::remove_file(path);
                return Err(e);
            }
            Ok(f)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let mut oo = std::fs::OpenOptions::new();
            if append {
                oo.append(true);
            } else {
                oo.write(true).truncate(false);
            }
            let f = crate::platform::private_file(&mut oo).open(path)?;
            // A zero-length file holds nothing a user could have chosen to permission: it is
            // most likely what a crash between the create and the restrict left behind, so
            // protect it as if this call had created it.
            if f.metadata().is_ok_and(|m| m.len() == 0)
                && let Err(e) = restrict(path)
            {
                drop(f);
                let _ = std::fs::remove_file(path);
                return Err(e);
            }
            Ok(f)
        }
        Err(e) => Err(e),
    }
}

fn append_locked(
    target: &Path,
    host: &str,
    port: u16,
    key: &PublicKey,
    hashed: bool,
) -> std::io::Result<()> {
    let existing = read_or_empty(target)?;
    let eol = detect_eol(&String::from_utf8_lossy(&existing));
    let openssh = key
        .to_openssh()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let mut line = String::new();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        line.push_str(eol);
    }
    line.push_str(&format!(
        "{} {openssh}{eol}",
        host_field(host, port, hashed)
    ));
    let mut f = open_secret(target, true, &crate::platform::restrict_file)?;
    // One write call, so concurrent appenders (even without the lock) do not interleave.
    f.write_all(line.as_bytes())?;
    f.sync_data()
}

/// Append `key` for `host:port`, creating the file (mode 0600) and directory (0700) when needed.
/// Follows a symlinked file; serialised with other writers by a lock file.
pub fn append(
    path: &Path,
    host: &str,
    port: u16,
    key: &PublicKey,
    hashed: bool,
) -> std::io::Result<()> {
    let target = resolve_symlinks(path);
    ensure_dir(&target)?;
    let _lock = FileLock::acquire(&target)?;
    append_locked(&target, host, port, key, hashed)
}

/// What [`replace`] did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Replaced {
    /// Lines that named only this host and were removed.
    pub removed_lines: Vec<usize>,
    /// Lines where this host was one of several names: only its name was taken out.
    pub trimmed_lines: Vec<usize>,
    /// Conflicting lines that cover this host through a wildcard and were left alone.
    pub pattern_lines: Vec<usize>,
}

/// Replace the recorded key(s) of the same type for this host with `key` (used after the
/// user explicitly accepted a changed key). Only entries that name this host literally
/// (plain, `[host]:port` or hashed) are touched: a line naming only this host is removed, on a
/// multi-name line just this name is taken out, wildcard lines and markers are never edited
/// (see [`Replaced::pattern_lines`]). The new key is then appended.
pub fn replace(
    path: &Path,
    host: &str,
    port: u16,
    key: &PublicKey,
    hashed: bool,
) -> std::io::Result<Replaced> {
    let target = resolve_symlinks(path);
    ensure_dir(&target)?;
    let _lock = FileLock::acquire(&target)?;
    let bytes = read_or_empty(&target)?;
    let text = String::from_utf8_lossy(&bytes);
    let names = lookup_names(host, port);
    let mut done = Replaced::default();
    // line number -> None (drop) or the new host field
    let mut edits: std::collections::HashMap<usize, Option<String>> =
        std::collections::HashMap::new();
    for l in parse_lines(&text, &mut Vec::new()) {
        if l.marker.is_some()
            || !field_matches(l.hosts, &names)
            || !same_type(&l.key, key)
            || l.key.key_data() == key.key_data()
        {
            continue;
        }
        if !field_has_literal(l.hosts, &names) {
            done.pattern_lines.push(l.number);
            continue;
        }
        let rest: Vec<&str> = l
            .hosts
            .split(',')
            .filter(|e| !entry_is_literal(e, &names))
            .collect();
        // Only negations left would match nothing: drop those too.
        let rest: Vec<&str> = if rest.iter().all(|e| e.starts_with('!')) {
            Vec::new()
        } else {
            rest
        };
        if rest.is_empty() {
            done.removed_lines.push(l.number);
            edits.insert(l.number, None);
        } else {
            done.trimmed_lines.push(l.number);
            edits.insert(l.number, Some(rest.join(",")));
        }
    }
    if !edits.is_empty() {
        // Every kept line keeps its own ending; only an unterminated last line gets the file's style.
        // Work on the original bytes so a line that is not valid UTF-8 keeps every byte.
        let eol = detect_eol(&text).as_bytes();
        let mut kept: Vec<u8> = Vec::with_capacity(bytes.len());
        for (i, chunk) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
            let (body, ending): (&[u8], &[u8]) = if let Some(b) = chunk.strip_suffix(b"\r\n") {
                (b, b"\r\n")
            } else if let Some(b) = chunk.strip_suffix(b"\n") {
                (b, b"\n")
            } else {
                (chunk, eol)
            };
            match edits.get(&(i + 1)) {
                None => kept.extend_from_slice(body),
                Some(None) => continue,
                Some(Some(field)) => kept.extend_from_slice(&swap_first_field(body, field)),
            }
            kept.extend_from_slice(ending);
        }
        write_atomic_bytes(&target, &kept)?;
    }
    append_locked(&target, host, port, key, hashed)?;
    Ok(done)
}

/// `raw` with its first whitespace-separated field replaced. The field is split off with the
/// same definition of white space the parser uses (`str::trim` / `split_whitespace`, Unicode):
/// the valid UTF-8 prefix of the line is split as text, and whatever follows it (bytes that are
/// not UTF-8, only ever in a comment, since a line that matched has a valid host field) is
/// copied as it is.
fn swap_first_field(raw: &[u8], field: &str) -> Vec<u8> {
    let (text, rest) = match std::str::from_utf8(raw) {
        Ok(t) => (t, &raw[raw.len()..]),
        Err(e) => {
            let (ok, rest) = raw.split_at(e.valid_up_to());
            (std::str::from_utf8(ok).unwrap_or(""), rest)
        }
    };
    let start = text.len() - text.trim_start().len();
    let end = text[start..]
        .find(char::is_whitespace)
        .map_or(text.len(), |i| start + i);
    let mut out = format!("{}{field}{}", &text[..start], &text[end..]).into_bytes();
    out.extend_from_slice(rest);
    out
}

/// Hard cap on known_hosts file size read by [`list_entries`] and [`remove_entry`].
const MAX_KNOWN_HOSTS_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug)]
pub enum KnownHostsError {
    Io(std::io::Error),
    TooLarge { path: PathBuf, max_bytes: u64 },
}

impl std::fmt::Display for KnownHostsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KnownHostsError::Io(e) => write!(f, "{e}"),
            KnownHostsError::TooLarge { path, max_bytes } => {
                write!(
                    f,
                    "known_hosts file {} exceeds {} bytes",
                    path.display(),
                    max_bytes
                )
            }
        }
    }
}

impl std::error::Error for KnownHostsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            KnownHostsError::Io(e) => Some(e),
            KnownHostsError::TooLarge { .. } => None,
        }
    }
}

impl From<std::io::Error> for KnownHostsError {
    fn from(e: std::io::Error) -> Self {
        KnownHostsError::Io(e)
    }
}

/// One parsed host-key entry from a `known_hosts` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHostEntry {
    /// Exact 1-based line number in the file.
    pub line_number: usize,
    pub host_pattern: String,
    pub hashed: bool,
    pub key_type: String,
    pub fingerprint: String,
    pub raw_key_b64: String,
}

fn check_regular_bounded(path: &Path, md: &std::fs::Metadata) -> Result<(), KnownHostsError> {
    if !md.is_file() {
        return Err(KnownHostsError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "known_hosts path is not a regular file",
        )));
    }
    if md.len() > MAX_KNOWN_HOSTS_BYTES {
        return Err(KnownHostsError::TooLarge {
            path: path.to_path_buf(),
            max_bytes: MAX_KNOWN_HOSTS_BYTES,
        });
    }
    Ok(())
}

fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>, KnownHostsError> {
    use std::io::Read;
    // Check metadata before opening so a FIFO/special device does not block inside open().
    let md = match std::fs::metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(KnownHostsError::Io(e)),
    };
    check_regular_bounded(path, &md)?;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(KnownHostsError::Io(e)),
    };
    let fmd = file.metadata()?;
    check_regular_bounded(path, &fmd)?;
    let mut buf = Vec::new();
    file.take(MAX_KNOWN_HOSTS_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_KNOWN_HOSTS_BYTES {
        return Err(KnownHostsError::TooLarge {
            path: path.to_path_buf(),
            max_bytes: MAX_KNOWN_HOSTS_BYTES,
        });
    }
    ensure_text(&buf)?;
    Ok(Some(buf))
}

fn parse_entry_line(index: usize, raw: &str) -> Option<KnownHostEntry> {
    let raw = if index == 0 {
        raw.strip_prefix('\u{feff}').unwrap_or(raw)
    } else {
        raw
    };
    let raw = raw.trim();
    if raw.is_empty() || raw.starts_with('#') || raw.starts_with('@') {
        return None;
    }
    let mut it = raw.split_whitespace();
    let (Some(hosts), Some(alg), Some(b64)) = (it.next(), it.next(), it.next()) else {
        return None;
    };
    let key = PublicKey::from_openssh(&format!("{alg} {b64}")).ok()?;
    Some(KnownHostEntry {
        line_number: index + 1,
        host_pattern: hosts.to_string(),
        hashed: hosts.starts_with("|1|"),
        key_type: key.algorithm().as_str().to_string(),
        fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
        raw_key_b64: b64.to_string(),
    })
}

/// List trusted host-key entries in `path`, preserving 1-based line numbers.
/// Missing files return an empty list; comments, blank lines, `@marker` lines, and malformed lines
/// are skipped safely without aborting the list.
pub fn list_entries(path: &Path) -> Result<Vec<KnownHostEntry>, KnownHostsError> {
    let Some(bytes) = read_bounded(path)? else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        if let Some(entry) = parse_entry_line(i, raw) {
            out.push(entry);
        }
    }
    Ok(out)
}

/// Remove the entry at 1-based `line_number` from `path` if and only if that line still parses to
/// a host-key entry whose SHA-256 fingerprint matches `expected_fingerprint`.
/// Preserves all other lines, comments, permissions, and line endings. Returns `Ok(true)` when a
/// line was removed, `Ok(false)` when the file is missing or the line/fingerprint no longer matches.
pub fn remove_entry(
    path: &Path,
    line_number: usize,
    expected_fingerprint: &str,
) -> Result<bool, KnownHostsError> {
    if line_number == 0 {
        return Ok(false);
    }
    let target = resolve_symlinks(path);
    match std::fs::symlink_metadata(&target) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(KnownHostsError::Io(e)),
    }
    let _lock = FileLock::acquire(&target)?;
    let Some(bytes) = read_bounded(&target)? else {
        return Ok(false);
    };
    let mut matched = false;
    let mut kept = Vec::with_capacity(bytes.len());
    for (i, chunk) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
        if i + 1 == line_number {
            let body = chunk
                .strip_suffix(b"\r\n")
                .or_else(|| chunk.strip_suffix(b"\n"))
                .unwrap_or(chunk);
            // The same lossy reading list_entries shows; the bytes that are kept are the original.
            let body_str = String::from_utf8_lossy(body);
            if let Some(entry) = parse_entry_line(i, &body_str)
                && entry.fingerprint == expected_fingerprint
            {
                matched = true;
                continue;
            }
            return Ok(false);
        }
        kept.extend_from_slice(chunk);
    }
    if !matched {
        return Ok(false);
    }
    write_atomic_bytes(&target, &kept)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const K1: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const K2: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF";

    fn key(s: &str) -> PublicKey {
        PublicKey::from_openssh(s).expect("test key")
    }

    #[test]
    fn plain_port_and_wildcard_forms() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(
            &p,
            format!("a.example.com {K1}\n[b.example.com]:2222 {K1}\n*.lab.test,!x.lab.test {K1}\n"),
        )
        .expect("w");
        assert_eq!(
            check(&p, "a.example.com", 22, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
        assert_eq!(
            check(&p, "A.Example.com", 22, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
        assert!(matches!(
            check(&p, "a.example.com", 2222, &key(K1)).expect("c"),
            HostKeyStatus::Unknown { .. }
        ));
        assert_eq!(
            check(&p, "b.example.com", 2222, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
        assert!(matches!(
            check(&p, "b.example.com", 22, &key(K1)).expect("c"),
            HostKeyStatus::Unknown { .. }
        ));
        assert_eq!(
            check(&p, "y.lab.test", 22, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
        assert!(matches!(
            check(&p, "x.lab.test", 22, &key(K1)).expect("c"),
            HostKeyStatus::Unknown { .. }
        ));
    }

    #[test]
    fn a_utf8_bom_and_crlf_line_endings_do_not_hide_the_first_entry() {
        // U2: Windows editors add a BOM and CRLF; without the strip the first host would never match.
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(&p, format!("\u{feff}first.example.com {K1}\r\n# comment\r\n@revoked second.example.com {K2}\r\nthird.example.com {K1}\r\n")).expect("w");
        assert_eq!(
            check(&p, "first.example.com", 22, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
        assert_eq!(
            check(&p, "third.example.com", 22, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
        assert_eq!(
            check(&p, "second.example.com", 22, &key(K2)).expect("c"),
            HostKeyStatus::Revoked
        );
        assert!(!known_algorithms(&p, "first.example.com", 22).is_empty());
        // a BOM on a file with a marker on the first line
        std::fs::write(&p, format!("\u{feff}@revoked first.example.com {K2}\n")).expect("w");
        assert_eq!(
            check(&p, "first.example.com", 22, &key(K2)).expect("c"),
            HostKeyStatus::Revoked
        );
        // replacing keeps the other lines
        std::fs::write(
            &p,
            format!("\u{feff}first.example.com {K1}\r\nother.example.com {K1}\r\n"),
        )
        .expect("w");
        replace(&p, "first.example.com", 22, &key(K2), false).expect("replace");
        assert_eq!(
            check(&p, "first.example.com", 22, &key(K2)).expect("c"),
            HostKeyStatus::Known
        );
        assert_eq!(
            check(&p, "other.example.com", 22, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
    }

    #[test]
    fn hashed_entry_matches() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        let field = host_field("hashed.example.com", 22, true);
        assert!(field.starts_with("|1|"));
        std::fs::write(&p, format!("{field} {K1}\n")).expect("w");
        assert_eq!(
            check(&p, "hashed.example.com", 22, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
        assert!(matches!(
            check(&p, "other.example.com", 22, &key(K1)).expect("c"),
            HostKeyStatus::Unknown { .. }
        ));
        let field = host_field("hashed.example.com", 2200, true);
        std::fs::write(&p, format!("{field} {K1}\n")).expect("w");
        assert_eq!(
            check(&p, "hashed.example.com", 2200, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
    }

    #[test]
    fn changed_key_and_revoked() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(&p, format!("h {K1}\n@revoked h2 {K2}\n")).expect("w");
        assert!(matches!(
            check(&p, "h", 22, &key(K2)).expect("c"),
            HostKeyStatus::Changed { .. }
        ));
        assert_eq!(
            check(&p, "h2", 22, &key(K2)).expect("c"),
            HostKeyStatus::Revoked
        );
    }

    #[test]
    fn append_then_replace() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("sub").join("kh");
        append(&p, "h", 2222, &key(K1), false).expect("a");
        assert_eq!(
            check(&p, "h", 2222, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
        let r = replace(&p, "h", 2222, &key(K2), false).expect("r");
        assert_eq!(r.removed_lines, vec![1]);
        assert_eq!(
            check(&p, "h", 2222, &key(K2)).expect("c"),
            HostKeyStatus::Known
        );
        assert!(matches!(
            check(&p, "h", 2222, &key(K1)).expect("c"),
            HostKeyStatus::Changed { .. }
        ));
    }

    #[test]
    fn unknown_markers_are_skipped_with_a_warning() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(&p, format!("@revokedx h {K1}\n@nonsense h {K1}\n")).expect("w");
        let r = check_full(&p, "h", 22, &key(K1)).expect("c");
        assert!(
            matches!(r.status, HostKeyStatus::Unknown { .. }),
            "an unknown marker must not make a trust line: {:?}",
            r.status
        );
        assert_eq!(r.warnings.len(), 2);
        assert!(known_algorithms(&p, "h", 22).is_empty());
        // The two handled markers still work.
        std::fs::write(&p, format!("@revoked h {K1}\n@cert-authority h {K2}\n")).expect("w");
        assert_eq!(
            check(&p, "h", 22, &key(K1)).expect("c"),
            HostKeyStatus::Revoked
        );
        assert!(matches!(
            check(&p, "h", 22, &key(K2)).expect("c"),
            HostKeyStatus::Unknown { .. }
        ));
    }

    #[test]
    fn replace_never_touches_wildcard_lines_and_trims_comma_lines() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(
            &p,
            format!("# keep me\n*.corp.example {K1}\nweb.corp.example,10.1.2.3 {K1}\nweb.corp.example {K1}\nother.corp.example {K1}\n@revoked web.corp.example {K2}\n"),
        )
        .expect("w");
        let r = replace(&p, "web.corp.example", 22, &key(K2), false).expect("r");
        assert_eq!(r.removed_lines, vec![4]);
        assert_eq!(r.trimmed_lines, vec![3]);
        assert_eq!(r.pattern_lines, vec![2]);
        let after = std::fs::read_to_string(&p).expect("read");
        assert!(
            after.contains(&format!("*.corp.example {K1}")),
            "wildcard line must survive: {after}"
        );
        assert!(
            after.contains(&format!("\n10.1.2.3 {K1}\n")),
            "other name on a comma line must survive: {after}"
        );
        assert!(after.contains(&format!("other.corp.example {K1}")));
        assert!(after.contains("# keep me") && after.contains("@revoked"));
        assert!(!after.contains(&format!("web.corp.example,10.1.2.3 {K1}")));
        // The old key no longer trusts this host through the comma line; other hosts keep theirs.
        assert!(matches!(
            check(&p, "other.corp.example", 22, &key(K1)).expect("c"),
            HostKeyStatus::Known
        ));
        assert_eq!(
            check(&p, "10.1.2.3", 22, &key(K1)).expect("c"),
            HostKeyStatus::Known
        );
    }

    #[test]
    fn replace_handles_a_pattern_only_conflict() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(&p, format!("*.corp.example {K1}\n")).expect("w");
        let before = std::fs::read_to_string(&p).expect("r");
        let status = check(&p, "a.corp.example", 22, &key(K2)).expect("c");
        let HostKeyStatus::Changed { known } = status else {
            panic!("{status:?}")
        };
        assert!(!known[0].literal);
        let r = replace(&p, "a.corp.example", 22, &key(K2), false).expect("r");
        assert_eq!(r.pattern_lines, vec![1]);
        assert!(r.removed_lines.is_empty());
        let after = std::fs::read_to_string(&p).expect("r");
        assert!(after.starts_with(&before), "the pattern line is untouched");
        assert_eq!(
            check(&p, "a.corp.example", 22, &key(K2)).expect("c"),
            HostKeyStatus::Known
        );
    }

    #[cfg(unix)]
    #[test]
    fn writes_are_0600_symlink_safe_and_leave_no_temp_files() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let d = tempfile::tempdir().expect("tmp");
        let real = d.path().join("real_known_hosts");
        std::fs::write(&real, format!("h {K1}\n")).expect("w");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).expect("chmod");
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        replace(&link, "h", 22, &key(K2), false).expect("replace via link");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("m")
                .file_type()
                .is_symlink(),
            "the symlink must survive"
        );
        assert_eq!(
            check(&real, "h", 22, &key(K2)).expect("c"),
            HostKeyStatus::Known
        );
        assert_eq!(
            std::fs::metadata(&real).expect("m").mode() & 0o777,
            0o640,
            "an existing file keeps its mode"
        );
        // New files are 0600 whatever the umask: the mode is asked for, not left to the umask
        // (which a default create would show as 0644 under the usual 022). The umask is
        // process-wide and other tests read it, so it is not changed here.
        let fresh = d.path().join("fresh");
        append(&fresh, "x", 22, &key(K1), false).expect("a");
        replace(&fresh, "x", 22, &key(K2), false).expect("r");
        // Under a umask that already takes group and other read (077, for example) a default
        // 0644 create also ends up 0600, so the check would prove nothing there.
        let um = crate::platform::umask();
        if um & 0o044 == 0o044 {
            assert!(
                std::env::var_os("CI").is_none(),
                "umask {um:03o} would give a default create 0600 too; CI must run this check \
                 under a umask that leaves group or other read (such as 022)"
            );
            eprintln!(
                "skip: umask {um:03o} would give a default create 0600 too; the new-file mode \
                 check needs a umask that leaves group or other read (such as 022)"
            );
        } else {
            assert_eq!(std::fs::metadata(&fresh).expect("m").mode() & 0o777, 0o600);
        }
        let leftovers: Vec<String> = std::fs::read_dir(d.path())
            .expect("dir")
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
            .filter(|n| n.contains(".nekoterm-") && !n.ends_with("-lock"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_failed_restrict_removes_the_new_file_and_an_existing_one_is_left_alone() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        let fail = |_: &Path| Err(std::io::Error::other("no acl"));
        assert!(open_secret(&p, true, &fail).is_err());
        assert!(
            !p.exists(),
            "a file we created and could not protect is removed"
        );
        // An existing file is opened without calling restrict at all.
        std::fs::write(&p, "keep\n").expect("w");
        assert!(open_secret(&p, true, &fail).is_ok());
        assert_eq!(std::fs::read_to_string(&p).expect("r"), "keep\n");
    }

    #[test]
    fn a_failed_restrict_keeps_the_lock_file_and_still_locks() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        let fail = |_: &Path| Err(std::io::Error::other("no acl"));
        let lock = FileLock::acquire_with(&p, &fail).expect("lock despite restrict failure");
        assert!(
            d.path().join("kh.nekoterm-lock").exists(),
            "the lock file is kept"
        );
        drop(lock);
    }

    #[cfg(windows)]
    #[test]
    fn an_existing_known_hosts_keeps_its_inherited_acl() {
        use crate::platform::test_support::dacl_of;
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("known_hosts");
        std::fs::write(&p, format!("h {K1}\n")).expect("w");
        append(&p, "x", 22, &key(K2), false).expect("append");
        assert!(
            !dacl_of(&p).protected,
            "only files we create are restricted"
        );
        assert_eq!(
            check(&p, "x", 22, &key(K2)).expect("c"),
            HostKeyStatus::Known
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_zero_length_known_hosts_left_by_a_crash_gets_the_protected_dacl() {
        use crate::platform::test_support::{dacl_of, expected_sids, sorted_sids};
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("known_hosts");
        // What a crash between create and restrict leaves: empty, inherited DACL.
        std::fs::write(&p, b"").expect("w");
        assert!(!dacl_of(&p).protected);
        append(&p, "x", 22, &key(K1), false).expect("append");
        let acl = dacl_of(&p);
        assert!(acl.protected, "{acl:?}");
        assert_eq!(sorted_sids(&acl), expected_sids());
        assert_eq!(
            check(&p, "x", 22, &key(K1)).expect("check"),
            HostKeyStatus::Known
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_new_known_hosts_gets_the_protected_dacl() {
        use crate::platform::test_support::{dacl_of, expected_sids, sorted_sids};
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("sub").join("known_hosts");
        append(&p, "x", 22, &key(K1), false).expect("append");
        for f in [
            p.clone(),
            d.path().join("sub").join("known_hosts.nekoterm-lock"),
        ] {
            let acl = dacl_of(&f);
            assert!(acl.protected, "{f:?}: {acl:?}");
            assert_eq!(sorted_sids(&acl), expected_sids(), "{f:?}");
        }
        assert!(dacl_of(p.parent().expect("dir")).protected);
        // a rewrite keeps the protection
        replace(&p, "x", 22, &key(K2), false).expect("replace");
        let acl = dacl_of(&p);
        assert!(acl.protected, "{acl:?}");
        assert_eq!(sorted_sids(&acl), expected_sids());
        assert_eq!(
            check(&p, "x", 22, &key(K2)).expect("check"),
            HostKeyStatus::Known
        );
    }

    fn no_bare_lf(s: &str) -> bool {
        s.matches('\n').count() == s.matches("\r\n").count()
    }

    #[test]
    fn append_follows_the_files_line_ending() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(&p, format!("h {K1}\r\n")).expect("w");
        append(&p, "x", 22, &key(K2), false).expect("append");
        let after = std::fs::read_to_string(&p).expect("r");
        assert_eq!(
            after,
            format!("h {K1}\r\nx {K2}\r\n"),
            "CRLF file stays CRLF"
        );
        // No trailing newline: the missing one is added in the file's style.
        std::fs::write(&p, format!("h {K1}\r\nh2 {K1}")).expect("w");
        append(&p, "x", 22, &key(K2), false).expect("append");
        let after = std::fs::read_to_string(&p).expect("r");
        assert_eq!(after, format!("h {K1}\r\nh2 {K1}\r\nx {K2}\r\n"));
        // LF files and new files stay LF, also without a trailing newline.
        std::fs::write(&p, format!("h {K1}\nh2 {K1}")).expect("w");
        append(&p, "x", 22, &key(K2), false).expect("append");
        assert_eq!(
            std::fs::read_to_string(&p).expect("r"),
            format!("h {K1}\nh2 {K1}\nx {K2}\n")
        );
        let fresh = d.path().join("fresh");
        append(&fresh, "x", 22, &key(K2), false).expect("append");
        assert_eq!(
            std::fs::read_to_string(&fresh).expect("r"),
            format!("x {K2}\n")
        );
        // A file without any line ending has no style to follow: LF.
        std::fs::write(&p, format!("h {K1}")).expect("w");
        append(&p, "x", 22, &key(K2), false).expect("append");
        assert_eq!(
            std::fs::read_to_string(&p).expect("r"),
            format!("h {K1}\nx {K2}\n")
        );
    }

    #[test]
    fn replace_keeps_the_files_line_endings() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(
            &p,
            format!("# c\r\na {K1}\r\nb,10.0.0.1 {K1}\r\nc {K1}\r\n"),
        )
        .expect("w");
        // a removed (new key appended), b trimmed.
        replace(&p, "b", 22, &key(K2), false).expect("replace b");
        replace(&p, "a", 22, &key(K2), false).expect("replace a");
        let after = std::fs::read_to_string(&p).expect("r");
        assert!(no_bare_lf(&after), "mixed line endings: {after:?}");
        assert_eq!(
            after,
            format!("# c\r\n10.0.0.1 {K1}\r\nc {K1}\r\nb {K2}\r\na {K2}\r\n")
        );
        // An LF file stays LF.
        std::fs::write(&p, format!("a {K1}\nc {K1}\n")).expect("w");
        replace(&p, "a", 22, &key(K2), false).expect("replace");
        assert_eq!(
            std::fs::read_to_string(&p).expect("r"),
            format!("c {K1}\na {K2}\n")
        );
        // CRLF without a trailing newline: the last kept line gets CRLF.
        std::fs::write(&p, format!("a {K1}\r\nc {K1}")).expect("w");
        replace(&p, "a", 22, &key(K2), false).expect("replace");
        assert_eq!(
            std::fs::read_to_string(&p).expect("r"),
            format!("c {K1}\r\na {K2}\r\n")
        );
        // A mixed file: each kept line keeps its own ending; the new line follows the last one.
        std::fs::write(&p, format!("a {K1}\r\nb {K1}\nc {K1}\r\n")).expect("w");
        replace(&p, "a", 22, &key(K2), false).expect("replace");
        assert_eq!(
            std::fs::read_to_string(&p).expect("r"),
            format!("b {K1}\nc {K1}\r\na {K2}\r\n")
        );
    }

    #[cfg(windows)]
    fn temp_leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("dir")
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
            .filter(|n| n.contains(".nekoterm-") && !n.ends_with("-lock"))
            .collect()
    }

    /// Open `p` the way a program with default sharing does: no FILE_SHARE_DELETE.
    #[cfg(windows)]
    fn hold_without_delete_share(p: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(p)
            .expect("hold")
    }

    #[cfg(windows)]
    #[test]
    fn replace_fails_loudly_when_the_file_stays_held_open_and_cleans_up() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(&p, format!("h {K1}\n")).expect("w");
        let held = hold_without_delete_share(&p);
        let t0 = std::time::Instant::now();
        let r = replace(&p, "h", 22, &key(K2), false);
        let took = t0.elapsed();
        drop(held);
        assert!(
            r.is_err(),
            "the rename cannot succeed while the file is held: {r:?}"
        );
        assert!(
            took < std::time::Duration::from_secs(2),
            "retries are bounded: {took:?}"
        );
        assert!(
            temp_leftovers(d.path()).is_empty(),
            "{:?}",
            temp_leftovers(d.path())
        );
        assert_eq!(
            std::fs::read_to_string(&p).expect("r"),
            format!("h {K1}\n"),
            "the old file is intact"
        );
    }

    #[cfg(windows)]
    #[test]
    fn replace_retries_while_another_process_briefly_holds_the_file() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(&p, format!("h {K1}\n")).expect("w");
        let held = hold_without_delete_share(&p);
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(held);
        });
        let r = replace(&p, "h", 22, &key(K2), false);
        releaser.join().expect("thread");
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(
            check(&p, "h", 22, &key(K2)).expect("c"),
            HostKeyStatus::Known
        );
        assert!(temp_leftovers(d.path()).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn the_lock_file_is_hidden_on_windows() {
        use std::os::windows::fs::MetadataExt;
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("known_hosts");
        append(&p, "x", 22, &key(K1), false).expect("append");
        let attrs = std::fs::metadata(d.path().join("known_hosts.nekoterm-lock"))
            .expect("lock")
            .file_attributes();
        assert_ne!(attrs & 0x2, 0, "FILE_ATTRIBUTE_HIDDEN not set: {attrs:#x}");
        let attrs = std::fs::metadata(&p).expect("kh").file_attributes();
        assert_eq!(attrs & 0x2, 0, "known_hosts itself must stay visible");
    }

    #[test]
    fn concurrent_appends_and_replaces_lose_nothing() {
        let d = tempfile::tempdir().expect("tmp");
        let p = std::sync::Arc::new(d.path().join("kh"));
        let k1 = key(K1);
        let mut hs = Vec::new();
        for t in 0..8 {
            let (p, k1) = (p.clone(), k1.clone());
            hs.push(std::thread::spawn(move || {
                for i in 0..10 {
                    append(&p, &format!("host-{t}-{i}"), 22, &k1, false).expect("append");
                    // A replace of an unrelated host rewrites the file while others append.
                    let k = if i % 2 == 0 { key(K2) } else { key(K1) };
                    replace(&p, &format!("churn-{t}"), 22, &k, false).expect("replace");
                }
            }));
        }
        for h in hs {
            h.join().expect("thread");
        }
        let text = std::fs::read_to_string(&*p).expect("read");
        for t in 0..8 {
            for i in 0..10 {
                assert!(
                    text.lines()
                        .any(|l| l.starts_with(&format!("host-{t}-{i} "))),
                    "lost host-{t}-{i}"
                );
            }
        }
    }

    #[test]
    fn list_entries_handles_missing_plain_hashed_comments_markers_and_malformed() {
        let d = tempfile::tempdir().expect("tmp");
        let missing = d.path().join("does-not-exist");
        assert!(list_entries(&missing).expect("missing").is_empty());

        let p = d.path().join("kh");
        let hashed = host_field("secret.example.com", 22, true);
        let content = format!(
            "\u{feff}# leading comment\n\nplain.example.com {K1} trailing comment\nnot-enough-fields\nbadhost ssh-ed25519 !!!not-base64!!!\n@revoked rev.example.com {K2}\n@cert-authority *.ca.example {K1}\n{hashed} {K2}\n[alt.example.com]:2222 {K1}\n"
        );
        std::fs::write(&p, content).expect("w");

        let entries = list_entries(&p).expect("list");
        assert_eq!(entries.len(), 3);

        assert_eq!(entries[0].line_number, 3);
        assert_eq!(entries[0].host_pattern, "plain.example.com");
        assert!(!entries[0].hashed);
        assert_eq!(entries[0].key_type, "ssh-ed25519");
        assert_eq!(
            entries[0].fingerprint,
            key(K1).fingerprint(HashAlg::Sha256).to_string()
        );
        assert!(entries[0].fingerprint.starts_with("SHA256:"));
        assert_eq!(
            entries[0].raw_key_b64,
            K1.split_whitespace().nth(1).unwrap()
        );

        assert_eq!(entries[1].line_number, 8);
        assert_eq!(entries[1].host_pattern, hashed);
        assert!(entries[1].hashed);
        assert_eq!(
            entries[1].fingerprint,
            key(K2).fingerprint(HashAlg::Sha256).to_string()
        );

        assert_eq!(entries[2].line_number, 9);
        assert_eq!(entries[2].host_pattern, "[alt.example.com]:2222");
        assert!(!entries[2].hashed);
        assert_eq!(entries[2].fingerprint, entries[0].fingerprint);
    }

    #[test]
    fn remove_entry_verifies_fingerprint_and_preserves_comments_and_endings() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        assert!(!remove_entry(&p, 1, "SHA256:abc").expect("missing"));

        let fp1 = key(K1).fingerprint(HashAlg::Sha256).to_string();
        let fp2 = key(K2).fingerprint(HashAlg::Sha256).to_string();
        let original = format!(
            "# keep comment\r\nfirst.example {K1}\r\nsecond.example {K2}\r\nthird.example {K1}"
        );
        std::fs::write(&p, &original).expect("w");

        // Wrong line number or wrong fingerprint refuses removal and leaves file untouched.
        assert!(!remove_entry(&p, 0, &fp1).expect("line 0"));
        assert!(!remove_entry(&p, 1, &fp1).expect("comment line"));
        assert!(!remove_entry(&p, 2, &fp2).expect("mismatched fp"));
        assert!(!remove_entry(&p, 99, &fp1).expect("out of bounds"));
        assert_eq!(std::fs::read_to_string(&p).expect("r"), original);

        // Matching line + fingerprint removes only line 2, preserving CRLF and all other lines.
        assert!(remove_entry(&p, 2, &fp1).expect("remove line 2"));
        assert_eq!(
            std::fs::read_to_string(&p).expect("r"),
            format!("# keep comment\r\nsecond.example {K2}\r\nthird.example {K1}")
        );

        let entries = list_entries(&p).expect("list after remove");
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].line_number, entries[0].host_pattern.as_str()),
            (2, "second.example")
        );
        assert_eq!(
            (entries[1].line_number, entries[1].host_pattern.as_str()),
            (3, "third.example")
        );
    }

    #[test]
    fn list_and_remove_preserve_non_utf8_comments_byte_for_byte() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        let fp1 = key(K1).fingerprint(HashAlg::Sha256).to_string();
        let raw_comment: &[u8] = b"# legacy comment \xff\xfe\xfd end\n";
        let mut content = Vec::new();
        content.extend_from_slice(raw_comment);
        content.extend_from_slice(format!("first.example {K1}\n").as_bytes());
        content.extend_from_slice(b"# second \x80\x81 comment\r\n");
        content.extend_from_slice(format!("second.example {K2}\n").as_bytes());
        std::fs::write(&p, &content).expect("w");

        let entries = list_entries(&p).expect("list");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].line_number, 2);
        assert_eq!(entries[0].host_pattern, "first.example");
        assert_eq!(entries[1].line_number, 4);
        assert_eq!(entries[1].host_pattern, "second.example");

        assert!(remove_entry(&p, 2, &fp1).expect("remove"));
        let after = std::fs::read(&p).expect("read");
        let mut expected = Vec::new();
        expected.extend_from_slice(raw_comment);
        expected.extend_from_slice(b"# second \x80\x81 comment\r\n");
        expected.extend_from_slice(format!("second.example {K2}\n").as_bytes());
        assert_eq!(after, expected);
    }

    /// A Latin-1 comment (a Windows editor, an old tool) is not valid UTF-8.
    fn latin1_file(k: &str) -> Vec<u8> {
        let mut content = b"# caf\xe9 comment\n".to_vec();
        content.extend_from_slice(format!("legacy.example {k}\n").as_bytes());
        content.extend_from_slice(b"# trailing \xe9\n");
        content
    }

    #[test]
    fn a_non_utf8_byte_in_a_comment_does_not_break_the_host_check() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(&p, latin1_file(K1)).expect("w");
        let r = check_full(&p, "legacy.example", 22, &key(K1)).expect("check reads the file");
        assert_eq!(r.status, HostKeyStatus::Known);
        assert!(matches!(
            check(&p, "legacy.example", 22, &key(K2)).expect("check"),
            HostKeyStatus::Changed { .. }
        ));
        assert_eq!(
            known_algorithms(&p, "legacy.example", 22),
            vec![key(K1).algorithm()]
        );
    }

    #[test]
    fn append_and_replace_keep_non_utf8_bytes_of_other_lines() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        let original = latin1_file(K1);
        std::fs::write(&p, &original).expect("w");
        append(&p, "new.example", 22, &key(K2), false).expect("append");
        let after = std::fs::read(&p).expect("r");
        assert!(after.starts_with(&original), "existing bytes are untouched");
        assert!(after.windows(1).any(|w| w == b"\xe9"));
        assert!(!after.windows(3).any(|w| w == "\u{fffd}".as_bytes()));

        // A replace rewrites the file: the other lines must keep their bytes.
        replace(&p, "legacy.example", 22, &key(K2), false).expect("replace");
        let after = std::fs::read(&p).expect("r");
        assert!(after.starts_with(b"# caf\xe9 comment\n"));
        assert!(after.windows(12).any(|w| w == b"# trailing \xe9"));
        assert!(!after.windows(3).any(|w| w == "\u{fffd}".as_bytes()));
        assert!(!String::from_utf8_lossy(&after).contains(&format!("legacy.example {K1}")));
    }

    #[test]
    fn replace_keeps_the_non_utf8_comment_on_an_edited_line() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        let mut content = format!("a.example,b.example {K1} caf").into_bytes();
        content.extend_from_slice(b"\xe9\n");
        std::fs::write(&p, &content).expect("w");
        replace(&p, "a.example", 22, &key(K2), false).expect("replace");
        let after = std::fs::read(&p).expect("r");
        assert!(after.windows(5).any(|w| w == b" caf\xe9"));
        assert!(!after.windows(3).any(|w| w == "\u{fffd}".as_bytes()));
        assert!(after.starts_with(format!("b.example {K1} caf").as_bytes()));
    }

    /// What Windows PowerShell 5.1 `>` writes: UTF-16LE with a BOM.
    fn utf16le_file(text: &str) -> Vec<u8> {
        let mut out = vec![0xff, 0xfe];
        for u in text.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out
    }

    #[test]
    fn a_utf16_known_hosts_is_refused_with_a_clear_error_and_never_appended_to() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        let original = utf16le_file(&format!("@revoked legacy.example {K1}\r\n"));
        std::fs::write(&p, &original).expect("w");
        let want = |e: &std::io::Error| {
            e.to_string().contains("UTF-16") && e.to_string().contains("UTF-8")
        };
        let e = check(&p, "legacy.example", 22, &key(K1))
            .expect_err("a UTF-16 file is not read as empty");
        assert!(want(&e), "{e}");
        let e = append(&p, "new.example", 22, &key(K2), false).expect_err("never appended to");
        assert!(want(&e), "{e}");
        let e = replace(&p, "legacy.example", 22, &key(K2), false).expect_err("never rewritten");
        assert!(want(&e), "{e}");
        assert!(list_entries(&p).is_err());
        assert_eq!(
            std::fs::read(&p).expect("r"),
            original,
            "the file is untouched"
        );
        // A file with a NUL byte anywhere is not text either.
        std::fs::write(&p, b"# a\0b\n").expect("w");
        assert!(check(&p, "legacy.example", 22, &key(K1)).is_err());
    }

    #[test]
    fn remove_entry_removes_a_line_that_is_not_valid_utf8_and_keeps_the_rest_byte_for_byte() {
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        let fp1 = key(K1).fingerprint(HashAlg::Sha256).to_string();
        let mut content = format!("first.example {K1} caf").into_bytes();
        content.extend_from_slice(b"\xe9\n# keep \xff\n");
        content.extend_from_slice(format!("second.example {K2}\n").as_bytes());
        std::fs::write(&p, &content).expect("w");
        let entries = list_entries(&p).expect("list");
        assert_eq!(entries[0].line_number, 1, "the UI shows the entry");
        assert!(remove_entry(&p, 1, &fp1).expect("the entry can be removed"));
        let mut expected = b"# keep \xff\n".to_vec();
        expected.extend_from_slice(format!("second.example {K2}\n").as_bytes());
        assert_eq!(std::fs::read(&p).expect("r"), expected);
    }

    #[test]
    fn replace_splits_the_host_field_where_the_parser_does() {
        // U+00A0 separates fields for the parser (Unicode white space), not only ASCII blanks.
        let d = tempfile::tempdir().expect("tmp");
        let p = d.path().join("kh");
        std::fs::write(&p, format!("a.example,b.example\u{a0}{K1}\n")).expect("w");
        replace(&p, "a.example", 22, &key(K2), false).expect("replace");
        assert_eq!(
            check(&p, "b.example", 22, &key(K1)).expect("check"),
            HostKeyStatus::Known,
            "the other name keeps its key: {:?}",
            std::fs::read_to_string(&p)
        );
    }

    #[test]
    fn list_entries_rejects_non_regular_files() {
        let d = tempfile::tempdir().expect("tmp");
        assert!(list_entries(d.path()).is_err());

        #[cfg(unix)]
        {
            let fifo = d.path().join("fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(status.success());
            let err = list_entries(&fifo).expect_err("fifo must be rejected without blocking");
            assert!(matches!(
                err,
                KnownHostsError::Io(ref e) if e.kind() == std::io::ErrorKind::InvalidInput
            ));
        }
    }
}
