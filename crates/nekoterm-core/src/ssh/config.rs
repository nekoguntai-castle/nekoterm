//! `~/.ssh/config` reader: resolves a host alias into [`ConnectOptions`] and
//! lists the concrete `Host` entries.
//!
//! Written here instead of using `russh-config` (0.65.3), which has no `Include`,
//! no `Match`, rejects a file that starts with global options before the first
//! `Host`, does not read `Key=value`, `ServerAliveInterval`, `IdentitiesOnly`,
//! `ConnectTimeout` or the forward directives, and cannot list hosts.
//!
//! Supported: `Host` (wildcards, negation), `Match` with `all`, `host`,
//! `originalhost`, `user`, `localuser`, `final` (treated as true, evaluated in
//! file order) and negation of those; `Include` (globs, relative to the config's
//! directory, `~`; inside a `Host`/`Match` block the include inherits that
//! condition); first-value-wins semantics; `%h %n %p %r %u %d %%` tokens;
//! quotes, `Key=value`, `#` comments.
//!
//! Not supported (a warning is recorded when a `Match` uses them): `Match exec`,
//! `canonical`, `localnetwork`, `tagged`, `command`, `sessiontype`; also ignored:
//! `CanonicalizeHostname`, `ControlMaster`/`ControlPath`, `ProxyUseFdpass`,
//! GSSAPI, `${ENV}` expansion, `SendEnv`.

use super::error::SshError;
use super::names;
use super::options::{
    AuthMethod, ConnectOptions, Endpoint, ForwardSpec, Proxy, StrictHostKeyChecking,
    default_auth_order,
};
use super::util::{expand_tilde, home_dir, local_user, wildcard_match};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use std::sync::{Arc, Mutex};

/// What the cache remembers of one dependency: modification time, size, and for a directory a
/// digest of the names in it (a file added within the same timestamp tick does not move the
/// directory's modification time on every file system).
type Stamp = Option<(std::time::SystemTime, u64, u64)>;

/// A dependency modified this recently may change again without its timestamp moving (coarse
/// file-system clocks), so an entry holding one is not trusted: it is parsed again.
const RACY_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

struct CacheEntry {
    path: PathBuf,
    snap: CachedConfig,
}

/// A parsed config together with what it was built from: the stamps of every file and directory it
/// depends on, taken right after the parse. The cache keeps one, and [`SshConfig::cached_snapshot`]
/// hands it out without touching the disk, so the holder can tell how far to trust it.
///
/// Policy: a caller that may do I/O and needs current data calls [`SshConfig::load_cached`] (it
/// checks the stamps itself and parses again when they differ). A caller that must not do I/O
/// (it holds a lock) takes the snapshot and, if [`is_fresh`](Self::is_fresh) is not something it
/// can afford to ask, uses it as it is: the last parse stands, and whoever can do I/O refreshes it
/// before the lock is taken.
#[derive(Clone)]
pub struct CachedConfig {
    cfg: Arc<SshConfig>,
    stamps: Vec<Stamp>,
    /// False when a dependency was modified within [`RACY_WINDOW`] of being stamped.
    settled: bool,
}

impl CachedConfig {
    /// Stamp the dependencies of a config that was just parsed.
    fn new(cfg: Arc<SshConfig>) -> CachedConfig {
        // Stamped after the parse: a write that landed during the parse is then either seen as
        // recent (not settled, so parsed again next time) or changes a stamp on the next call.
        let stamps = stamps(&cfg.deps);
        let settled = settled(&stamps, std::time::SystemTime::now());
        CachedConfig {
            cfg,
            stamps,
            settled,
        }
    }

    /// The parsed config, as of when it was parsed.
    pub fn config(&self) -> &Arc<SshConfig> {
        &self.cfg
    }

    /// Does the parse still match the disk? Looks at the files (a few `stat`s: do not call it where
    /// I/O is not allowed). False also for a parse of files modified so recently that their
    /// timestamps cannot be trusted yet.
    pub fn is_fresh(&self) -> bool {
        self.settled && self.stamps == stamps(&self.cfg.deps)
    }
}

static CACHE: Mutex<Option<CacheEntry>> = Mutex::new(None);

fn listing_digest(dir: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut names: Vec<std::ffi::OsString> = std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect())
        .unwrap_or_default();
    names.sort();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    names.hash(&mut h);
    h.finish()
}

fn stamp(p: &Path) -> Stamp {
    let m = std::fs::metadata(p).ok()?;
    let listing = if m.is_dir() { listing_digest(p) } else { 0 };
    Some((
        m.modified().unwrap_or(std::time::UNIX_EPOCH),
        m.len(),
        listing,
    ))
}

fn stamps(deps: &[PathBuf]) -> Vec<Stamp> {
    deps.iter().map(|p| stamp(p)).collect()
}

fn settled(stamps: &[Stamp], now: std::time::SystemTime) -> bool {
    stamps
        .iter()
        .flatten()
        .all(|(m, _, _)| now.duration_since(*m).is_ok_and(|age| age >= RACY_WINDOW))
}

const MAX_INCLUDE_DEPTH: usize = 16;
const MAX_JUMP_DEPTH: usize = 5;

#[derive(Debug, Clone)]
enum Criterion {
    All,
    Final,
    Host(Vec<String>),
    OriginalHost(Vec<String>),
    User(Vec<String>),
    LocalUser(Vec<String>),
    Unsupported,
}

#[derive(Debug, Clone)]
enum Cond {
    Always,
    Host(Vec<String>),
    Match(Vec<(bool, Criterion)>),
    And(Box<Cond>, Box<Cond>),
}

fn and_cond(outer: Cond, inner: Cond) -> Cond {
    match outer {
        Cond::Always => inner,
        _ => Cond::And(Box::new(outer), Box::new(inner)),
    }
}

#[derive(Debug, Clone)]
struct Directive {
    key: String,
    args: Vec<String>,
    /// Why this line cannot be used (a `Port` that is not a port): the sentence for the person,
    /// with file, line and block. Resolving a host this line applies to is refused with it.
    problem: Option<String>,
}

/// A TCP port a `Port` line may name: 1 to 65535.
fn valid_port(v: &str) -> Option<u16> {
    v.parse::<u16>().ok().filter(|p| *p != 0)
}

/// How a block is named in a message: its `Host` patterns, or what it is otherwise.
fn block_label(cond: &Cond) -> String {
    match cond {
        Cond::Always => "the top of the file".to_string(),
        Cond::Host(p) => format!("Host {}", p.join(" ")),
        Cond::Match(_) => "a Match block".to_string(),
        Cond::And(_, inner) => block_label(inner),
    }
}

#[derive(Debug, Clone)]
struct Block {
    cond: Cond,
    dirs: Vec<Directive>,
    file: PathBuf,
    line: usize,
}

/// A parsed config (all included files merged in order).
#[derive(Debug, Clone, Default)]
pub struct SshConfig {
    blocks: Vec<Block>,
    /// Things that were skipped or unsupported while reading.
    pub warnings: Vec<String>,
    /// Every file (and the directory of every `Include` pattern) that was looked at, so a cache
    /// can tell whether the parse is still current.
    deps: Vec<PathBuf>,
}

/// A concrete host from the config, for discovery and import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSummary {
    pub alias: String,
    pub hostname: String,
    pub user: Option<String>,
    pub port: u16,
    pub identity_files: Vec<PathBuf>,
    pub proxy_jump: Option<String>,
    pub proxy_command: Option<String>,
    pub jumps: Vec<Endpoint>,
    pub forward_x11: bool,
    pub forward_x11_trusted: bool,
    pub source: PathBuf,
    pub line: usize,
}

/// The result of resolving an alias.
#[derive(Debug, Clone)]
pub struct ResolvedHost {
    pub alias: String,
    pub options: ConnectOptions,
    /// The user name came from the caller or from a `User` line of ssh_config. False: it is the
    /// local account name, filled in because nothing said otherwise.
    pub user_known: bool,
    /// A `PreferredAuthentications` line applied to this host, so `options.target.auth` is an order
    /// the user chose (minus what other lines switched off), not the default one.
    pub preferred_auth_explicit: bool,
    /// A `ServerAliveInterval` line applied to this host.
    pub keepalive_explicit: bool,
    /// A `ConnectTimeout` line applied to this host.
    pub connect_timeout_explicit: bool,
    pub warnings: Vec<String>,
}

/// OpenSSH time format (`sshd_config` TIME FORMATS): seconds, or a sum of `<n>[smhdw]` parts
/// (`90`, `20m`, `1h30m`). `None` for anything else, including overflow.
fn parse_time_secs(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut total: u64 = 0;
    let mut num = String::new();
    let mut seen = false;
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let mult: u64 = match c.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 604_800,
            _ => return None,
        };
        let n: u64 = num.parse().ok()?;
        total = total.checked_add(n.checked_mul(mult)?)?;
        num.clear();
        seen = true;
    }
    if !num.is_empty() {
        // Trailing bare digits are seconds.
        total = total.checked_add(num.parse::<u64>().ok()?)?;
        seen = true;
    }
    seen.then_some(total)
}

