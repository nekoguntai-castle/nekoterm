//! A scripted in-memory SFTP v3 server over `tokio::io::duplex`, for tests that need a peer
//! which is a small file system and can misbehave on command (no docker, no SSH).
//!
//! * [`Mem`]: the file system the server serves; tests build it and read it back.
//! * [`ServerCfg`]: how the server behaves (limits, batch sizes, short reads, latency).
//! * a hook (`FnMut(&Req) -> Hook`) sees every request first and may answer, park, drop or
//!   kill the connection;
//! * [`ServerHandle`]: release parked replies, kill the connection, read counters.
//!
//! Deterministic: the server handles one request at a time, in order; only `latency` delays
//! replies (and thereby lets them overtake each other).
#![allow(dead_code)]

use nekoterm_core::ssh::sftp::{SftpClient, SftpError, SftpOptions};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

// ---- request types ---------------------------------------------------------------------------

pub const INIT: u8 = 1;
pub const OPEN: u8 = 3;
pub const CLOSE: u8 = 4;
pub const READ: u8 = 5;
pub const WRITE: u8 = 6;
pub const LSTAT: u8 = 7;
pub const FSTAT: u8 = 8;
pub const SETSTAT: u8 = 9;
pub const FSETSTAT: u8 = 10;
pub const OPENDIR: u8 = 11;
pub const READDIR: u8 = 12;
pub const REMOVE: u8 = 13;
pub const MKDIR: u8 = 14;
pub const RMDIR: u8 = 15;
pub const REALPATH: u8 = 16;
pub const STAT: u8 = 17;
pub const RENAME: u8 = 18;
pub const READLINK: u8 = 19;
pub const SYMLINK: u8 = 20;
pub const EXTENDED: u8 = 200;

pub const FX_OK: u32 = 0;
pub const FX_EOF: u32 = 1;
pub const FX_NO_SUCH_FILE: u32 = 2;
pub const FX_PERMISSION_DENIED: u32 = 3;
pub const FX_FAILURE: u32 = 4;
pub const FX_OP_UNSUPPORTED: u32 = 8;

// ---- reply builders (public: hooks build their own frames) -----------------------------------

pub fn frame(ty: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 5);
    v.extend_from_slice(&((body.len() + 1) as u32).to_be_bytes());
    v.push(ty);
    v.extend_from_slice(body);
    v
}
/// Append an SSH string.
pub fn s(b: &mut Vec<u8>, x: &[u8]) {
    b.extend_from_slice(&(x.len() as u32).to_be_bytes());
    b.extend_from_slice(x);
}
pub fn status(id: u32, code: u32) -> Vec<u8> {
    status_msg(id, code, "msg")
}
pub fn status_msg(id: u32, code: u32, msg: &str) -> Vec<u8> {
    let mut b = id.to_be_bytes().to_vec();
    b.extend_from_slice(&code.to_be_bytes());
    s(&mut b, msg.as_bytes());
    s(&mut b, b"");
    frame(101, &b)
}
pub fn handle(id: u32, h: &[u8]) -> Vec<u8> {
    let mut b = id.to_be_bytes().to_vec();
    s(&mut b, h);
    frame(102, &b)
}
/// ATTRS body: size (optional), permissions (type bits included), mtime (= atime).
pub fn attrs_bytes(perm: u32, size: Option<u64>, mtime: Option<u32>) -> Vec<u8> {
    let mut b = Vec::new();
    let flags = 0x4u32 | if size.is_some() { 1 } else { 0 } | if mtime.is_some() { 8 } else { 0 };
    b.extend_from_slice(&flags.to_be_bytes());
    if let Some(sz) = size {
        b.extend_from_slice(&sz.to_be_bytes());
    }
    b.extend_from_slice(&perm.to_be_bytes());
    if let Some(m) = mtime {
        b.extend_from_slice(&m.to_be_bytes());
        b.extend_from_slice(&m.to_be_bytes());
    }
    b
}
pub fn attrs(id: u32, perm: u32, size: Option<u64>) -> Vec<u8> {
    let mut b = id.to_be_bytes().to_vec();
    b.extend_from_slice(&attrs_bytes(perm, size, None));
    frame(105, &b)
}
/// NAME reply: (name, permissions incl. type bits, size).
pub fn names(id: u32, ents: &[(&[u8], u32, Option<u64>)]) -> Vec<u8> {
    let mut b = id.to_be_bytes().to_vec();
    b.extend_from_slice(&(ents.len() as u32).to_be_bytes());
    for (n, p, sz) in ents {
        s(&mut b, n);
        s(&mut b, n);
        b.extend_from_slice(&attrs_bytes(*p, *sz, None));
    }
    frame(104, &b)
}
pub fn data(id: u32, d: &[u8]) -> Vec<u8> {
    let mut b = id.to_be_bytes().to_vec();
    s(&mut b, d);
    frame(103, &b)
}

// ---- the file system -------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Node {
    Dir,
    File,
    Link,
}

#[derive(Debug, Clone)]
struct Entry {
    node: Node,
    data: Vec<u8>, // file content, or link target
    mode: u32,
    mtime: u32,
}

/// The file system served. Paths are `/`-separated and absolute (a leading `/` is added).
/// Cheap to clone; clones share the tree.
#[derive(Clone)]
pub struct Mem {
    t: Arc<Mutex<BTreeMap<String, Entry>>>,
}

fn norm(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    format!("/{}", out.join("/"))
}

fn parent(p: &str) -> String {
    match p.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => p[..i].to_string(),
    }
}

impl Default for Mem {
    fn default() -> Self {
        Mem::new()
    }
}

impl Mem {
    pub fn new() -> Mem {
        let mut m = BTreeMap::new();
        m.insert(
            "/".to_string(),
            Entry {
                node: Node::Dir,
                data: vec![],
                mode: 0o755,
                mtime: 0,
            },
        );
        Mem {
            t: Arc::new(Mutex::new(m)),
        }
    }
    fn g(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Entry>> {
        self.t
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// `mkdir -p`.
    pub fn dir(&self, path: &str) {
        let mut g = self.g();
        let p = norm(path);
        let mut cur = String::new();
        for c in p.split('/').filter(|c| !c.is_empty()) {
            cur = format!("{cur}/{c}");
            g.entry(cur.clone()).or_insert(Entry {
                node: Node::Dir,
                data: vec![],
                mode: 0o755,
                mtime: 0,
            });
        }
    }
    /// Create (or replace) a file; parents are created.
    pub fn file(&self, path: &str, bytes: impl Into<Vec<u8>>, mode: u32, mtime: u32) {
        self.dir(&parent(&norm(path)));
        self.g().insert(
            norm(path),
            Entry {
                node: Node::File,
                data: bytes.into(),
                mode,
                mtime,
            },
        );
    }
    /// Remove a file or link (not a directory with content); `true` when something was removed.
    pub fn remove(&self, path: &str) -> bool {
        self.g().remove(&norm(path)).is_some()
    }
    pub fn symlink(&self, path: &str, target: &str) {
        self.dir(&parent(&norm(path)));
        self.g().insert(
            norm(path),
            Entry {
                node: Node::Link,
                data: target.as_bytes().to_vec(),
                mode: 0o777,
                mtime: 0,
            },
        );
    }
    /// Content of a regular file at exactly `path` (links are not followed).
    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        self.g()
            .get(&norm(path))
            .filter(|e| e.node == Node::File)
            .map(|e| e.data.clone())
    }
    /// Permission bits (without type bits).
    pub fn mode(&self, path: &str) -> Option<u32> {
        self.g().get(&norm(path)).map(|e| e.mode)
    }
    pub fn mtime(&self, path: &str) -> Option<u32> {
        self.g().get(&norm(path)).map(|e| e.mtime)
    }
    pub fn exists(&self, path: &str) -> bool {
        self.g().contains_key(&norm(path))
    }
    pub fn kind(&self, path: &str) -> Option<Node> {
        self.g().get(&norm(path)).map(|e| e.node)
    }
    pub fn readlink(&self, path: &str) -> Option<String> {
        self.g()
            .get(&norm(path))
            .filter(|e| e.node == Node::Link)
            .map(|e| String::from_utf8_lossy(&e.data).to_string())
    }
    /// Names (not paths) directly inside `path`, sorted.
    pub fn list(&self, path: &str) -> Vec<String> {
        let p = norm(path);
        let g = self.g();
        g.keys()
            .filter(|k| k.as_str() != "/" && parent(k) == p)
            .map(|k| k[k.rfind('/').map_or(0, |i| i + 1)..].to_string())
            .collect()
    }
    /// Every path in the tree (sorted), links included.
    pub fn all(&self) -> Vec<String> {
        self.g().keys().cloned().collect()
    }
    fn get(&self, p: &str) -> Option<Entry> {
        self.g().get(p).cloned()
    }
    /// Resolve every symlink on `p` (including the last component when `last`).
    fn resolve(&self, p: &str, last: bool) -> String {
        let g = self.g();
        let mut cur = norm(p);
        for _ in 0..40 {
            let comps: Vec<String> = cur
                .split('/')
                .filter(|c| !c.is_empty())
                .map(str::to_string)
                .collect();
            let mut pre = String::new();
            let mut changed = false;
            for (i, c) in comps.iter().enumerate() {
                let cand = format!("{pre}/{c}");
                let is_last = i + 1 == comps.len();
                if let Some(e) = g.get(&cand)
                    && e.node == Node::Link
                    && (last || !is_last)
                {
                    let t = String::from_utf8_lossy(&e.data).to_string();
                    let base = if t.starts_with('/') {
                        t
                    } else {
                        format!("{pre}/{t}")
                    };
                    let rest = comps[i + 1..].join("/");
                    cur = norm(&format!("{base}/{rest}"));
                    changed = true;
                    break;
                }
                pre = cand;
            }
            if !changed {
                return cur;
            }
        }
        cur
    }
}

// ---- configuration ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ServerCfg {
    /// `limits@openssh.com`: (max read, max write, max handles; 0 = unlimited). `None`: not offered.
    pub limits: Option<(u64, u64, u64)>,
    pub posix_rename: bool,
    pub fsync: bool,
    pub statvfs: bool,
    /// Entries per READDIR reply.
    pub readdir_batch: usize,
    /// Add `.` and `..` to listings.
    pub dot_entries: bool,
    /// Never return more than this many bytes for one READ (forces short reads).
    pub read_reply_max: Option<usize>,
    /// Every reply is delayed by this much (in a spawned task, so replies can overtake).
    pub latency: Duration,
    /// OPEN/OPENDIR beyond this many open handles answer FAILURE.
    pub handle_limit: Option<usize>,
    /// A plain `SSH_FXP_RENAME` replaces an existing file at the target (some servers do).
    pub rename_replaces: bool,
    /// Offer `hardlink@openssh.com` (a link that fails when the target exists; the copy shares no inode here).
    pub hardlink: bool,
}