fn tokenize(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut has = false;
    for c in s.chars() {
        match c {
            '"' => {
                in_q = !in_q;
                has = true;
            }
            c if c.is_whitespace() && !in_q => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            '#' if !in_q && !has => break,
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

/// Split `Key value`, `Key=value` and `Key = value`.
fn split_key(line: &str) -> Option<(String, Vec<String>)> {
    let line = line.trim();
    let end = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = line[..end].to_lowercase();
    let rest = line[end..]
        .trim_start()
        .trim_start_matches('=')
        .trim_start();
    Some((key, tokenize(rest)))
}

fn parse_criteria(
    args: &[String],
    warnings: &mut Vec<String>,
    file: &Path,
    line: usize,
) -> Vec<(bool, Criterion)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let raw = args[i].to_lowercase();
        let (neg, name) = match raw.strip_prefix('!') {
            Some(n) => (true, n.to_string()),
            None => (false, raw),
        };
        i += 1;
        let list = |args: &[String], i: &mut usize| -> Vec<String> {
            let v = args
                .get(*i)
                .map(|s| s.split(',').map(str::to_string).collect())
                .unwrap_or_default();
            *i += 1;
            v
        };
        let c = match name.as_str() {
            "all" => Criterion::All,
            "final" => Criterion::Final,
            "host" => Criterion::Host(list(args, &mut i)),
            "originalhost" => Criterion::OriginalHost(list(args, &mut i)),
            "user" => Criterion::User(list(args, &mut i)),
            "localuser" => Criterion::LocalUser(list(args, &mut i)),
            other => {
                // These take one argument, except `canonical`, `final`, `all`.
                if !matches!(other, "canonical") {
                    i += 1;
                }
                warnings.push(format!(
                    "{}:{line}: Match {other} is not supported; the block never matches",
                    file.display()
                ));
                Criterion::Unsupported
            }
        };
        out.push((neg, c));
    }
    out
}

fn match_list(patterns: &[String], value: &str) -> bool {
    let mut hit = false;
    for p in patterns {
        let (neg, pat) = match p.strip_prefix('!') {
            Some(x) => (true, x),
            None => (false, p.as_str()),
        };
        if wildcard_match(pat, value) {
            if neg {
                return false;
            }
            hit = true;
        }
    }
    hit
}

struct Facts<'a> {
    original: &'a str,
    host: &'a str,
    user: &'a str,
    local_user: &'a str,
}

fn cond_matches(c: &Cond, f: &Facts<'_>) -> bool {
    match c {
        Cond::Always => true,
        Cond::Host(pats) => match_list(pats, f.original),
        Cond::And(a, b) => cond_matches(a, f) && cond_matches(b, f),
        Cond::Match(cs) => cs.iter().all(|(neg, c)| {
            let r = match c {
                Criterion::All | Criterion::Final => true,
                Criterion::Host(p) => match_list(p, f.host),
                Criterion::OriginalHost(p) => match_list(p, f.original),
                Criterion::User(p) => match_list(p, f.user),
                Criterion::LocalUser(p) => match_list(p, f.local_user),
                Criterion::Unsupported => return false,
            };
            r != *neg
        }),
    }
}

/// The most an included file may hold. OpenSSH configs are a few kilobytes; a glob such as
/// `~/.ssh/*` also matches disk images, sockets and backups.
const MAX_INCLUDED_BYTES: u64 = 1024 * 1024;

enum IncludeSkip {
    /// Missing, not text or not readable: skipped without a word, as before.
    Unreadable,
    /// Not something a config can be read from: skipped with this reason in the warnings.
    Refused(String),
}

/// The text of an included file. Only a regular file of at most [`MAX_INCLUDED_BYTES`] is read:
/// a named pipe would block the reader forever, and a huge file would be held whole in memory.
/// The kind is checked before the file is opened (opening a pipe is what blocks), and the read
/// itself is capped in case the file grew in between.
fn read_included(path: &Path) -> Result<String, IncludeSkip> {
    use std::io::Read as _;
    let meta = std::fs::metadata(path).map_err(|_| IncludeSkip::Unreadable)?;
    if meta.is_dir() {
        // A folder a glob matched (`config.d/*`): nothing to read, nothing to report.
        return Err(IncludeSkip::Unreadable);
    }
    if !meta.is_file() {
        return Err(IncludeSkip::Refused("it is not a regular file".into()));
    }
    if meta.len() > MAX_INCLUDED_BYTES {
        return Err(IncludeSkip::Refused(format!(
            "it is larger than {} KiB",
            MAX_INCLUDED_BYTES / 1024
        )));
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_INCLUDED_BYTES + 1).read_to_string(&mut text))
        .map_err(|_| IncludeSkip::Unreadable)?;
    if text.len() as u64 > MAX_INCLUDED_BYTES {
        return Err(IncludeSkip::Refused(format!(
            "it is larger than {} KiB",
            MAX_INCLUDED_BYTES / 1024
        )));
    }
    Ok(text)
}

/// Expand `*`/`?` per path component. A plain path is returned as is.
fn expand_glob(pattern: &Path) -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::new()];
    let mut first = true;
    for comp in pattern.components() {
        let name = comp.as_os_str().to_string_lossy().to_string();
        let mut next = Vec::new();
        for base in &paths {
            if name.contains('*') || name.contains('?') {
                let dir = if base.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    base.clone()
                };
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    let mut names: Vec<String> = rd
                        .filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect();
                    names.sort();
                    for n in names {
                        if !n.starts_with('.') && wildcard_match(&name, &n) {
                            next.push(base.join(n));
                        }
                    }
                }
            } else if first {
                next.push(PathBuf::from(comp.as_os_str()));
            } else {
                next.push(base.join(comp.as_os_str()));
            }
        }
        paths = next;
        first = false;
    }
    paths
}

impl SshConfig {
    /// Parse `text`; relative `Include`s resolve against `base_dir`.
    pub fn parse(text: &str, source: &Path, base_dir: &Path) -> SshConfig {
        let mut cfg = SshConfig::default();
        cfg.deps.push(source.to_path_buf());
        let mut seen = HashSet::new();
        cfg.read(text, source, base_dir, 0, Cond::Always, &mut seen);
        cfg
    }