impl Default for ServerCfg {
    fn default() -> Self {
        ServerCfg {
            limits: None,
            posix_rename: false,
            fsync: false,
            statvfs: false,
            readdir_batch: 100,
            dot_entries: false,
            read_reply_max: None,
            latency: Duration::ZERO,
            handle_limit: None,
            rename_replaces: false,
            hardlink: false,
        }
    }
}

// ---- requests and hooks ----------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct Req {
    pub ty: u8,
    pub id: u32,
    /// Everything after the id.
    pub body: Vec<u8>,
    /// First path of a path request (OPEN, STAT, MKDIR, ... ; RENAME/posix-rename: the source;
    /// SYMLINK: the target text), or, for handle requests, the file the handle was opened on.
    /// Normalised (absolute, no `.`/`..`).
    pub path: Option<String>,
    /// RENAME/posix-rename: destination. SYMLINK: the link path.
    pub path2: Option<String>,
    pub handle: Option<Vec<u8>>,
    pub offset: u64,
    pub len: u32,
    /// OPEN pflags.
    pub flags: u32,
    /// Extended request name.
    pub ext: Option<String>,
}

impl Req {
    pub fn is_read_of(&self, path: &str) -> bool {
        self.ty == READ && self.path.as_deref() == Some(&norm(path))
    }
}

pub enum Hook {
    /// Handle normally.
    Pass,
    /// Send these frames instead of handling the request (no state change).
    Reply(Vec<Vec<u8>>),
    /// Never answer (the request is not executed).
    Silence,
    /// Execute now, hold the reply until [`ServerHandle::release`] with this tag.
    Park(String),
    /// Drop the connection.
    Kill,
    /// Handle normally and send these frames after the reply.
    PassThen(Vec<Vec<u8>>),
}

pub fn pass_all(_: &Req) -> Hook {
    Hook::Pass
}

#[derive(Default)]
struct Stats {
    by_type: Mutex<HashMap<u8, usize>>,
    by_path: Mutex<HashMap<(u8, String), usize>>,
    cur: AtomicUsize,
    max: AtomicUsize,
}

#[derive(Default)]
struct Parked {
    frames: Vec<Vec<u8>>,
    released: bool,
}

#[derive(Clone)]
pub struct ServerHandle {
    stats: Arc<Stats>,
    parked: Arc<Mutex<HashMap<String, Parked>>>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    kill: Arc<watch::Sender<bool>>,
}

impl ServerHandle {
    /// Send the replies parked under `tag` now (and let later ones with this tag through at once).
    pub fn release(&self, tag: &str) {
        let mut g = self
            .parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let p = g.entry(tag.to_string()).or_default();
        p.released = true;
        for f in p.frames.drain(..) {
            let _ = self.tx.send(f);
        }
    }
    /// Are replies parked under `tag`?
    pub fn is_parked(&self, tag: &str) -> bool {
        self.parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(tag)
            .is_some_and(|p| !p.frames.is_empty())
    }
    /// Drop the connection (the client sees it end).
    pub fn kill(&self) {
        let _ = self.kill.send(true);
    }
    /// Requests of this type received so far (hooked or not).
    pub fn count(&self, ty: u8) -> usize {
        self.stats
            .by_type
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&ty)
            .copied()
            .unwrap_or(0)
    }
    /// Requests of this type for this path (for handle requests: the path the handle was opened on).
    pub fn count_for(&self, ty: u8, path: &str) -> usize {
        self.stats
            .by_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(ty, norm(path)))
            .copied()
            .unwrap_or(0)
    }
    pub fn reads_for(&self, path: &str) -> usize {
        self.count_for(READ, path)
    }
    pub fn open_handles(&self) -> usize {
        self.stats.cur.load(Ordering::SeqCst)
    }
    pub fn max_open_handles(&self) -> usize {
        self.stats.max.load(Ordering::SeqCst)
    }
}

// ---- the server ------------------------------------------------------------------------------

enum H {
    File {
        path: String,
        write: bool,
    },
    Dir {
        names: Vec<(String, u32, u64)>,
        pos: usize,
    },
}

struct Srv {
    mem: Mem,
    cfg: ServerCfg,
    handles: HashMap<Vec<u8>, H>,
    next: u64,
}

struct Rd<'a> {
    b: &'a [u8],
    p: usize,
}
impl Rd<'_> {
    fn u32(&mut self) -> u32 {
        let v = self
            .b
            .get(self.p..self.p + 4)
            .map_or(0, |x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]));
        self.p += 4;
        v
    }
    fn u64(&mut self) -> u64 {
        let v = self.b.get(self.p..self.p + 8).map_or(0, |x| {
            let mut a = [0u8; 8];
            a.copy_from_slice(x);
            u64::from_be_bytes(a)
        });
        self.p += 8;
        v
    }
    fn string(&mut self) -> Vec<u8> {
        let n = self.u32() as usize;
        let v = self
            .b
            .get(self.p..self.p + n)
            .map(<[u8]>::to_vec)
            .unwrap_or_default();
        self.p += n;
        v
    }
    fn attrs(&mut self) -> (Option<u64>, Option<u32>, Option<u32>) {
        let f = self.u32();
        let size = (f & 1 != 0).then(|| self.u64());
        if f & 2 != 0 {
            self.u32();
            self.u32();
        }
        let perm = (f & 4 != 0).then(|| self.u32());
        let mtime = (f & 8 != 0).then(|| {
            self.u32();
            self.u32()
        });
        (size, perm, mtime)
    }
}

fn type_bits(n: Node) -> u32 {
    match n {
        Node::Dir => 0o040_000,
        Node::File => 0o100_000,
        Node::Link => 0o120_000,
    }
}

impl Srv {
    fn attrs_of(&self, e: &Entry) -> Vec<u8> {
        let size = if e.node == Node::Dir {
            4096
        } else {
            e.data.len() as u64
        };
        attrs_bytes(type_bits(e.node) | e.mode, Some(size), Some(e.mtime))
    }
    fn attrs_reply(&self, id: u32, e: &Entry) -> Vec<u8> {
        let mut b = id.to_be_bytes().to_vec();
        b.extend_from_slice(&self.attrs_of(e));
        frame(105, &b)
    }

    fn parse(&self, ty: u8, id: u32, body: &[u8], stats: &Stats) -> Req {
        let mut r = Req {
            ty,
            id,
            body: body.to_vec(),
            ..Req::default()
        };
        let mut rd = Rd { b: body, p: 0 };
        let p = |b: Vec<u8>| norm(&String::from_utf8_lossy(&b));
        match ty {
            OPEN => {
                r.path = Some(p(rd.string()));
                r.flags = rd.u32();
            }
            LSTAT | STAT | SETSTAT | OPENDIR | REMOVE | MKDIR | RMDIR | REALPATH | READLINK => {
                r.path = Some(p(rd.string()))
            }
            RENAME => {
                r.path = Some(p(rd.string()));
                r.path2 = Some(p(rd.string()));
            }
            SYMLINK => {
                r.path = Some(String::from_utf8_lossy(&rd.string()).to_string());
                r.path2 = Some(p(rd.string()));
            }
            CLOSE | READ | WRITE | FSTAT | FSETSTAT | READDIR => {
                let h = rd.string();
                if let Some(H::File { path, .. }) = self.handles.get(&h) {
                    r.path = Some(path.clone());
                }
                r.handle = Some(h);
                if ty == READ {
                    r.offset = rd.u64();
                    r.len = rd.u32();
                } else if ty == WRITE {
                    r.offset = rd.u64();
                }
            }
            EXTENDED => {
                let n = String::from_utf8_lossy(&rd.string()).to_string();
                match n.as_str() {
                    "posix-rename@openssh.com" | "hardlink@openssh.com" => {
                        r.path = Some(p(rd.string()));
                        r.path2 = Some(p(rd.string()));
                    }
                    "statvfs@openssh.com" => r.path = Some(p(rd.string())),
                    "fsync@openssh.com" => {
                        let h = rd.string();
                        if let Some(H::File { path, .. }) = self.handles.get(&h) {
                            r.path = Some(path.clone());
                        }
                        r.handle = Some(h);
                    }
                    _ => {}
                }
                r.ext = Some(n);
            }
            _ => {}
        }
        *stats
            .by_type
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(ty)
            .or_default() += 1;
        if let Some(path) = &r.path {
            *stats
                .by_path
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry((ty, path.clone()))
                .or_default() += 1;
        }
        r
    }