    /// Read `path` (missing file: an empty config).
    pub fn load(path: &Path) -> Result<SshConfig, SshError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(SshError::Config(format!(
                    "cannot read {}: {e}",
                    path.display()
                )));
            }
        };
        let base = path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        Ok(SshConfig::parse(&text, path, &base))
    }

    /// `$NEKOTERM_SSH_CONFIG`, else `~/.ssh/config`.
    pub fn default_path() -> PathBuf {
        crate::platform::default_ssh_config()
    }

    pub fn load_default() -> Result<SshConfig, SshError> {
        SshConfig::load(&SshConfig::default_path())
    }

    /// [`SshConfig::load_default`] through a process-wide cache keyed by the path, and the
    /// modification time and size of the file and of every file or directory it includes. A
    /// changed file is parsed again on the next call; an unchanged one costs a few `stat`s, so
    /// thousands of lookups (an export of thousands of alias bookmarks) parse once.
    pub fn load_default_cached() -> Result<Arc<SshConfig>, SshError> {
        SshConfig::load_cached(&SshConfig::default_path())
    }

    /// [`SshConfig::load_default_cached`] for an explicit path.
    pub fn load_cached(path: &Path) -> Result<Arc<SshConfig>, SshError> {
        let path = path.to_path_buf();
        {
            let g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = g.as_ref().filter(|e| e.path == path && e.snap.is_fresh()) {
                return Ok(e.snap.cfg.clone());
            }
        }
        // Parse outside the cache lock; two threads may both parse, the result is the same.
        let cfg = Arc::new(SshConfig::load(&path)?);
        *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(CacheEntry {
            path,
            snap: CachedConfig::new(cfg.clone()),
        });
        Ok(cfg)
    }

    /// What the cache holds for the current default path, **without looking at the disk** (no
    /// `stat`, no parse): for callers that must not do I/O (they hold a lock). `None` when nothing
    /// was cached yet. The answer says how it was built ([`CachedConfig::is_fresh`]); see there for
    /// the policy on stale data.
    pub fn cached_snapshot() -> Option<CachedConfig> {
        SshConfig::cached_snapshot_of(&SshConfig::default_path())
    }

    /// [`SshConfig::cached_snapshot`] for an explicit path.
    pub fn cached_snapshot_of(path: &Path) -> Option<CachedConfig> {
        let g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref()
            .filter(|e| e.path == path)
            .map(|e| e.snap.clone())
    }

    fn read(
        &mut self,
        text: &str,
        file: &Path,
        base: &Path,
        depth: usize,
        inherit: Cond,
        seen: &mut HashSet<PathBuf>,
    ) {
        let mut cur = Block {
            cond: inherit.clone(),
            dirs: Vec::new(),
            file: file.to_path_buf(),
            line: 0,
        };
        // A UTF-8 BOM (Windows editors) would otherwise glue itself to the first keyword.
        // This runs for every file, included ones too.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for (n, raw) in text.lines().enumerate() {
            let line_no = n + 1;
            let t = raw.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let Some((key, args)) = split_key(t) else {
                continue;
            };
            match key.as_str() {
                "host" => {
                    self.push(std::mem::replace(
                        &mut cur,
                        Block {
                            cond: and_cond(inherit.clone(), Cond::Host(args)),
                            dirs: Vec::new(),
                            file: file.to_path_buf(),
                            line: line_no,
                        },
                    ));
                }
                "match" => {
                    let crit = parse_criteria(&args, &mut self.warnings, file, line_no);
                    self.push(std::mem::replace(
                        &mut cur,
                        Block {
                            cond: and_cond(inherit.clone(), Cond::Match(crit)),
                            dirs: Vec::new(),
                            file: file.to_path_buf(),
                            line: line_no,
                        },
                    ));
                }
                "include" => {
                    if depth >= MAX_INCLUDE_DEPTH {
                        self.warnings.push(format!(
                            "{}:{line_no}: Include nested too deeply",
                            file.display()
                        ));
                        continue;
                    }
                    for pat in &args {
                        let p = expand_tilde(pat);
                        let p = if p.is_absolute() { p } else { base.join(p) };
                        // A file added to the pattern's directory changes the directory's stamp.
                        self.deps.push(p.clone());
                        if let Some(dir) = p.parent() {
                            self.deps.push(dir.to_path_buf());
                        }
                        for f in expand_glob(&p) {
                            self.deps.push(f.clone());
                            let canon = std::fs::canonicalize(&f).unwrap_or_else(|_| f.clone());
                            if !seen.insert(canon.clone()) {
                                // Same file included twice is legal but usually a loop.
                                if depth > 0 {
                                    continue;
                                }
                            }
                            let inc = match read_included(&f) {
                                Ok(t) => t,
                                Err(IncludeSkip::Unreadable) => continue,
                                Err(IncludeSkip::Refused(why)) => {
                                    self.warnings.push(format!(
                                        "{}:{line_no}: Include {} skipped: {why}",
                                        file.display(),
                                        f.display()
                                    ));
                                    continue;
                                }
                            };
                            // The included text runs under the condition of the surrounding block.
                            let cond = cur.cond.clone();
                            self.push(std::mem::replace(
                                &mut cur,
                                Block {
                                    cond: cond.clone(),
                                    dirs: Vec::new(),
                                    file: file.to_path_buf(),
                                    line: line_no,
                                },
                            ));
                            self.read(&inc, &f, base, depth + 1, cond, seen);
                            seen.remove(&canon);
                        }
                    }
                }
                _ => {
                    if cur.line == 0 {
                        cur.line = line_no;
                    }
                    let problem = (key == "port")
                        .then(|| args.first())
                        .flatten()
                        .filter(|v| valid_port(v).is_none())
                        .map(|v| {
                            format!(
                                "{}:{line_no}: Port {v:?} is not a port number (1 to 65535), in the block \"{}\"",
                                file.display(),
                                block_label(&cur.cond)
                            )
                        });
                    if let Some(p) = &problem {
                        self.warnings
                            .push(format!("{p}; the host is not used until it is fixed"));
                    }
                    cur.dirs.push(Directive { key, args, problem });
                }
            }
        }
        self.push(cur);
    }

    fn push(&mut self, b: Block) {
        if !b.dirs.is_empty() || matches!(b.cond, Cond::Host(_)) {
            self.blocks.push(b);
        }
    }

    /// Concrete (non-wildcard) host aliases in file order.
    pub fn list_hosts(&self) -> Vec<HostSummary> {
        self.list_hosts_with_warnings().0
    }

    /// Concrete (non-wildcard) host aliases in file order, plus any config/resolution warnings.
    pub fn list_hosts_with_warnings(&self) -> (Vec<HostSummary>, Vec<String>) {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut warnings: Vec<String> = self.warnings.clone();
        let mut seen_warnings: HashSet<String> = warnings.iter().cloned().collect();
        for b in &self.blocks {
            let Cond::Host(pats) = &b.cond else { continue };
            for p in pats {
                if p.contains(['*', '?', '!']) || !seen.insert(p.clone()) {
                    continue;
                }
                if let Ok(r) = self.resolve(p, None, None) {
                    let proxy_jump = self
                        .raw_values(p, "proxyjump")
                        .into_iter()
                        .next()
                        .filter(|v| !v.eq_ignore_ascii_case("none"));
                    let proxy_command = match &r.options.proxy {
                        Some(Proxy::Command { command, .. }) => Some(command.clone()),
                        _ => None,
                    };
                    for w in r.warnings {
                        if seen_warnings.insert(w.clone()) {
                            warnings.push(w);
                        }
                    }
                    out.push(HostSummary {
                        alias: p.clone(),
                        hostname: r.options.target.host.clone(),
                        user: r.user_known.then(|| r.options.target.user.clone()),
                        port: r.options.target.port,
                        identity_files: r.options.target.identity_files.clone(),
                        proxy_jump,
                        proxy_command,
                        jumps: r.options.jumps.clone(),
                        forward_x11: r.options.forward_x11,
                        forward_x11_trusted: r.options.forward_x11_trusted,
                        source: b.file.clone(),
                        line: b.line,
                    });
                }
            }
        }
        (out, warnings)
    }

    /// Does any non-wildcard `Host` line name this alias?
    pub fn has_alias(&self, alias: &str) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(&b.cond, Cond::Host(p) if p.iter().any(|x| x == alias)))
    }

    /// Collect directives applying to `alias`, in order, honouring `Match` facts
    /// that depend on earlier `HostName`/`User` directives (and any explicit CLI/bookmark user).
    fn collect(&self, alias: &str, local: &str, explicit_user: Option<&str>) -> Vec<&Directive> {
        let mut host = alias.to_string();
        let (mut user, mut got_user) = match explicit_user.filter(|u| !u.is_empty()) {
            Some(u) => (u.to_string(), true),
            None => (local.to_string(), false),
        };
        let mut got_host = false;
        let mut out = Vec::new();
        for b in &self.blocks {
            let facts = Facts {
                original: alias,
                host: &host,
                user: &user,
                local_user: local,
            };
            if !cond_matches(&b.cond, &facts) {
                continue;
            }
            for d in &b.dirs {
                match d.key.as_str() {
                    "hostname" if !got_host => {
                        if let Some(v) = d.args.first() {
                            host = v.replace("%h", alias);
                            got_host = true;
                        }
                    }
                    "user" if !got_user => {
                        if let Some(v) = d.args.first() {
                            user = v.clone();
                            got_user = true;
                        }
                    }
                    _ => {}
                }
                out.push(d);
            }
        }
        out
    }

    fn raw_values(&self, alias: &str, key: &str) -> Vec<String> {
        self.collect(alias, &local_user(), None)
            .into_iter()
            .filter(|d| d.key == key)
            .map(|d| d.args.join(" "))
            .collect()
    }

    /// Resolve an alias (or plain host name) into connection options.
    /// `user` / `port` are explicit overrides, as in `ssh user@host -p N`.
    pub fn resolve(
        &self,
        alias: &str,
        user: Option<&str>,
        port: Option<u16>,
    ) -> Result<ResolvedHost, SshError> {
        self.resolve_depth(alias, user, port, 0)
    }

    fn resolve_depth(
        &self,
        alias: &str,
        user: Option<&str>,
        port: Option<u16>,
        depth: usize,
    ) -> Result<ResolvedHost, SshError> {
        let local = local_user();
        let dirs = self.collect(alias, &local, user);
        let mut warnings = Vec::new();
        let first = |k: &str| {
            dirs.iter()
                .find(|d| d.key == k)
                .and_then(|d| d.args.first().cloned())
        };
        let all =
            |k: &str| -> Vec<&Directive> { dirs.iter().filter(|d| d.key == k).copied().collect() };
        let yes = |v: &str| matches!(v.to_lowercase().as_str(), "yes" | "true" | "on");

        let hostname = first("hostname").map_or_else(
            || alias.to_string(),
            |h| h.replace("%h", alias).replace("%%", "%"),
        );
        let user_known = user.is_some() || first("user").is_some();
        let user = user
            .map(str::to_string)
            .or_else(|| first("user"))
            .unwrap_or_else(|| local.clone());
        // A `Port` line that is not a port never falls back to 22 (another service): the host is
        // refused with the line named, as OpenSSH refuses a bad port. A typed port is checked too.
        if let Some(d) = dirs.iter().find(|d| d.key == "port")
            && let Some(p) = &d.problem
        {
            return Err(SshError::Config(p.clone()));
        }
        if port == Some(0) {
            return Err(SshError::Config("port 0 is not a port (1 to 65535)".into()));
        }
        let port = port
            .or_else(|| first("port").and_then(|p| valid_port(&p)))
            .unwrap_or(22);
        let home = home_dir()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_default();
        // Host and user end up in process arguments, remote commands and file names: refuse
        // anything odd now, wherever the string came from (typed target, alias, HostName, User).
        names::check_host(&hostname)?;
        names::check_user(&user)?;
        let tokens = names::Tokens {
            host: &hostname,
            alias,
            port,
            user: &user,
            local_user: &local,
            home: &home,
        };
        // File names: substitute as they are. (Command lines are expanded later, per value checked.)
        let expand = |s: &str| -> String {
            names::expand(s, &tokens, names::Context::Path).unwrap_or_else(|_| s.to_string())
        };

        let mut ep = Endpoint::new(hostname.clone(), port, user.clone());
        for d in all("identityfile") {
            if let Some(v) = d.args.first()
                && v != "none"
            {
                ep.identity_files.push(expand_tilde(&expand(v)));
            }
        }
        for d in all("certificatefile") {
            if let Some(v) = d.args.first()
                && v != "none"
            {
                ep.certificate_files.push(expand_tilde(&expand(v)));
            }
        }
        ep.identities_only = first("identitiesonly").is_some_and(|v| yes(&v));

        // Authentication order.
        let preferred_auth_explicit = first("preferredauthentications").is_some();
        let mut auth: Vec<AuthMethod> = if let Some(p) = first("preferredauthentications") {
            let mut v = Vec::new();
            for name in p.split(',') {
                match name.trim() {
                    "publickey" => {
                        v.push(AuthMethod::Agent);
                        v.push(AuthMethod::PublicKey);
                    }
                    "keyboard-interactive" => v.push(AuthMethod::KeyboardInteractive),
                    "password" => v.push(AuthMethod::Password),
                    other => {
                        warnings.push(format!("PreferredAuthentications {other} is not supported"))
                    }
                }
            }
            v
        } else {
            default_auth_order()
        };
        if first("pubkeyauthentication").is_some_and(|v| !yes(&v)) {
            auth.retain(|m| !matches!(m, AuthMethod::Agent | AuthMethod::PublicKey));
        }
        if first("passwordauthentication").is_some_and(|v| !yes(&v)) {
            auth.retain(|m| *m != AuthMethod::Password);
        }
        if first("kbdinteractiveauthentication")
            .or_else(|| first("challengeresponseauthentication"))
            .is_some_and(|v| !yes(&v))
        {
            auth.retain(|m| *m != AuthMethod::KeyboardInteractive);
        }
        if let Some(agent) = first("identityagent") {
            if agent == "none" {
                auth.retain(|m| *m != AuthMethod::Agent);
            } else if agent != "SSH_AUTH_SOCK" {
                ep.agent_socket = Some(expand_tilde(&expand(&agent)));
            }
        }
        ep.auth = auth;

        let mut opts = ConnectOptions {
            target: ep,
            ..ConnectOptions::default()
        };
        let mut keepalive_explicit = false;
        if let Some(v) = first("serveraliveinterval").and_then(|v| v.parse::<u64>().ok()) {
            opts.keepalive_interval_secs = (v > 0).then_some(v);
            keepalive_explicit = true;
        }
        if let Some(v) = first("serveralivecountmax").and_then(|v| v.parse::<u32>().ok()) {
            opts.keepalive_max = v.max(1);
        }
        let mut connect_timeout_explicit = false;
        if let Some(v) = first("connecttimeout").and_then(|v| v.parse::<u64>().ok()) {
            opts.connect_timeout_secs = v.max(1);
            connect_timeout_explicit = true;
        }
        if let Some(v) = first("stricthostkeychecking") {
            opts.strict_host_key_checking = match v.to_lowercase().as_str() {
                "yes" | "true" => StrictHostKeyChecking::Yes,
                "accept-new" => StrictHostKeyChecking::AcceptNew,
                "no" | "off" | "false" => StrictHostKeyChecking::No,
                _ => StrictHostKeyChecking::Ask,
            };
        }
        if let Some(v) = first("userknownhostsfile")
            && v != "none"
        {
            opts.known_hosts = Some(expand_tilde(&expand(&v)));
        }
        opts.hash_known_hosts = first("hashknownhosts").is_some_and(|v| yes(&v));
        opts.forward_agent = first("forwardagent").is_some_and(|v| yes(&v));
        opts.forward_x11 = first("forwardx11").is_some_and(|v| yes(&v));
        opts.forward_x11_trusted = first("forwardx11trusted").is_some_and(|v| yes(&v));
        if let Some(v) = first("forwardx11timeout") {
            match parse_time_secs(&v) {
                Some(t) => opts.forward_x11_timeout_secs = Some(t),
                None => warnings.push(format!("ForwardX11Timeout: cannot read the time {v:?}")),
            }
        }
        if let Some(v) = first("xauthlocation") {
            opts.xauth_location = Some(expand_tilde(&expand(&v)));
        }
        opts.target.host_key_alias = first("hostkeyalias").filter(|a| names::valid_host(a));
        if let Some(c) = first_joined(&dirs, "remotecommand") {
            // Runs in the remote user's shell: every substituted value must be shell-safe.
            opts.startup_command = Some(
                names::expand(&c, &tokens, names::Context::RemoteShell)
                    .map_err(|e| SshError::Config(format!("RemoteCommand: {e}")))?,
            );
        }
        for d in all("setenv") {
            for kv in &d.args {
                if let Some((k, v)) = kv.split_once('=') {
                    opts.env.push((k.to_string(), v.to_string()));
                }
            }
        }
        // Legacy algorithms requested explicitly.
        const LEGACY: &[&str] = &[
            "diffie-hellman-group1-sha1",
            "diffie-hellman-group14-sha1",
            "diffie-hellman-group-exchange-sha1",
            "ssh-rsa",
            "ssh-dss",
            "aes128-cbc",
            "aes192-cbc",
            "aes256-cbc",
            "3des-cbc",
            "hmac-sha1",
            "hmac-sha1-etm@openssh.com",
        ];
        for k in [
            "kexalgorithms",
            "ciphers",
            "macs",
            "hostkeyalgorithms",
            "pubkeyacceptedalgorithms",
            "pubkeyacceptedkeytypes",
        ] {
            // OpenSSH uses first-match-wins for algorithm lists; `-a,b` removes every algorithm
            // in that argument, and an individual `-algo` token removes only that algorithm.
            if let Some(d) = dirs.iter().find(|d| d.key == k) {
                for a in &d.args {
                    if a.starts_with('-') {
                        continue;
                    }
                    for v in a.split(',') {
                        if v.starts_with('-') {
                            continue;
                        }
                        let v = v.trim_start_matches(['+', '^']);
                        if LEGACY.contains(&v) {
                            opts.legacy_algorithms = true;
                        }
                    }
                }
            }
        }
        // Forwards.
        // No bind address means loopback only (`None`); `*:port` is the explicit way to expose it.
        let split_bind = |s: &str| -> Option<(Option<String>, u16)> {
            match s.rsplit_once(':') {
                Some((h, p)) => {
                    let h = h.trim_matches(['[', ']']);
                    let port: u16 = p.parse().ok()?;
                    Some(((!h.is_empty()).then(|| h.to_string()), port))
                }
                None => Some((None, s.parse().ok()?)),
            }
        };
        for (k, kind) in [("localforward", 0), ("remoteforward", 1)] {
            for d in all(k) {
                let (Some(l), Some(r)) = (d.args.first(), d.args.get(1)) else {
                    continue;
                };
                let Some((bind_host, bind_port)) = split_bind(l) else {
                    warnings.push(format!("{k}: ignored invalid bind port in '{l}'"));
                    continue;
                };
                let (dest_host, dest_port) = match r.rsplit_once(':') {
                    Some((h, p)) => match p.parse::<u16>() {
                        Ok(port) => (h.trim_matches(['[', ']']).to_string(), port),
                        Err(_) => {
                            warnings
                                .push(format!("{k}: ignored invalid destination port in '{r}'"));
                            continue;
                        }
                    },
                    None => continue,
                };
                opts.forwards.push(if kind == 0 {
                    ForwardSpec::Local {
                        bind_host,
                        bind_port,
                        dest_host,
                        dest_port,
                    }
                } else {
                    ForwardSpec::Remote {
                        bind_host,
                        bind_port,
                        dest_host,
                        dest_port,
                    }
                });
            }
        }
        for d in all("dynamicforward") {
            if let Some(l) = d.args.first() {
                let Some((bind_host, bind_port)) = split_bind(l) else {
                    warnings.push(format!(
                        "dynamicforward: ignored invalid bind port in '{l}'"
                    ));
                    continue;
                };
                opts.forwards.push(ForwardSpec::Dynamic {
                    bind_host,
                    bind_port,
                });
            }
        }

        // Jumps and proxy.
        let jump = first("proxyjump").filter(|v| v != "none");
        let command = first_joined(&dirs, "proxycommand").filter(|v| v != "none");
        if let Some(j) = jump {
            if depth >= MAX_JUMP_DEPTH {
                return Err(SshError::Config(
                    "ProxyJump chain is nested too deeply (loop?)".into(),
                ));
            }
            for spec in j.split(',') {
                let (juser, jhost, jport) = parse_target(spec.trim());
                let r = self.resolve_depth(&jhost, juser.as_deref(), jport, depth + 1)?;
                if r.options.proxy.is_some() {
                    warnings.push(format!(
                        "ProxyJump hop {jhost} had a ProxyCommand that cannot be carried over"
                    ));
                }
                let mut hop = r.options.target;
                // A jump host follows its own block for host key handling.
                hop.known_hosts = r.options.known_hosts.clone();
                hop.strict_host_key_checking = Some(r.options.strict_host_key_checking);
                hop.hash_known_hosts = Some(r.options.hash_known_hosts);
                if opts.jumps.is_empty() {
                    if opts.proxy.is_none() {
                        opts.proxy = r.options.proxy;
                    }
                } else if r.options.proxy.is_some() {
                    warnings.push(format!(
                        "ProxyCommand on intermediate jump host '{jhost}' is ignored"
                    ));
                }
                opts.jumps.extend(r.options.jumps);
                opts.jumps.push(hop);
                warnings.extend(r.warnings);
            }
            if command.is_some() {
                warnings.push("ProxyCommand ignored because ProxyJump is set".into());
            }
        } else if let Some(c) = command {
            // Not expanded here: `%h %n %p %r` come from user-controlled strings, so they are
            // substituted (and checked) when the command is about to run, in transport.rs.
            opts.proxy = Some(Proxy::Command {
                command: c,
                name: Some(alias.to_string()),
            });
        }
        warnings.extend(self.warnings.iter().cloned());
        Ok(ResolvedHost {
            alias: alias.to_string(),
            options: opts,
            user_known,
            preferred_auth_explicit,
            keepalive_explicit,
            connect_timeout_explicit,
            warnings,
        })
    }
}