    fn new_handle(&mut self, h: H, stats: &Stats) -> Option<Vec<u8>> {
        if let Some(l) = self.cfg.handle_limit
            && self.handles.len() >= l
        {
            return None;
        }
        self.next += 1;
        let k = format!("h{}", self.next).into_bytes();
        self.handles.insert(k.clone(), h);
        let n = self.handles.len();
        stats.cur.store(n, Ordering::SeqCst);
        stats.max.fetch_max(n, Ordering::SeqCst);
        Some(k)
    }

    fn handle_req(&mut self, r: &Req, body: &[u8], stats: &Stats) -> Vec<Vec<u8>> {
        let id = r.id;
        let mem = self.mem.clone();
        let mut rd = Rd { b: body, p: 0 };
        let st = |c: u32| vec![status(id, c)];
        match r.ty {
            REALPATH => {
                let p = mem.resolve(r.path.as_deref().unwrap_or("/"), true);
                vec![names(id, &[(p.as_bytes(), 0o040_755, None)])]
            }
            STAT | LSTAT => {
                let p = r.path.as_deref().unwrap_or("/");
                let key = mem.resolve(p, r.ty == STAT);
                match mem.get(&key) {
                    Some(e) => vec![self.attrs_reply(id, &e)],
                    None => st(FX_NO_SUCH_FILE),
                }
            }
            FSTAT => match self.handles.get(r.handle.as_deref().unwrap_or(b"")) {
                Some(H::File { path, .. }) => match mem.get(path) {
                    Some(e) => vec![self.attrs_reply(id, &e)],
                    None => st(FX_NO_SUCH_FILE),
                },
                _ => st(FX_FAILURE),
            },
            SETSTAT | FSETSTAT => {
                let key = if r.ty == SETSTAT {
                    mem.resolve(r.path.as_deref().unwrap_or("/"), true)
                } else {
                    match self.handles.get(r.handle.as_deref().unwrap_or(b"")) {
                        Some(H::File { path, .. }) => path.clone(),
                        _ => return st(FX_FAILURE),
                    }
                };
                rd.string();
                let (size, perm, mtime) = rd.attrs();
                let mut g = mem.g();
                match g.get_mut(&key) {
                    Some(e) => {
                        if let Some(p) = perm {
                            e.mode = p & 0o7777;
                        }
                        if let Some(m) = mtime {
                            e.mtime = m;
                        }
                        if let Some(sz) = size {
                            e.data.resize(sz as usize, 0);
                        }
                        st(FX_OK)
                    }
                    None => st(FX_NO_SUCH_FILE),
                }
            }
            OPENDIR => {
                let key = mem.resolve(r.path.as_deref().unwrap_or("/"), true);
                match mem.get(&key) {
                    Some(e) if e.node == Node::Dir => {
                        let mut v: Vec<(String, u32, u64)> = Vec::new();
                        if self.cfg.dot_entries {
                            v.push((".".into(), 0o040_755, 4096));
                            v.push(("..".into(), 0o040_755, 4096));
                        }
                        for n in mem.list(&key) {
                            let full = if key == "/" {
                                format!("/{n}")
                            } else {
                                format!("{key}/{n}")
                            };
                            if let Some(c) = mem.get(&full) {
                                let size = if c.node == Node::Dir {
                                    4096
                                } else {
                                    c.data.len() as u64
                                };
                                v.push((n, type_bits(c.node) | c.mode, size));
                            }
                        }
                        match self.new_handle(H::Dir { names: v, pos: 0 }, stats) {
                            Some(h) => vec![handle(id, &h)],
                            None => st(FX_FAILURE),
                        }
                    }
                    Some(_) => st(FX_FAILURE),
                    None => st(FX_NO_SUCH_FILE),
                }
            }
            READDIR => {
                let batch = self.cfg.readdir_batch.max(1);
                match self.handles.get_mut(r.handle.as_deref().unwrap_or(b"")) {
                    Some(H::Dir { names: v, pos }) => {
                        if *pos >= v.len() {
                            return st(FX_EOF);
                        }
                        let end = (*pos + batch).min(v.len());
                        let slice: Vec<(&[u8], u32, Option<u64>)> = v[*pos..end]
                            .iter()
                            .map(|(n, p, sz)| (n.as_bytes(), *p, Some(*sz)))
                            .collect();
                        let f = names(id, &slice);
                        *pos = end;
                        vec![f]
                    }
                    _ => st(FX_FAILURE),
                }
            }
            OPEN => {
                let key = mem.resolve(r.path.as_deref().unwrap_or("/"), true);
                let flags = r.flags;
                rd.string();
                rd.u32();
                let (_, perm, mtime) = rd.attrs();
                let write = flags & 0x2 != 0 || flags & 0x4 != 0;
                match mem.get(&key) {
                    Some(e) if e.node == Node::Dir => return st(FX_FAILURE),
                    Some(_) if flags & 0x28 == 0x28 => return st(FX_FAILURE),
                    Some(_) => {
                        if flags & 0x10 != 0 && write {
                            let mut g = mem.g();
                            if let Some(e) = g.get_mut(&key) {
                                e.data.clear();
                            }
                        }
                    }
                    None => {
                        if flags & 0x8 == 0 {
                            return st(FX_NO_SUCH_FILE);
                        }
                        if mem.get(&parent(&key)).is_none_or(|p| p.node != Node::Dir) {
                            return st(FX_NO_SUCH_FILE);
                        }
                        mem.g().insert(
                            key.clone(),
                            Entry {
                                node: Node::File,
                                data: vec![],
                                mode: perm.map_or(0o644, |p| p & 0o7777),
                                mtime: mtime.unwrap_or(0),
                            },
                        );
                    }
                }
                match self.new_handle(H::File { path: key, write }, stats) {
                    Some(h) => vec![handle(id, &h)],
                    None => st(FX_FAILURE),
                }
            }
            CLOSE => {
                let k = r.handle.clone().unwrap_or_default();
                if self.handles.remove(&k).is_some() {
                    stats.cur.store(self.handles.len(), Ordering::SeqCst);
                    st(FX_OK)
                } else {
                    st(FX_FAILURE)
                }
            }
            READ => {
                let Some(H::File { path, .. }) =
                    self.handles.get(r.handle.as_deref().unwrap_or(b""))
                else {
                    return st(FX_FAILURE);
                };
                let g = mem.g();
                let Some(e) = g.get(path) else {
                    return st(FX_NO_SUCH_FILE);
                };
                if r.offset >= e.data.len() as u64 {
                    return st(FX_EOF);
                }
                let off = r.offset as usize;
                let mut n = (r.len as usize).min(e.data.len() - off);
                if let Some(m) = self.cfg.read_reply_max {
                    n = n.min(m.max(1));
                }
                vec![data(id, &e.data[off..off + n])]
            }
            WRITE => {
                let Some(H::File { path, write }) =
                    self.handles.get(r.handle.as_deref().unwrap_or(b""))
                else {
                    return st(FX_FAILURE);
                };
                if !*write {
                    return st(FX_PERMISSION_DENIED);
                }
                rd.string();
                let off = rd.u64() as usize;
                let d = rd.string();
                let mut g = mem.g();
                match g.get_mut(path) {
                    Some(e) => {
                        if e.data.len() < off + d.len() {
                            e.data.resize(off + d.len(), 0);
                        }
                        e.data[off..off + d.len()].copy_from_slice(&d);
                        st(FX_OK)
                    }
                    None => st(FX_NO_SUCH_FILE),
                }
            }
            READLINK => {
                let key = mem.resolve(r.path.as_deref().unwrap_or("/"), false);
                match mem.get(&key) {
                    Some(e) if e.node == Node::Link => {
                        vec![names(id, &[(&e.data, 0o120_777, None)])]
                    }
                    Some(_) => st(FX_FAILURE),
                    None => st(FX_NO_SUCH_FILE),
                }
            }
            SYMLINK => {
                let link = r.path2.clone().unwrap_or_default();
                if mem.exists(&link) {
                    return st(FX_FAILURE);
                }
                if mem.get(&parent(&link)).is_none_or(|p| p.node != Node::Dir) {
                    return st(FX_NO_SUCH_FILE);
                }
                mem.symlink(&link, r.path.as_deref().unwrap_or(""));
                st(FX_OK)
            }
            MKDIR => {
                let key = mem.resolve(r.path.as_deref().unwrap_or("/"), false);
                if mem.exists(&key) {
                    return st(FX_FAILURE);
                }
                if mem.get(&parent(&key)).is_none_or(|p| p.node != Node::Dir) {
                    return st(FX_NO_SUCH_FILE);
                }
                rd.string();
                let (_, perm, _) = rd.attrs();
                mem.g().insert(
                    key,
                    Entry {
                        node: Node::Dir,
                        data: vec![],
                        mode: perm.map_or(0o755, |p| p & 0o7777),
                        mtime: 0,
                    },
                );
                st(FX_OK)
            }
            RMDIR => {
                let key = norm(r.path.as_deref().unwrap_or("/"));
                match mem.get(&key) {
                    Some(e) if e.node == Node::Dir && mem.list(&key).is_empty() && key != "/" => {
                        mem.g().remove(&key);
                        st(FX_OK)
                    }
                    Some(_) => st(FX_FAILURE),
                    None => st(FX_NO_SUCH_FILE),
                }
            }
            REMOVE => {
                let key = norm(r.path.as_deref().unwrap_or("/"));
                match mem.get(&key) {
                    Some(e) if e.node != Node::Dir => {
                        mem.g().remove(&key);
                        st(FX_OK)
                    }
                    Some(_) => st(FX_FAILURE),
                    None => st(FX_NO_SUCH_FILE),
                }
            }
            RENAME => self.rename(r, false),
            EXTENDED => match r.ext.as_deref() {
                Some("limits@openssh.com") if self.cfg.limits.is_some() => {
                    let (rl, wl, h) = self.cfg.limits.unwrap_or_default();
                    let mut b = id.to_be_bytes().to_vec();
                    for v in [262_144u64, rl, wl, h] {
                        b.extend_from_slice(&v.to_be_bytes());
                    }
                    vec![frame(201, &b)]
                }
                Some("posix-rename@openssh.com") if self.cfg.posix_rename => self.rename(r, true),
                Some("hardlink@openssh.com") if self.cfg.hardlink => {
                    let (from, to) = (
                        r.path.clone().unwrap_or_default(),
                        r.path2.clone().unwrap_or_default(),
                    );
                    let Some(src) = mem.get(&from) else {
                        return st(FX_NO_SUCH_FILE);
                    };
                    if mem.get(&to).is_some() {
                        return st(FX_FAILURE);
                    }
                    mem.g().insert(to, src);
                    st(FX_OK)
                }
                Some("fsync@openssh.com") if self.cfg.fsync => st(FX_OK),
                Some("statvfs@openssh.com") if self.cfg.statvfs => {
                    let mut b = id.to_be_bytes().to_vec();
                    for v in [
                        4096u64,
                        4096,
                        1 << 20,
                        1 << 19,
                        1 << 19,
                        1000,
                        500,
                        500,
                        1,
                        0,
                        255,
                    ] {
                        b.extend_from_slice(&v.to_be_bytes());
                    }
                    vec![frame(201, &b)]
                }
                _ => st(FX_OP_UNSUPPORTED),
            },
            _ => st(FX_OP_UNSUPPORTED),
        }
    }

    fn rename(&mut self, r: &Req, posix: bool) -> Vec<Vec<u8>> {
        let id = r.id;
        let st = |c: u32| vec![status(id, c)];
        let (from, to) = (
            r.path.clone().unwrap_or_default(),
            r.path2.clone().unwrap_or_default(),
        );
        let mem = self.mem.clone();
        let Some(src) = mem.get(&from) else {
            return st(FX_NO_SUCH_FILE);
        };
        if let Some(d) = mem.get(&to)
            && (!(posix || self.cfg.rename_replaces)
                || d.node == Node::Dir
                || src.node == Node::Dir)
        {
            return st(FX_FAILURE);
        }
        if mem.get(&parent(&to)).is_none_or(|p| p.node != Node::Dir) {
            return st(FX_NO_SUCH_FILE);
        }
        {
            let mut g = mem.g();
            let moved: Vec<String> = g
                .keys()
                .filter(|k| **k == from || k.starts_with(&format!("{from}/")))
                .cloned()
                .collect();
            for k in moved {
                if let Some(e) = g.remove(&k) {
                    g.insert(format!("{to}{}", &k[from.len()..]), e);
                }
            }
        }
        // Open handles follow the file.
        for h in self.handles.values_mut() {
            if let H::File { path, .. } = h
                && *path == from
            {
                *path = to.clone();
            }
        }
        st(FX_OK)
    }
}