fn first_joined(dirs: &[&Directive], key: &str) -> Option<String> {
    dirs.iter().find(|d| d.key == key).map(|d| d.args.join(" "))
}

/// A typed port: 1 to 65535.
fn checked_port(ps: &str) -> Result<u16, SshError> {
    valid_port(ps).ok_or_else(|| SshError::Config(format!("invalid port '{ps}'")))
}

/// [`parse_target`], then refuse a host or user that is not a plausible name (shell
/// metacharacters, whitespace, a leading `-`, ...). Use this for anything typed or imported.
/// A host alias from ssh_config that is not itself a host name is checked later by
/// [`SshConfig::resolve`], against the `HostName` it maps to.
pub fn parse_target_checked(s: &str) -> Result<(Option<String>, String, Option<u16>), SshError> {
    let (user, rest) = match s.rsplit_once('@') {
        Some((u, r)) if !u.is_empty() => (Some(u.to_string()), r),
        _ => (None, s),
    };
    let (h, p) = if let Some(r) = rest.strip_prefix('[') {
        let (h, tail) = r
            .split_once(']')
            .ok_or_else(|| SshError::Config("unclosed '[' in host target".into()))?;
        let port = if tail.is_empty() {
            None
        } else if let Some(ps) = tail.strip_prefix(':') {
            Some(checked_port(ps)?)
        } else {
            return Err(SshError::Config(format!(
                "unexpected text after ']' in host target: '{tail}'"
            )));
        };
        (h.to_string(), port)
    } else if let Some((h, ps)) = rest.rsplit_once(':')
        && !h.contains(':')
    {
        (h.to_string(), Some(checked_port(ps)?))
    } else {
        (rest.to_string(), None)
    };
    if let Some(u) = &user {
        names::check_user(u)?;
    }
    names::check_host(&h)?;
    Ok((user, h, p))
}

/// `[user@]host[:port]` (also `[v6]:port`). Does not check the names: see [`parse_target_checked`].
pub fn parse_target(s: &str) -> (Option<String>, String, Option<u16>) {
    let (user, rest) = match s.rsplit_once('@') {
        Some((u, r)) if !u.is_empty() => (Some(u.to_string()), r),
        _ => (None, s),
    };
    if let Some(r) = rest.strip_prefix('[')
        && let Some((h, tail)) = r.split_once(']')
    {
        return (
            user,
            h.to_string(),
            tail.strip_prefix(':').and_then(|p| p.parse().ok()),
        );
    }
    match rest.rsplit_once(':') {
        // A bare IPv6 address has several colons and no port.
        Some((h, p)) if !h.contains(':') && p.parse::<u16>().is_ok() => {
            (user, h.to_string(), p.parse().ok())
        }
        _ => (user, rest.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_name_nobody_gave_is_not_known() {
        let c = cfg("Host web\n  User alice\nHost *\n  Port 22\n");
        assert!(
            !c.resolve("plain.example.com", None, None)
                .expect("r")
                .user_known
        );
        assert!(
            c.resolve("plain.example.com", Some("bob"), None)
                .expect("r")
                .user_known
        );
        assert!(c.resolve("web", None, None).expect("r").user_known);
        let c = cfg("Host *\n  User everyone\n");
        assert!(c.resolve("anything", None, None).expect("r").user_known);
    }

    #[test]
    fn an_explicit_preferred_authentications_is_reported() {
        let c = cfg(
            "Host kbd\n  PreferredAuthentications keyboard-interactive,password\nHost *\n  PubkeyAuthentication no\n",
        );
        let r = c.resolve("kbd", None, None).expect("r");
        assert!(r.preferred_auth_explicit);
        assert_eq!(
            r.options.target.auth,
            vec![AuthMethod::KeyboardInteractive, AuthMethod::Password]
        );
        let r = c.resolve("other", None, None).expect("r");
        assert!(
            !r.preferred_auth_explicit,
            "PubkeyAuthentication alone is not an order"
        );
        assert!(
            !cfg("")
                .resolve("h", None, None)
                .expect("r")
                .preferred_auth_explicit
        );
    }

    fn cfg(text: &str) -> SshConfig {
        SshConfig::parse(text, Path::new("test"), Path::new("/nonexistent"))
    }

    #[test]
    fn first_value_wins_and_wildcards() {
        let c = cfg(
            "Host web\n  HostName web.example.com\n  User alice\n  Port 2222\nHost *\n  User bob\n  Port 22\n  IdentityFile /k/default\nHost web\n  IdentityFile /k/web\n",
        );
        let r = c.resolve("web", None, None).expect("resolve");
        let t = &r.options.target;
        assert_eq!(
            (t.host.as_str(), t.user.as_str(), t.port),
            ("web.example.com", "alice", 2222)
        );
        assert_eq!(
            t.identity_files,
            vec![PathBuf::from("/k/default"), PathBuf::from("/k/web")]
        );
        let r = c.resolve("other", None, None).expect("resolve");
        assert_eq!(r.options.target.user, "bob");
        assert_eq!(r.options.target.host, "other");
        // explicit overrides win
        let r = c.resolve("web", Some("carol"), Some(99)).expect("resolve");
        assert_eq!(
            (r.options.target.user.as_str(), r.options.target.port),
            ("carol", 99)
        );
    }

    #[test]
    fn global_options_equals_quotes_comments() {
        let c = cfg(
            "ServerAliveInterval=15 # trailing\nHost \"a b\"\n  User = \"x_y\"\n  Hostname h\n",
        );
        let r = c.resolve("a b", None, None).expect("resolve");
        assert_eq!(r.options.keepalive_interval_secs, Some(15));
        let r = c.resolve("a b", None, None).expect("resolve");
        assert_eq!(r.options.target.user, "x_y");
    }

    #[test]
    fn negation_and_match() {
        let c = cfg(
            "Host *.lab !secret.lab\n  User lab\nMatch host db.lab user lab\n  Port 5432\nMatch !host nothing originalhost x.lab\n  Port 1\nMatch exec \"true\"\n  Port 7\n",
        );
        assert_eq!(
            c.resolve("a.lab", None, None)
                .expect("r")
                .options
                .target
                .user,
            "lab"
        );
        let r = c.resolve("db.lab", None, None).expect("r");
        assert_eq!(
            (r.options.target.user.as_str(), r.options.target.port),
            ("lab", 5432)
        );
        assert_eq!(
            c.resolve("secret.lab", None, None)
                .expect("r")
                .options
                .target
                .user,
            local_user()
        );
        assert_eq!(
            c.resolve("x.lab", None, None)
                .expect("r")
                .options
                .target
                .port,
            1
        );
        assert!(c.warnings.iter().any(|w| w.contains("exec")));
        assert_ne!(
            c.resolve("y.lab", None, None)
                .expect("r")
                .options
                .target
                .port,
            7
        );
    }

    #[test]
    fn proxyjump_chain_with_aliases() {
        let c = cfg(
            "Host bastion\n  HostName 10.0.0.1\n  User ops\n  Port 2200\n  IdentityFile /k/b\nHost inner\n  HostName 10.0.1.5\n  ProxyJump bastion\nHost deep\n  ProxyJump inner,ext@example.org:2022\nHost loop\n  ProxyJump loop\n",
        );
        let r = c.resolve("inner", None, None).expect("r");
        assert_eq!(r.options.jumps.len(), 1);
        assert_eq!(
            (
                r.options.jumps[0].host.as_str(),
                r.options.jumps[0].user.as_str(),
                r.options.jumps[0].port
            ),
            ("10.0.0.1", "ops", 2200)
        );
        assert_eq!(
            r.options.jumps[0].identity_files,
            vec![PathBuf::from("/k/b")]
        );
        let r = c.resolve("deep", None, None).expect("r");
        let hosts: Vec<&str> = r.options.jumps.iter().map(|j| j.host.as_str()).collect();
        assert_eq!(hosts, vec!["10.0.0.1", "10.0.1.5", "example.org"]);
        assert_eq!(r.options.jumps[2].port, 2022);
        assert_eq!(r.options.jumps[2].user, "ext");
        assert!(c.resolve("loop", None, None).is_err());
    }

    #[test]
    fn proxycommand_tokens_and_options() {
        let c = cfg(
            "Host p\n  HostName real\n  ProxyCommand nc %h %p\n  ServerAliveInterval 20\n  ServerAliveCountMax 5\n  ConnectTimeout 7\n  IdentitiesOnly yes\n  PreferredAuthentications password,publickey\n  Ciphers +aes128-cbc\n  LocalForward 8080 db:80\n  DynamicForward 1080\n  RemoteForward 9000 localhost:9001\n  SetEnv A=1 B=2\n  RemoteCommand tmux a\n",
        );
        let r = c.resolve("p", None, None).expect("r").options;
        // The template is kept as written: it is expanded (and checked) only when it runs.
        assert!(
            matches!(&r.proxy, Some(Proxy::Command { command, name }) if command == "nc %h %p" && name.as_deref() == Some("p"))
        );
        assert_eq!(
            (
                r.keepalive_interval_secs,
                r.keepalive_max,
                r.connect_timeout_secs
            ),
            (Some(20), 5, 7)
        );
        assert!(r.target.identities_only && r.legacy_algorithms);
        assert_eq!(
            r.target.auth,
            vec![
                AuthMethod::Password,
                AuthMethod::Agent,
                AuthMethod::PublicKey
            ]
        );
        assert_eq!(r.forwards.len(), 3);
        assert_eq!(
            r.env,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "2".to_string())
            ]
        );
        assert_eq!(r.startup_command.as_deref(), Some("tmux a"));
    }

    #[test]
    fn include_with_globs_and_inherited_condition() {
        let d = tempfile::tempdir().expect("tmp");
        std::fs::create_dir(d.path().join("conf.d")).expect("mk");
        std::fs::write(
            d.path().join("conf.d/a.conf"),
            "Host inc\n  HostName included.example\n  User fromfile\n",
        )
        .expect("w");
        std::fs::write(d.path().join("conf.d/b.conf"), "  Port 4242\n").expect("w");
        let main =
            "Include conf.d/a.conf\nHost scoped\n  Include conf.d/b.conf\nHost *\n  Port 1\n";
        std::fs::write(d.path().join("config"), main).expect("w");
        let c = SshConfig::load(&d.path().join("config")).expect("load");
        let r = c.resolve("inc", None, None).expect("r").options.target;
        assert_eq!(
            (r.host.as_str(), r.user.as_str(), r.port),
            ("included.example", "fromfile", 1)
        );
        // b.conf has no Host line: it applies only under `Host scoped`.
        assert_eq!(
            c.resolve("scoped", None, None)
                .expect("r")
                .options
                .target
                .port,
            4242
        );
        assert_eq!(
            c.resolve("zzz", None, None).expect("r").options.target.port,
            1
        );
        let c2 = SshConfig::load(&d.path().join("config")).expect("load");
        let _ = c2;
        let glob = "Include conf.d/*.conf\n";
        std::fs::write(d.path().join("g"), glob).expect("w");
        let g = SshConfig::load(&d.path().join("g")).expect("load");
        assert!(g.has_alias("inc"));
    }

    #[test]
    fn a_utf8_bom_and_crlf_are_ignored_in_the_config_and_in_included_files() {
        // U2: the BOM must not turn the first keyword into "\u{feff}Host" (silently ignored).
        let c = cfg("\u{feff}Host web\r\n  HostName web.example.com\r\n  User alice\r\n");
        let r = c
            .resolve("web", None, None)
            .expect("resolve")
            .options
            .target;
        assert_eq!(
            (r.host.as_str(), r.user.as_str()),
            ("web.example.com", "alice")
        );
        assert!(c.has_alias("web"));
        let c = cfg("\u{feff}Port 2200\r\nHost *\r\n  User bob\r\n");
        let r = c
            .resolve("any", None, None)
            .expect("resolve")
            .options
            .target;
        assert_eq!(
            (r.port, r.user.as_str()),
            (2200, "bob"),
            "a BOM before a global option"
        );
        let d = tempfile::tempdir().expect("tmp");
        std::fs::write(
            d.path().join("inc.conf"),
            "\u{feff}Host inc\r\n  HostName included.example\r\n",
        )
        .expect("w");
        std::fs::write(d.path().join("config"), "\u{feff}Include inc.conf\r\n").expect("w");
        let c = SshConfig::load(&d.path().join("config")).expect("load");
        assert_eq!(
            c.resolve("inc", None, None).expect("r").options.target.host,
            "included.example"
        );
    }

    #[test]
    fn list_hosts_skips_wildcards() {
        let c = cfg("Host a b\n  HostName x\nHost *\n  User u\nHost c !d\n  Port 5\n");
        let l: Vec<String> = c.list_hosts().into_iter().map(|h| h.alias).collect();
        assert_eq!(l, vec!["a", "b", "c"]);
    }

    #[test]
    fn list_hosts_exposes_resolved_fields_x11_and_proxies() {
        let c = cfg(
            "Host bastion\n  HostName 10.0.0.1\n  User ops\n  Port 2200\n\
             Host prod\n  HostName 10.0.1.5\n  User deploy\n  Port 2222\n  ProxyJump bastion\n  ForwardX11 yes\n  ForwardX11Trusted yes\n\
             Host tun\n  HostName tun.example\n  ProxyCommand nc %h %p\n  ForwardX11 yes\n\
             Host plain\n  HostName plain.example\n  ProxyJump none\n",
        );
        let hosts = c.list_hosts();
        assert_eq!(hosts.len(), 4);

        let prod = &hosts[1];
        assert_eq!(prod.alias, "prod");
        assert_eq!(prod.hostname, "10.0.1.5");
        assert_eq!(prod.user.as_deref(), Some("deploy"));
        assert_eq!(prod.port, 2222);
        assert_eq!(prod.proxy_jump.as_deref(), Some("bastion"));
        assert_eq!(prod.proxy_command, None);
        assert_eq!(prod.jumps.len(), 1);
        assert_eq!(prod.jumps[0].host, "10.0.0.1");
        assert_eq!(prod.jumps[0].user, "ops");
        assert_eq!(prod.jumps[0].port, 2200);
        assert!(prod.forward_x11);
        assert!(prod.forward_x11_trusted);

        let tun = &hosts[2];
        assert_eq!(tun.user, None, "no User directive means user is None");
        assert_eq!(tun.proxy_jump, None);
        assert_eq!(tun.proxy_command.as_deref(), Some("nc %h %p"));
        assert!(tun.forward_x11);
        assert!(!tun.forward_x11_trusted);

        let plain = &hosts[3];
        assert_eq!(plain.proxy_jump, None, "ProxyJump none is treated as unset");
        assert!(!plain.forward_x11);
    }

    /// CVE-2023-51385 pattern: a hostile target string must never reach `sh -c` through %h/%r/%n.
    #[test]
    fn hostile_targets_are_refused_before_any_command_is_built() {
        let c = cfg("Host *\n  ProxyCommand nc %h %p\n");
        for bad in [
            "x;touch /tmp/nekoterm-pwned;",
            "$(id)",
            "a`id`",
            "-oProxyCommand=id",
            "a b",
            "h|id",
            "a\nb",
        ] {
            assert!(
                c.resolve(bad, None, None).is_err(),
                "host {bad:?} must be refused"
            );
        }
        for bad in ["a;id", "$(id)", "a b", "-x"] {
            assert!(
                c.resolve("ok.example", Some(bad), None).is_err(),
                "user {bad:?} must be refused"
            );
        }
        // Through ProxyJump and HostName too.
        let c = cfg("Host j\n  ProxyJump bad;host@x\nHost h\n  HostName evil;id\n");
        assert!(c.resolve("j", None, None).is_err());
        assert!(c.resolve("h", None, None).is_err());
        // A legitimate alias whose HostName is fine works, and %n stays unexpanded in the template.
        let c = cfg("Host good\n  HostName 10.0.0.1\n  ProxyCommand ssh -W %h:%p gw-%n\n");
        let r = c.resolve("good", None, None).expect("ok").options;
        assert!(
            matches!(&r.proxy, Some(Proxy::Command { command, .. }) if command == "ssh -W %h:%p gw-%n")
        );
        assert!(parse_target_checked("u@host.example:22").is_ok());
        assert!(parse_target_checked("x;touch /tmp/p;").is_err());
        assert!(parse_target_checked("a;b@host").is_err());
    }

    #[test]
    fn remote_command_tokens_are_checked_for_the_remote_shell() {
        // %n (the typed alias) with a quote would break out of the remote command line.
        let c = cfg(
            "Host \"a'b\"\n  HostName ok.example\n  RemoteCommand echo %n\nHost fine\n  HostName ok.example\n  RemoteCommand echo %n\n",
        );
        assert!(c.resolve("a'b", None, None).is_err());
        assert_eq!(
            c.resolve("fine", None, None)
                .expect("ok")
                .options
                .startup_command
                .as_deref(),
            Some("echo fine")
        );
    }

    #[test]
    fn time_formats() {
        assert_eq!(parse_time_secs("90"), Some(90));
        assert_eq!(parse_time_secs("20m"), Some(1200));
        assert_eq!(parse_time_secs("1h30m"), Some(5400));
        assert_eq!(parse_time_secs("1w"), Some(604_800));
        assert_eq!(parse_time_secs("2m10"), Some(130));
        assert_eq!(parse_time_secs("0"), Some(0));
        for bad in ["", "m", "1x", "-5", "1.5h", "99999999999999999999w"] {
            assert_eq!(parse_time_secs(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn x11_options_are_read() {
        let c = cfg(
            "Host x\n  ForwardX11 yes\n  ForwardX11Trusted yes\n  ForwardX11Timeout 5m\n  XAuthLocation ~/bin/xauth\nHost y\n  ForwardX11 yes\n  ForwardX11Timeout soon\nHost z\n  ForwardX11 no\n",
        );
        let x = c.resolve("x", None, None).expect("ok");
        assert!(x.options.forward_x11);
        assert!(x.options.forward_x11_trusted);
        assert_eq!(x.options.forward_x11_timeout_secs, Some(300));
        assert!(x.options.xauth_location.is_some());
        let y = c.resolve("y", None, None).expect("ok");
        assert!(y.options.forward_x11);
        // ssh's default: untrusted.
        assert!(!y.options.forward_x11_trusted);
        assert_eq!(y.options.forward_x11_timeout_secs, None);
        assert!(y.warnings.iter().any(|w| w.contains("ForwardX11Timeout")));
        assert!(!c.resolve("z", None, None).expect("ok").options.forward_x11);
    }

    #[test]
    fn forward_agent_option_is_read() {
        let c = cfg(
            "Host a\n  ForwardAgent yes\nHost b\n  ForwardAgent no\nHost c\n  User alice\nHost *\n  ForwardAgent yes\n",
        );
        assert!(
            c.resolve("a", None, None)
                .expect("ok")
                .options
                .forward_agent
        );
        assert!(
            !c.resolve("b", None, None)
                .expect("ok")
                .options
                .forward_agent
        );
        assert!(
            c.resolve("c", None, None)
                .expect("ok")
                .options
                .forward_agent
        );
        let plain = cfg("Host d\n  User bob\n");
        assert!(
            !plain
                .resolve("d", None, None)
                .expect("ok")
                .options
                .forward_agent
        );
    }

    #[test]
    fn forward_bind_none_means_loopback_and_star_is_explicit() {
        let c = cfg(
            "Host f\n  LocalForward 8080 db:80\n  LocalForward *:8081 db:80\n  RemoteForward 0.0.0.0:9000 localhost:9001\n  DynamicForward 1080\n",
        );
        let f = c.resolve("f", None, None).expect("ok").options.forwards;
        assert!(matches!(
            &f[0],
            ForwardSpec::Local {
                bind_host: None,
                bind_port: 8080,
                ..
            }
        ));
        assert!(matches!(&f[1], ForwardSpec::Local { bind_host: Some(h), .. } if h == "*"));
        assert!(matches!(&f[2], ForwardSpec::Remote { bind_host: Some(h), .. } if h == "0.0.0.0"));
        assert!(matches!(
            &f[3],
            ForwardSpec::Dynamic {
                bind_host: None,
                bind_port: 1080
            }
        ));
    }

    #[test]
    fn jump_host_keeps_its_own_host_key_settings() {
        let c = cfg(
            "Host jump\n  HostName 10.9.9.9\n  UserKnownHostsFile /tmp/jump_kh\n  StrictHostKeyChecking yes\n  HostKeyAlias jump-alias\nHost t\n  HostName 10.1.1.1\n  ProxyJump jump\n",
        );
        let o = c.resolve("t", None, None).expect("ok").options;
        assert_eq!(
            o.jumps[0].known_hosts.as_deref(),
            Some(Path::new("/tmp/jump_kh"))
        );
        assert_eq!(
            o.jumps[0].strict_host_key_checking,
            Some(StrictHostKeyChecking::Yes)
        );
        assert_eq!(o.jumps[0].host_key_alias.as_deref(), Some("jump-alias"));
        assert_eq!(o.target.host_key_alias, None);
    }

    #[test]
    fn target_syntax() {
        assert_eq!(
            parse_target("u@h:22"),
            (Some("u".into()), "h".into(), Some(22))
        );
        assert_eq!(parse_target("h"), (None, "h".into(), None));
        assert_eq!(parse_target("[::1]:2200"), (None, "::1".into(), Some(2200)));
        assert_eq!(parse_target("::1"), (None, "::1".into(), None));
    }

    #[test]
    fn the_cache_parses_once_and_notices_a_change_in_the_file_or_an_included_one() {
        // Files written "now" are inside the racy window; give them an old timestamp, as a
        // config that was not just edited has.
        fn set_mtime(p: &Path, t: std::time::SystemTime) {
            // Windows only lets `set_modified` through a handle with write access, and a
            // directory needs FILE_FLAG_BACKUP_SEMANTICS to be opened at all.
            #[cfg(windows)]
            let f = {
                use std::os::windows::fs::OpenOptionsExt;
                std::fs::File::options()
                    .write(true)
                    .custom_flags(0x0200_0000)
                    .open(p)
            };
            #[cfg(not(windows))]
            let f = std::fs::File::options().read(true).open(p);
            f.and_then(|f| f.set_modified(t)).expect("set time");
        }
        fn age(p: &Path, secs: u64) {
            set_mtime(
                p,
                std::time::SystemTime::now() - std::time::Duration::from_secs(secs),
            );
        }
        let d = tempfile::tempdir().expect("dir");
        let inc = d.path().join("conf.d");
        std::fs::create_dir(&inc).expect("mk");
        std::fs::write(inc.join("a.conf"), "Host inc\n  HostName one.example\n").expect("w");
        let main = d.path().join("config");
        std::fs::write(&main, "Include conf.d/*.conf\n").expect("w");
        // Just written: never served from the cache.
        let fresh1 = SshConfig::load_cached(&main).expect("fresh1");
        let fresh2 = SshConfig::load_cached(&main).expect("fresh2");
        assert!(
            !Arc::ptr_eq(&fresh1, &fresh2),
            "a file modified a moment ago is parsed again"
        );
        for p in [&inc.join("a.conf"), &main, &inc] {
            age(p, 60);
        }
        let _ = SshConfig::load_cached(&main).expect("settle");
        let a = SshConfig::load_cached(&main).expect("a");
        let b = SshConfig::load_cached(&main).expect("b");
        assert!(Arc::ptr_eq(&a, &b), "unchanged: the same parse");
        assert_eq!(
            a.resolve("inc", None, None).expect("r").options.target.host,
            "one.example"
        );
        // An included file changes.
        std::fs::write(inc.join("a.conf"), "Host inc\n  HostName second.example\n").expect("w");
        let c = SshConfig::load_cached(&main).expect("c");
        assert!(!Arc::ptr_eq(&a, &c));
        assert_eq!(
            c.resolve("inc", None, None).expect("r").options.target.host,
            "second.example"
        );
        // A file appears in the include glob while the directory's timestamp does not move.
        for p in [&inc.join("a.conf"), &inc] {
            age(p, 60);
        }
        let _ = SshConfig::load_cached(&main).expect("settle");
        let dir_time = std::fs::metadata(&inc)
            .and_then(|m| m.modified())
            .expect("time");
        std::fs::write(inc.join("b.conf"), "Host other\n  HostName third.example\n").expect("w");
        age(&inc.join("b.conf"), 60);
        set_mtime(&inc, dir_time);
        let e = SshConfig::load_cached(&main).expect("e");
        assert_eq!(
            e.resolve("other", None, None)
                .expect("r")
                .options
                .target
                .host,
            "third.example"
        );
        // The main file changes.
        std::fs::write(&main, "Include conf.d/*.conf\nHost *\n  Port 2200\n").expect("w");
        assert_eq!(
            SshConfig::load_cached(&main)
                .expect("f")
                .resolve("inc", None, None)
                .expect("r")
                .options
                .target
                .port,
            2200
        );

        // The snapshot answers without looking at the disk, and says how far it can be trusted.
        for p in [&inc.join("a.conf"), &inc.join("b.conf"), &main, &inc] {
            age(p, 60);
        }
        let loaded = SshConfig::load_cached(&main).expect("g");
        let snap = SshConfig::cached_snapshot_of(&main).expect("snapshot after a load");
        assert!(Arc::ptr_eq(snap.config(), &loaded));
        assert!(snap.is_fresh(), "settled and unchanged");
        assert!(SshConfig::cached_snapshot_of(&d.path().join("other")).is_none());
        std::fs::write(&main, "Include conf.d/*.conf\nHost *\n  Port 2300\n").expect("w");
        let stale = SshConfig::cached_snapshot_of(&main).expect("snapshot");
        assert!(
            Arc::ptr_eq(stale.config(), &loaded),
            "the snapshot never reads the disk: the old parse is returned"
        );
        assert!(!stale.is_fresh(), "but it knows the file changed under it");
        assert!(
            !snap.is_fresh(),
            "an older copy of the snapshot is stale too"
        );
        let reloaded = SshConfig::load_cached(&main).expect("h");
        assert!(!Arc::ptr_eq(&reloaded, &loaded));
        let now = SshConfig::cached_snapshot_of(&main).expect("snapshot");
        assert!(Arc::ptr_eq(now.config(), &reloaded));
        assert!(
            !now.is_fresh(),
            "a file modified a moment ago is not trusted yet"
        );
    }

    #[test]
    fn legacy_algorithms_does_not_trigger_on_negated_token_or_lower_priority_block() {
        let c = cfg(
            "Host prod\n  HostKeyAlgorithms ssh-ed25519,-ssh-rsa\n  Ciphers chacha20-poly1305@openssh.com,-aes128-cbc\nHost *\n  Ciphers +aes128-cbc\n",
        );
        let prod = c.resolve("prod", None, None).expect("prod");
        assert!(
            !prod.options.legacy_algorithms,
            "negating -ssh-rsa / -aes128-cbc or falling through to Host * must not enable legacy algorithms"
        );
        let other = c.resolve("other", None, None).expect("other");
        assert!(
            other.options.legacy_algorithms,
            "Host * with +aes128-cbc still enables legacy algorithms for unmatched hosts"
        );
    }

    #[test]
    fn conditional_include_does_not_leak_included_host_wildcard_to_other_hosts() {
        let dir = tempfile::tempdir().expect("dir");
        let lab = dir.path().join("lab.conf");
        std::fs::write(&lab, "Host *\n  User labuser\n  StrictHostKeyChecking no\n").expect("w");
        let main = dir.path().join("config");
        std::fs::write(&main, "Host lab-*\n  Include lab.conf\n").expect("w");
        let c = SshConfig::load(&main).expect("load");
        let l = c.resolve("lab-1", None, None).expect("lab");
        assert_eq!(l.options.target.user, "labuser");
        assert_eq!(
            l.options.strict_host_key_checking,
            StrictHostKeyChecking::No
        );
        let p = c.resolve("prod.example.com", None, None).expect("prod");
        assert_ne!(p.options.target.user, "labuser");
        assert_ne!(
            p.options.strict_host_key_checking,
            StrictHostKeyChecking::No
        );
    }

    #[test]
    fn match_user_honours_explicit_user_override() {
        let c = cfg("Match user deploy\n  Port 2222\n");
        let r = c.resolve("app.example", Some("deploy"), None).expect("r");
        assert_eq!(r.options.target.port, 2222);
        let r2 = c.resolve("app.example", Some("other"), None).expect("r2");
        assert_eq!(r2.options.target.port, 22);
    }

    #[test]
    fn proxy_jump_propagates_first_hops_proxy_command() {
        let c = cfg(
            "Host bastion\n  HostName b.example\n  ProxyCommand nc %h %p\nHost app\n  HostName a.example\n  ProxyJump bastion\n",
        );
        let r = c.resolve("app", None, None).expect("r");
        assert!(matches!(
            r.options.proxy,
            Some(Proxy::Command { ref command, .. }) if command == "nc %h %p"
        ));
    }

    #[test]
    fn invalid_forward_ports_are_skipped_with_warning_not_port_zero() {
        let c = cfg("Host h\n  LocalForward 8080 localhost:http\n  DynamicForward badport\n");
        let r = c.resolve("h", None, None).expect("r");
        assert!(r.options.forwards.is_empty());
        assert!(r.warnings.len() >= 2, "{:?}", r.warnings);
    }

    #[test]
    fn parse_target_checked_rejects_bad_ports_and_garbage_after_bracket() {
        assert!(parse_target_checked("example.com:99999").is_err());
        assert!(parse_target_checked("example.com:abc").is_err());
        assert!(parse_target_checked("[::1]:99999").is_err());
        assert!(parse_target_checked("[::1]garbage").is_err());
        assert!(!names::valid_host("foo:bar%baz"));
        assert!(names::valid_host("fe80::1%en0"));
        assert_eq!(
            parse_target_checked("[::1]:2222").unwrap(),
            (None, "::1".into(), Some(2222))
        );
    }

    #[test]
    fn proxyjump_hop_with_proxycommand_emits_warning() {
        let c = cfg(
            "Host hop\n  HostName 10.0.0.1\n  User bastion\n  ProxyCommand nc -X 5 %h %p\nHost target\n  HostName 10.0.0.2\n  User app\n  ProxyJump hop\n",
        );
        let r = c.resolve("target", None, None).expect("resolve target");
        assert!(
            r.warnings
                .iter()
                .any(|w| w.contains("ProxyJump hop hop") && w.contains("ProxyCommand")),
            "expected ProxyJump hop ProxyCommand warning, got {:?}",
            r.warnings
        );
        let (_, list_warnings) = c.list_hosts_with_warnings();
        assert!(
            list_warnings
                .iter()
                .any(|w| w.contains("ProxyJump hop hop") && w.contains("ProxyCommand")),
            "expected list_hosts_with_warnings to include warning, got {:?}",
            list_warnings
        );
    }

    #[test]
    fn a_port_line_that_is_not_a_port_is_refused_with_its_line_and_block() {
        for bad in ["0", "99999", "abc", "-1", "22022x", "65536"] {
            let c = cfg(&format!(
                "Host other\n  Port 2222\nHost a\n  HostName h\n  Port {bad}\n"
            ));
            let warned = c.list_hosts_with_warnings().1;
            assert!(
                warned.iter().any(|w| w.starts_with("test:5:")
                    && w.contains("Port")
                    && w.contains("Host a")),
                "Port {bad}: expected a warning with the line and block, got {warned:?}"
            );
            match c.resolve("a", None, None) {
                Err(SshError::Config(m)) => assert!(m.contains("test:5") && m.contains(bad), "{m}"),
                other => panic!("Port {bad} must be refused, got {other:?}"),
            }
            // The other block is not affected.
            assert_eq!(
                c.resolve("other", None, None)
                    .expect("other")
                    .options
                    .target
                    .port,
                2222
            );
        }
    }

    #[test]
    fn valid_ports_and_the_typed_port_still_resolve_and_port_zero_is_refused() {
        let c = cfg("Host a\n  Port 65535\nHost b\n  Port 1\n");
        assert_eq!(
            c.resolve("a", None, None).expect("a").options.target.port,
            65535
        );
        assert_eq!(
            c.resolve("b", None, None).expect("b").options.target.port,
            1
        );
        assert!(c.resolve("b", None, Some(0)).is_err());
        assert!(parse_target_checked("h:0").is_err());
        assert!(parse_target_checked("[::1]:0").is_err());
        assert!(parse_target_checked("h:22").is_ok());
    }

    #[test]
    fn an_included_file_that_is_too_big_is_skipped_with_a_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let big = dir.path().join("big.conf");
        let mut text = String::from("Host big\n  HostName big.example\n");
        text.push_str(&"#".repeat(2 * 1024 * 1024));
        std::fs::write(&big, text).expect("write");
        let small = dir.path().join("small.conf");
        std::fs::write(&small, "Host small\n  HostName small.example\n").expect("write");
        let main = format!("Include {}\nInclude {}\n", big.display(), small.display());
        let c = SshConfig::parse(&main, Path::new("main"), dir.path());
        let (hosts, warnings) = c.list_hosts_with_warnings();
        let names: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(names, ["small"], "{warnings:?}");
        assert!(
            warnings.iter().any(|w| w.starts_with("main:1:")
                && w.contains("big.conf")
                && w.contains("larger")),
            "{warnings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_included_named_pipe_is_skipped_and_does_not_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join("pipe.conf");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(made.success());
        let main = format!("Include {}\n", fifo.display());
        let (tx, rx) = std::sync::mpsc::channel();
        let d = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let c = SshConfig::parse(&main, Path::new("main"), &d);
            let _ = tx.send(c.list_hosts_with_warnings().1);
        });
        let warnings = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("parsing must not block on a pipe");
        assert!(
            warnings.iter().any(|w| w.contains("not a regular file")),
            "{warnings:?}"
        );
    }
}