/// Serve `mem` and connect a client with default `SftpOptions`.
pub async fn serve(
    mem: &Mem,
    cfg: ServerCfg,
    hook: impl FnMut(&Req) -> Hook + Send + 'static,
) -> (SftpClient, ServerHandle) {
    serve_with(mem, cfg, hook, SftpOptions::default())
        .await
        .expect("sftp client")
}

/// Like [`serve`] with explicit client options; returns the connect result.
pub async fn serve_with(
    mem: &Mem,
    cfg: ServerCfg,
    mut hook: impl FnMut(&Req) -> Hook + Send + 'static,
    opts: SftpOptions,
) -> Result<(SftpClient, ServerHandle), SftpError> {
    let (a, b) = tokio::io::duplex(8 << 20);
    let (mut rd, mut wr) = tokio::io::split(b);
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (ktx, krx) = watch::channel(false);
    let handle_ = ServerHandle {
        stats: Arc::new(Stats::default()),
        parked: Arc::new(Mutex::new(HashMap::new())),
        tx: tx.clone(),
        kill: Arc::new(ktx),
    };
    // Writer.
    let mut k1 = krx.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                f = rx.recv() => match f {
                    Some(f) => { if wr.write_all(&f).await.is_err() { return } }
                    None => return,
                },
                _ = k1.changed() => return,
            }
        }
    });
    // Reader / executor.
    let mut srv = Srv {
        mem: mem.clone(),
        cfg: cfg.clone(),
        handles: HashMap::new(),
        next: 0,
    };
    let h = handle_.clone();
    let mut k2 = krx.clone();
    tokio::spawn(async move {
        loop {
            let mut l = [0u8; 4];
            let got = tokio::select! {
                r = rd.read_exact(&mut l) => r.is_ok(),
                _ = k2.changed() => false,
            };
            if !got {
                return;
            }
            let n = u32::from_be_bytes(l) as usize;
            let mut buf = vec![0u8; n];
            if rd.read_exact(&mut buf).await.is_err() {
                return;
            }
            let ty = buf[0];
            if ty == INIT {
                let mut v = 3u32.to_be_bytes().to_vec();
                let mut ext: Vec<(&str, &str)> = Vec::new();
                if srv.cfg.posix_rename {
                    ext.push(("posix-rename@openssh.com", "1"));
                }
                if srv.cfg.hardlink {
                    ext.push(("hardlink@openssh.com", "1"));
                }
                if srv.cfg.statvfs {
                    ext.push(("statvfs@openssh.com", "2"));
                }
                if srv.cfg.fsync {
                    ext.push(("fsync@openssh.com", "1"));
                }
                if srv.cfg.limits.is_some() {
                    ext.push(("limits@openssh.com", "1"));
                }
                for (n, ver) in ext {
                    s(&mut v, n.as_bytes());
                    s(&mut v, ver.as_bytes());
                }
                let _ = tx.send(frame(2, &v));
                continue;
            }
            if buf.len() < 5 {
                return;
            }
            let id = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
            let body = &buf[5..];
            let req = srv.parse(ty, id, body, &h.stats);
            let mut after: Vec<Vec<u8>> = Vec::new();
            let mut park: Option<String> = None;
            match hook(&req) {
                Hook::Pass => {}
                Hook::PassThen(f) => after = f,
                Hook::Park(t) => park = Some(t),
                Hook::Reply(frames) => {
                    send_all(&tx, frames, cfg.latency);
                    continue;
                }
                Hook::Silence => continue,
                Hook::Kill => {
                    let _ = h.kill.send(true);
                    return;
                }
            }
            let mut out = srv.handle_req(&req, body, &h.stats);
            out.extend(after);
            match park {
                Some(tag) => {
                    let mut g = h
                        .parked
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let p = g.entry(tag).or_default();
                    if p.released {
                        drop(g);
                        send_all(&tx, out, cfg.latency);
                    } else {
                        p.frames.extend(out);
                    }
                }
                None => send_all(&tx, out, cfg.latency),
            }
        }
    });
    let client = SftpClient::from_stream(a, opts).await?;
    Ok((client, handle_))
}

fn send_all(tx: &mpsc::UnboundedSender<Vec<u8>>, frames: Vec<Vec<u8>>, latency: Duration) {
    if latency.is_zero() {
        for f in frames {
            let _ = tx.send(f);
        }
    } else {
        let tx = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(latency).await;
            for f in frames {
                let _ = tx.send(f);
            }
        });
    }
}
