//! The SFTP v3 client: one dispatcher per channel, any number of requests in flight.
//!
//! # Why our own protocol code and not `russh-sftp`
//!
//! SFTP v3 is about twenty packet types. Writing it here cost about 1,500 lines including
//! tests and bought control over exactly the things this client needs and a generic crate
//! cannot promise:
//!
//! * **pipelining with a hard bound**: every request holds a permit from one semaphore until its
//!   reply arrived, so the number of outstanding requests (and therefore the memory held for
//!   replies) is bounded by [`SftpOptions::max_inflight`] whatever the callers do;
//! * **backpressure end to end**: requests are queued to the writer through a bounded channel and
//!   the reader never outruns the SSH channel's consumption-driven window (`ssh/flow.rs`), so a
//!   consumer that stops stops only its own channel;
//! * **hostile-server checks in one place**: a reply with an id we did not issue, a second reply
//!   for one id, a length field larger than the packet, an unreasonable frame size, or a reply
//!   type the request cannot produce all end the session or the one request with a typed error;
//!   a server that stops answering while requests are outstanding fails the session after
//!   [`SftpOptions::request_timeout`] without any reply bytes;
//! * `limits@openssh.com`, `posix-rename@openssh.com`, `statvfs@openssh.com`,
//!   `fsync@openssh.com` handled explicitly, and no extra dependency (`russh-sftp` 4.0.0 pulls a
//!   second set of codec, logging and error crates and, being generic, cannot give the bounded
//!   in-flight guarantee above without wrapping it).
//!
//! A frame is `u32 length | u8 type | payload`.

use super::error::SftpError;
use super::path::{RemoteName, RemotePath, check_remote_name};
use super::wire::*;
use crate::ssh::{SshConnection, Untrusted};
use bytes::{Bytes, BytesMut};
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::AbortHandle;

/// What a server without `limits@openssh.com` is assumed to accept: the size OpenSSH has
/// always accepted and every implementation handles.
pub const DEFAULT_IO_LEN: u32 = 32 * 1024;
const MIN_IO_LEN: u32 = 1024;
const MAX_IO_LEN: u32 = 1 << 20;

/// Mask a POSIX mode down to the 12 permission and special bits (`0o7777`: owner/group/other
/// `rwx` plus setuid, setgid, and sticky).
pub const fn mask_permission_bits(mode: u32) -> u32 {
    mode & 0o7777
}

#[derive(Debug, Clone)]
pub struct SftpOptions {
    /// Fail the session when requests are outstanding and no byte arrived for this long.
    pub request_timeout: Duration,
    /// Time allowed for the version exchange.
    pub handshake_timeout: Duration,
    /// Most requests outstanding at once on this session (all transfers together).
    pub max_inflight: usize,
    /// Largest reply frame accepted; a larger length field ends the session.
    pub max_packet: usize,
    /// A directory listing yielding more entries than this is cut off with an error.
    pub max_dir_entries: usize,
    /// A request that has been unanswered for this long while a request *of the same class*
    /// (reads and writes; lookups and opens; everything else) sent after it was answered fails
    /// the session with [`SftpError::Timeout`]: a server that answers everything but one
    /// request is broken, and the silence watchdog cannot see it. Classes are judged apart
    /// because servers may answer an `fsync`, a rename or a listing out of order with reads;
    /// the last class gets four times this time. The limit for any one request is
    /// [`max_request_age`](SftpOptions::max_request_age).
    pub stuck_request_timeout: Duration,
    /// Any request unanswered for this long fails the session, whatever else arrives.
    pub max_request_age: Duration,
    /// Names refused in one directory listing (separators, NUL, empty, duplicates) before the
    /// listing is cut off with an error. Refused names are not progress.
    pub max_rejected_names: usize,
    /// A stable name for the server, used to tell partial files of different sources apart.
    /// [`SftpClient::open`] sets `host:port` and the host key's fingerprint of the connection;
    /// for [`SftpClient::from_stream`] the default is `"stream"`, and a name the caller gives
    /// here is kept as it is.
    pub identity: Option<String>,
}

impl Default for SftpOptions {
    fn default() -> Self {
        SftpOptions {
            request_timeout: Duration::from_secs(60),
            handshake_timeout: Duration::from_secs(30),
            max_inflight: 128,
            max_packet: 2 * 1024 * 1024,
            max_dir_entries: 1_000_000,
            stuck_request_timeout: Duration::from_secs(60),
            max_request_age: Duration::from_secs(15 * 60),
            max_rejected_names: 10_000,
            identity: None,
        }
    }
}

/// Request and packet sizes the server accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest `len` to ask for in one read.
    pub read_len: u32,
    /// Largest data block to send in one write.
    pub write_len: u32,
    /// The server's handle limit, if it said.
    pub max_handles: Option<u64>,
    /// True when these came from `limits@openssh.com` rather than the conservative default.
    pub from_server: bool,
}

/// Extensions the server announced that this client uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extensions {
    pub posix_rename: bool,
    pub statvfs: bool,
    pub fsync: bool,
    pub limits: bool,
    /// `hardlink@openssh.com`: a link that fails when the target exists.
    pub hardlink: bool,
}

/// `statvfs@openssh.com` result. Counts are in units of `fragment_size`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VfsStat {
    pub block_size: u64,
    pub fragment_size: u64,
    pub blocks: u64,
    pub blocks_free: u64,
    pub blocks_avail: u64,
    pub files: u64,
    pub files_free: u64,
    pub files_avail: u64,
    pub fsid: u64,
    pub flags: u64,
    pub name_max: u64,
}

impl VfsStat {
    /// Bytes available to an unprivileged user (saturating).
    pub fn bytes_avail(&self) -> u64 {
        self.blocks_avail.saturating_mul(self.fragment_size)
    }
    pub fn bytes_free(&self) -> u64 {
        self.blocks_free.saturating_mul(self.fragment_size)
    }
    pub fn bytes_total(&self) -> u64 {
        self.blocks.saturating_mul(self.fragment_size)
    }
}

/// One entry of a directory listing. The name is hostile; show [`RemoteName::display`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: RemoteName,
    /// `lstat`-style attributes as the server listed them (may lack the type: use
    /// [`SftpClient::lstat`] then).
    pub attrs: Attrs,
}

impl DirEntry {
    pub fn file_type(&self) -> FileType {
        self.attrs.file_type()
    }
}

/// What a symlink points at, resolved on request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkTarget {
    /// The link's text, as stored (may be relative, may be hostile).
    pub target: RemotePath,
    /// `stat` of what it resolves to; `None` when it dangles or cannot be read.
    pub resolved: Option<Attrs>,
}

struct Slot {
    tx: oneshot::Sender<Result<Reply, SftpError>>,
    _permit: OwnedSemaphorePermit,
    /// Order in which requests were sent (not the wire id, which wraps).
    seq: u64,
    sent: Instant,
    /// What kind of request this is (see [`RequestClass`]).
    class: RequestClass,
}

/// Servers may answer different kinds of request in a different order (`fsync`, `rename` and
/// directory reads often go to another queue than reads and writes), so "a later request was
/// answered, this one was not" only means something between requests of the same class.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestClass {
    /// `read` and `write`: the bulk of the traffic, answered in order by every real server.
    Data,
    /// Lookups and opens.
    Meta,
    /// Operations that may legitimately take long on the server: `fsync`, renames, listings,
    /// removals, `close` (which may flush), `statvfs` and the like. Judged with a longer bound.
    Slow,
}

impl RequestClass {
    fn of(op: &str) -> RequestClass {
        match op {
            "read" | "write" => RequestClass::Data,
            "stat" | "lstat" | "fstat" | "realpath" | "readlink" | "open" | "opendir"
            | "limits" => RequestClass::Meta,
            _ => RequestClass::Slow,
        }
    }
    fn index(self) -> usize {
        self as usize
    }
}

struct Shared {
    tx: mpsc::Sender<Vec<u8>>,
    pending: Mutex<HashMap<u32, Slot>>,
    pending_notify: Arc<Notify>,
    next_id: AtomicU32,
    failed: Mutex<Option<SftpError>>,
    sem: Arc<Semaphore>,
    opts: SftpOptions,
    ext: Extensions,
    limits: Mutex<Limits>,
    start: Instant,
    last_rx_ms: AtomicU64,
    /// Next send sequence number, and the highest one that has been answered.
    next_seq: AtomicU64,
    /// The highest sequence number answered, per [`RequestClass`].
    answered_seq: [AtomicU64; 3],
    /// Open handles the server allows (when it said), minus one spare.
    handle_sem: Mutex<Option<Arc<Semaphore>>>,
    identity: String,
    aborts: Mutex<Vec<AbortHandle>>,
    closed: AtomicBool,
    /// What the one-time probe found: does a plain `SSH_FXP_RENAME` replace an existing target on this
    /// server? `None`: not probed yet.
    rename_replaces: Mutex<Option<bool>>,
    /// One probe file operation at a time per session (a probe must not remove the files of another).
    probe_gate: Arc<tokio::sync::Mutex<()>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    fn touch_rx(&self) {
        let ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_rx_ms.store(ms, Ordering::Release);
    }

    fn last_rx_elapsed(&self) -> Duration {
        let now_ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let last_ms = self.last_rx_ms.load(Ordering::Acquire);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }

    fn failure(&self) -> Option<SftpError> {
        lock(&self.failed).clone()
    }

    /// End the session: the first error wins, every waiting request gets it.
    fn fail(&self, e: SftpError) {
        // Lock order is `pending` then `failed` everywhere else, so never hold both here.
        {
            let mut f = lock(&self.failed);
            if f.is_none() {
                *f = Some(e);
            }
        }
        let pending: Vec<Slot> = lock(&self.pending).drain().map(|(_, s)| s).collect();
        let err = self.failure().unwrap_or(SftpError::SessionClosed);
        for s in pending {
            let _ = s.tx.send(Err(err.clone()));
        }
        self.sem.close();
        if let Some(h) = lock(&self.handle_sem).as_ref() {
            h.close();
        }
        self.pending_notify.notify_one();
        for a in lock(&self.aborts).drain(..) {
            a.abort();
        }
    }

    /// Send one request and wait for its reply. `build` gets the request id.
    async fn request(
        &self,
        op: &'static str,
        build: impl FnOnce(u32) -> Vec<u8>,
    ) -> Result<Reply, SftpError> {
        self.request_inner(op, build, None::<fn()>).await
    }

    async fn request_inner(
        &self,
        op: &'static str,
        build: impl FnOnce(u32) -> Vec<u8>,
        on_sent: Option<impl FnOnce()>,
    ) -> Result<Reply, SftpError> {
        let class = RequestClass::of(op);
        if let Some(e) = self.failure() {
            return Err(e);
        }
        let permit = self
            .sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| self.failure().unwrap_or(SftpError::SessionClosed))?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let was_empty = {
            let mut p = lock(&self.pending);
            if let Some(e) = self.failure() {
                return Err(e);
            }
            let was_empty = p.is_empty();
            if was_empty {
                self.touch_rx();
            }
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            p.insert(
                id,
                Slot {
                    tx,
                    _permit: permit,
                    seq,
                    sent: Instant::now(),
                    class,
                },
            );
            was_empty
        };
        if was_empty {
            self.pending_notify.notify_one();
        }
        let mut guard = RemoveOnDrop {
            sh: self,
            id,
            armed: true,
        };
        let frame = build(id);
        if self.tx.send(frame).await.is_err() {
            return Err(self
                .failure()
                .unwrap_or_else(|| SftpError::ConnectionLost("writer stopped".into())));
        }
        // From here the reply (or the session failure) removes the slot, even if we are dropped.
        guard.armed = false;
        if let Some(f) = on_sent {
            f();
        }
        match rx.await {
            Ok(r) => r,
            Err(_) => Err(self.failure().unwrap_or(SftpError::SessionClosed)),
        }
    }
}

struct Guard {
    sh: Arc<Shared>,
    /// Keeps the SSH connection alive for as long as any clone of the client exists.
    _conn: Option<Arc<SshConnection>>,
    /// Optional external lease (such as a pooled [`crate::ssh::SharedSshLease`]) held for the
    /// lifetime of this client.
    _owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.sh.closed.store(true, Ordering::Release);
        self.sh.pending_notify.notify_one();
        self.sh.fail(SftpError::SessionClosed);
    }
}

/// An SFTP session. Cheap to clone; every clone shares the session. Dropping the last clone
/// closes the channel.
#[derive(Clone)]
pub struct SftpClient {
    g: Arc<Guard>,
}

impl std::fmt::Debug for SftpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SftpClient")
            .field("limits", &self.limits())
            .field("closed", &self.is_closed())
            .finish()
    }
}

struct RemoveOnDrop<'a> {
    sh: &'a Shared,
    id: u32,
    armed: bool,
}

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            lock(&self.sh.pending).remove(&self.id);
        }
    }
}

impl SftpClient {
    /// Start the `sftp` subsystem on a new channel of `conn`. The client keeps the connection
    /// alive. Several SFTP sessions and shells can share one connection.
    pub async fn open(
        conn: &Arc<SshConnection>,
        opts: SftpOptions,
    ) -> Result<SftpClient, SftpError> {
        Self::open_inner(conn, opts, None).await
    }

    /// Start the `sftp` subsystem on a new channel of `conn`, retaining `owner` (typically a
    /// [`crate::ssh::SharedSshLease`]) until the last clone of this client is dropped.
    pub async fn open_with_owner(
        conn: &Arc<SshConnection>,
        opts: SftpOptions,
        owner: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Result<SftpClient, SftpError> {
        Self::open_inner(conn, opts, Some(owner)).await
    }

    async fn open_inner(
        conn: &Arc<SshConnection>,
        opts: SftpOptions,
        owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<SftpClient, SftpError> {
        let mut ch = if owner.is_some() {
            conn.open_session_channel().await.map_err(SftpError::Ssh)?
        } else {
            conn.open_session_channel_owned()
                .await
                .map_err(SftpError::Ssh)?
        };
        ch.request_subsystem("sftp").await.map_err(SftpError::Ssh)?;
        let (rd, wr) = ch.into_stream().split();
        let mut opts = opts;
        if opts.identity.is_none() {
            // The address and the host key the server proved: another server behind the same
            // name has another identity, so its partial files are never continued.
            opts.identity = Some(match conn.host_key_fingerprint() {
                Some(fp) => format!("{} {}", conn.peer(), fp),
                None => conn.peer().to_string(),
            });
        }
        SftpClient::from_parts(
            rd,
            wr,
            opts,
            Some(conn.clone()),
            owner,
            Some(conn.subscribe_loss()),
        )
        .await
    }

    /// Run SFTP over any byte stream (a pipe to `sftp-server`, an in-memory stream in tests).
    pub async fn from_stream<S>(stream: S, opts: SftpOptions) -> Result<SftpClient, SftpError>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (rd, wr) = tokio::io::split(stream);
        SftpClient::from_parts(rd, wr, opts, None, None, None).await
    }

    async fn from_parts<R, W>(
        mut rd: R,
        mut wr: W,
        opts: SftpOptions,
        conn: Option<Arc<SshConnection>>,
        owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
        loss: Option<tokio::sync::watch::Receiver<Option<crate::ssh::SshError>>>,
    ) -> Result<SftpClient, SftpError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        // Version exchange, before any task exists.
        let mut init = Wr::new(FXP_INIT, 4);
        init.u32(3);
        let hs = async {
            wr.write_all(&init.finish())
                .await
                .map_err(|e| SftpError::ConnectionLost(e.to_string()))?;
            wr.flush()
                .await
                .map_err(|e| SftpError::ConnectionLost(e.to_string()))?;
            let frame = read_frame(&mut rd, 64 * 1024, None).await?;
            parse_version(&frame)
        };
        let ext = match tokio::time::timeout(opts.handshake_timeout, hs).await {
            Ok(r) => r?,
            Err(_) => {
                return Err(SftpError::Timeout {
                    op: "version exchange",
                });
            }
        };

        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
        let sh = Arc::new(Shared {
            tx,
            pending: Mutex::new(HashMap::new()),
            pending_notify: Arc::new(Notify::new()),
            next_id: AtomicU32::new(1),
            failed: Mutex::new(None),
            sem: Arc::new(Semaphore::new(opts.max_inflight.max(1))),
            ext,
            limits: Mutex::new(Limits {
                read_len: DEFAULT_IO_LEN,
                write_len: DEFAULT_IO_LEN,
                max_handles: None,
                from_server: false,
            }),
            start: Instant::now(),
            last_rx_ms: AtomicU64::new(0),
            next_seq: AtomicU64::new(1),
            answered_seq: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            handle_sem: Mutex::new(None),
            identity: opts
                .identity
                .clone()
                .unwrap_or_else(|| "stream".to_string()),
            aborts: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
            rename_replaces: Mutex::new(None),
            probe_gate: Arc::default(),
            opts,
        });

        // Writer.
        let shw = sh.clone();
        let writer = tokio::spawn(async move {
            const COALESCE_LIMIT: usize = 32 * 1024;
            let mut batch = Vec::new();
            while let Some(first) = rx.recv().await {
                let mut next = Some(first);
                while let Some(frame) = next.take().or_else(|| rx.try_recv().ok()) {
                    if frame.len() >= COALESCE_LIMIT {
                        if !batch.is_empty() {
                            if let Err(e) = wr.write_all(&batch).await {
                                shw.fail(SftpError::ConnectionLost(e.to_string()));
                                return;
                            }
                            batch.clear();
                        }
                        if let Err(e) = wr.write_all(&frame).await {
                            shw.fail(SftpError::ConnectionLost(e.to_string()));
                            return;
                        }
                    } else {
                        if batch.len() + frame.len() > COALESCE_LIMIT {
                            if let Err(e) = wr.write_all(&batch).await {
                                shw.fail(SftpError::ConnectionLost(e.to_string()));
                                return;
                            }
                            batch.clear();
                        }
                        batch.extend_from_slice(&frame);
                    }
                }
                if !batch.is_empty() {
                    if let Err(e) = wr.write_all(&batch).await {
                        shw.fail(SftpError::ConnectionLost(e.to_string()));
                        return;
                    }
                    batch.clear();
                }
                if let Err(e) = wr.flush().await {
                    shw.fail(SftpError::ConnectionLost(e.to_string()));
                    return;
                }
            }
            let _ = wr.shutdown().await;
        });

        // Reader.
        let shr = sh.clone();
        let mut loss = loss;
        let reader = tokio::spawn(async move {
            loop {
                let frame = match read_frame(
                    &mut rd,
                    shr.opts.max_packet,
                    Some((&shr.start, &shr.last_rx_ms)),
                )
                .await
                {
                    Ok(f) => f,
                    Err(e) => {
                        shr.fail(explain_by_link_loss(e, loss.as_mut()).await);
                        return;
                    }
                };
                let (id, reply) = match parse_reply(frame) {
                    Ok(x) => x,
                    Err(WireError(why)) => {
                        shr.fail(SftpError::Protocol(why.to_string()));
                        return;
                    }
                };
                let slot = lock(&shr.pending).remove(&id);
                match slot {
                    Some(s) => {
                        shr.answered_seq[s.class.index()].fetch_max(s.seq, Ordering::AcqRel);
                        if let Err(Ok(Reply::Handle(h))) = s.tx.send(Ok(reply)) {
                            let sh = Arc::clone(&shr);
                            tokio::spawn(async move {
                                let _ = sh
                                    .request("close", |cid| {
                                        let mut w = Wr::new(FXP_CLOSE, h.len() + 32);
                                        w.u32(cid).string(&h);
                                        w.finish()
                                    })
                                    .await;
                            });
                        }
                    }
                    None => {
                        shr.fail(SftpError::Protocol(
                            "reply to a request that was never sent (or answered twice)".into(),
                        ));
                        return;
                    }
                }
            }
        });

        // Watchdog: parks on `pending_notify` when no request is in flight, and checks
        // timeouts every 500 ms while `pending` is non-empty.
        let shd = Arc::downgrade(&sh);
        let dog = tokio::spawn(async move {
            loop {
                let Some(sh) = shd.upgrade() else { return };
                if sh.closed.load(Ordering::Acquire) || sh.failure().is_some() {
                    return;
                }
                if lock(&sh.pending).is_empty() {
                    let notify = sh.pending_notify.clone();
                    drop(sh);
                    notify.notified().await;
                    continue;
                }
                drop(sh);
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Some(sh) = shd.upgrade() else { return };
                let (waiting, stuck) = {
                    let p = lock(&sh.pending);
                    let stuck = p.values().any(|s| {
                        let age = s.sent.elapsed();
                        let answered = sh.answered_seq[s.class.index()].load(Ordering::Acquire);
                        // Only a later answer *of the same class* shows the server skipped this
                        // one; the slow class gets four times the bound.
                        let bound = if s.class == RequestClass::Slow {
                            sh.opts.stuck_request_timeout.saturating_mul(4)
                        } else {
                            sh.opts.stuck_request_timeout
                        };
                        age > sh.opts.max_request_age || (s.seq < answered && age > bound)
                    });
                    (!p.is_empty(), stuck)
                };
                if stuck || (waiting && sh.last_rx_elapsed() > sh.opts.request_timeout) {
                    sh.fail(SftpError::Timeout { op: "request" });
                    return;
                }
            }
        });
        *lock(&sh.aborts) = vec![
            writer.abort_handle(),
            reader.abort_handle(),
            dog.abort_handle(),
        ];

        let client = SftpClient {
            g: Arc::new(Guard {
                sh,
                _conn: conn,
                _owner: owner,
            }),
        };
        if client.sh().ext.limits {
            // Failure to read limits is not fatal: keep the conservative defaults.
            if let Ok(Reply::Extended(b)) = client
                .extended("limits", b"limits@openssh.com", |_| {})
                .await
            {
                let mut r = Rd::new(&b);
                if let (Ok(_packet), Ok(rl), Ok(wl), Ok(h)) = (r.u64(), r.u64(), r.u64(), r.u64()) {
                    let clamp = |v: u64| {
                        u32::try_from(v)
                            .unwrap_or(u32::MAX)
                            .clamp(MIN_IO_LEN, MAX_IO_LEN)
                    };
                    let (read_len, write_len) = (
                        if rl == 0 { DEFAULT_IO_LEN } else { clamp(rl) },
                        if wl == 0 { DEFAULT_IO_LEN } else { clamp(wl) },
                    );
                    *lock(&client.sh().limits) = Limits {
                        read_len,
                        write_len,
                        max_handles: (h != 0).then_some(h),
                        from_server: true,
                    };
                    if h != 0 {
                        let permits = usize::try_from(h.saturating_sub(1))
                            .unwrap_or(usize::MAX)
                            .clamp(1, Semaphore::MAX_PERMITS);
                        *lock(&client.sh().handle_sem) = Some(Arc::new(Semaphore::new(permits)));
                    }
                }
            }
        }
        Ok(client)
    }

    fn sh(&self) -> &Shared {
        &self.g.sh
    }

    pub fn limits(&self) -> Limits {
        *lock(&self.sh().limits)
    }
    /// Are both handles the same session (not merely the same server)?
    pub fn same_session(&self, other: &SftpClient) -> bool {
        Arc::ptr_eq(&self.g, &other.g)
    }
    pub fn extensions(&self) -> &Extensions {
        &self.sh().ext
    }
    /// Does a plain rename replace an existing target on this server (the result of the probe the
    /// transfer engine makes once per session before its first no-replace publish)? `None`: not probed.
    pub fn rename_replaces(&self) -> Option<bool> {
        *lock(&self.sh().rename_replaces)
    }
    /// Held while a probe makes and removes its files.
    pub(crate) async fn probe_gate(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.sh().probe_gate.clone().lock_owned().await
    }
    pub(crate) fn set_rename_replaces(&self, v: bool) {
        *lock(&self.sh().rename_replaces) = Some(v);
    }
    /// A stable name for the server (see [`SftpOptions::identity`]).
    pub fn identity(&self) -> &str {
        &self.sh().identity
    }
    pub fn options(&self) -> &SftpOptions {
        &self.sh().opts
    }
    /// True once the session failed or was closed.
    pub fn is_closed(&self) -> bool {
        self.sh().failure().is_some()
    }
    /// Why the session ended, if it did.
    pub fn error(&self) -> Option<SftpError> {
        self.sh().failure()
    }
    /// Close the session now. Requests in flight fail with [`SftpError::SessionClosed`].
    pub fn close(&self) {
        self.sh().fail(SftpError::SessionClosed);
    }

    /// Send one request and wait for its reply. `build` gets the request id.
    async fn request(
        &self,
        op: &'static str,
        build: impl FnOnce(u32) -> Vec<u8>,
    ) -> Result<Reply, SftpError> {
        self.sh().request(op, build).await
    }

    async fn request_inner(
        &self,
        op: &'static str,
        build: impl FnOnce(u32) -> Vec<u8>,
        on_sent: Option<impl FnOnce()>,
    ) -> Result<Reply, SftpError> {
        self.sh().request_inner(op, build, on_sent).await
    }

    async fn path_request(
        &self,
        op: &'static str,
        ty: u8,
        path: &RemotePath,
        extra: impl FnOnce(&mut Wr),
    ) -> Result<Reply, SftpError> {
        self.request(op, |id| {
            let mut w = Wr::new(ty, path.as_bytes().len() + 32);
            w.u32(id).string(path.as_bytes());
            extra(&mut w);
            w.finish()
        })
        .await
    }

    /// Wait for a free handle slot when the server announced a handle limit.
    async fn acquire_handle(&self) -> Result<Option<OwnedSemaphorePermit>, SftpError> {
        let sem = lock(&self.sh().handle_sem).clone();
        let Some(sem) = sem else { return Ok(None) };
        match tokio::time::timeout(self.sh().opts.request_timeout, sem.acquire_owned()).await {
            Ok(Ok(p)) => Ok(Some(p)),
            Ok(Err(_)) => Err(self.sh().failure().unwrap_or(SftpError::SessionClosed)),
            Err(_) => Err(SftpError::Limit("server handle limit")),
        }
    }

    async fn handle_request(
        &self,
        op: &'static str,
        ty: u8,
        handle: &[u8],
        extra: impl FnOnce(&mut Wr),
    ) -> Result<Reply, SftpError> {
        self.handle_request_with_cap(op, ty, handle, 0, extra).await
    }

    async fn handle_request_notifying(
        &self,
        op: &'static str,
        ty: u8,
        handle: &[u8],
        extra: impl FnOnce(&mut Wr),
        on_sent: impl FnOnce(),
    ) -> Result<Reply, SftpError> {
        self.request_inner(
            op,
            |id| {
                let mut w = Wr::new(ty, handle.len() + 32);
                w.u32(id).string(handle);
                extra(&mut w);
                w.finish()
            },
            Some(on_sent),
        )
        .await
    }

    async fn handle_request_with_cap(
        &self,
        op: &'static str,
        ty: u8,
        handle: &[u8],
        extra_cap: usize,
        extra: impl FnOnce(&mut Wr),
    ) -> Result<Reply, SftpError> {
        self.request(op, |id| {
            let mut w = Wr::new(ty, handle.len() + 32 + extra_cap);
            w.u32(id).string(handle);
            extra(&mut w);
            w.finish()
        })
        .await
    }

    async fn extended(
        &self,
        op: &'static str,
        name: &[u8],
        extra: impl FnOnce(&mut Wr),
    ) -> Result<Reply, SftpError> {
        self.request(op, |id| {
            let mut w = Wr::new(FXP_EXTENDED, 64);
            w.u32(id).string(name);
            extra(&mut w);
            w.finish()
        })
        .await
    }

    // ---- reply interpretation -------------------------------------------------------------

    fn want_ok(op: &'static str, path: Option<&RemotePath>, r: Reply) -> Result<(), SftpError> {
        match r {
            Reply::Status { code, .. } if code == StatusCode::OK => Ok(()),
            Reply::Status { code, message } => Err(SftpError::status(
                op,
                code,
                &message,
                path.map(RemotePath::as_bytes),
            )),
            other => Err(unexpected(op, &other)),
        }
    }

    fn want_attrs(
        op: &'static str,
        path: Option<&RemotePath>,
        r: Reply,
    ) -> Result<Attrs, SftpError> {
        match r {
            Reply::Attrs(a) => Ok(a),
            Reply::Status { code, message } => Err(SftpError::status(
                op,
                code,
                &message,
                path.map(RemotePath::as_bytes),
            )),
            other => Err(unexpected(op, &other)),
        }
    }

    fn want_handle(
        op: &'static str,
        path: Option<&RemotePath>,
        r: Reply,
    ) -> Result<Vec<u8>, SftpError> {
        match r {
            Reply::Handle(h) => Ok(h),
            Reply::Status { code, message } => Err(SftpError::status(
                op,
                code,
                &message,
                path.map(RemotePath::as_bytes),
            )),
            other => Err(unexpected(op, &other)),
        }
    }

    fn want_one_name(
        op: &'static str,
        path: Option<&RemotePath>,
        r: Reply,
    ) -> Result<Vec<u8>, SftpError> {
        match r {
            Reply::Name(mut v) if v.len() == 1 => Ok(v.remove(0).name),
            Reply::Name(_) => Err(SftpError::Protocol(format!(
                "{op}: reply must carry exactly one name"
            ))),
            Reply::Status { code, message } => Err(SftpError::status(
                op,
                code,
                &message,
                path.map(RemotePath::as_bytes),
            )),
            other => Err(unexpected(op, &other)),
        }
    }

    // ---- paths -----------------------------------------------------------------------------

    /// The canonical absolute path of `path` (`.` is the home directory the server starts in).
    pub async fn realpath(&self, path: impl Into<RemotePath>) -> Result<RemotePath, SftpError> {
        let path = path.into();
        let r = self
            .path_request("realpath", FXP_REALPATH, &path, |_| {})
            .await?;
        let name = Self::want_one_name("realpath", Some(&path), r)?;
        if name.is_empty() || name.contains(&0) {
            return Err(SftpError::Protocol(
                "realpath returned an unusable path".into(),
            ));
        }
        Ok(RemotePath::new(name))
    }

    /// The home directory (`realpath(".")`).
    pub async fn home(&self) -> Result<RemotePath, SftpError> {
        self.realpath(".").await
    }

    // ---- attributes ------------------------------------------------------------------------

    /// Attributes, following symlinks.
    pub async fn stat(&self, path: impl Into<RemotePath>) -> Result<Attrs, SftpError> {
        let path = path.into();
        let r = self.path_request("stat", FXP_STAT, &path, |_| {}).await?;
        Self::want_attrs("stat", Some(&path), r)
    }

    /// Attributes of the link itself.
    pub async fn lstat(&self, path: impl Into<RemotePath>) -> Result<Attrs, SftpError> {
        let path = path.into();
        let r = self.path_request("lstat", FXP_LSTAT, &path, |_| {}).await?;
        Self::want_attrs("lstat", Some(&path), r)
    }

    /// `lstat`, with "no such file" as `None`.
    pub async fn try_lstat(&self, path: impl Into<RemotePath>) -> Result<Option<Attrs>, SftpError> {
        match self.lstat(path).await {
            Ok(a) => Ok(Some(a)),
            Err(e) if e.is_no_such_file() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `stat`, with "no such file" as `None`.
    pub async fn try_stat(&self, path: impl Into<RemotePath>) -> Result<Option<Attrs>, SftpError> {
        match self.stat(path).await {
            Ok(a) => Ok(Some(a)),
            Err(e) if e.is_no_such_file() => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn set_attrs(
        &self,
        path: impl Into<RemotePath>,
        attrs: &Attrs,
    ) -> Result<(), SftpError> {
        let path = path.into();
        let r = self
            .path_request("setstat", FXP_SETSTAT, &path, |w| {
                w.attrs(attrs);
            })
            .await?;
        Self::want_ok("setstat", Some(&path), r)
    }

    /// `chmod`: the permission bits only.
    pub async fn chmod(&self, path: impl Into<RemotePath>, mode: u32) -> Result<(), SftpError> {
        self.set_attrs(
            path,
            &Attrs {
                permissions: Some(mask_permission_bits(mode)),
                ..Attrs::default()
            },
        )
        .await
    }

    /// Set permission bits on `path` (`0o7777`: owner/group/other `rwx` plus setuid/setgid/sticky).
    ///
    /// Refuses symbolic links via `lstat`: POSIX `chmod(2)` / SFTP `FXP_SETSTAT` follows
    /// symlinks and would change the target's permissions instead of the link.
    pub async fn set_permissions(
        &self,
        path: impl Into<RemotePath>,
        mode: u32,
    ) -> Result<(), SftpError> {
        let path = path.into();
        let attrs = self.lstat(&path).await?;
        if attrs.is_symlink() {
            return Err(SftpError::Unsupported {
                what: "changing permissions of a symbolic link",
            });
        }
        self.chmod(&path, mask_permission_bits(mode)).await
    }

    pub async fn chown(
        &self,
        path: impl Into<RemotePath>,
        uid: u32,
        gid: u32,
    ) -> Result<(), SftpError> {
        self.set_attrs(
            path,
            &Attrs {
                uid: Some(uid),
                gid: Some(gid),
                ..Attrs::default()
            },
        )
        .await
    }

    /// Set access and modification time (seconds since the epoch; v3 has no sub-seconds).
    pub async fn set_times(
        &self,
        path: impl Into<RemotePath>,
        atime: u32,
        mtime: u32,
    ) -> Result<(), SftpError> {
        self.set_attrs(
            path,
            &Attrs {
                atime: Some(atime),
                mtime: Some(mtime),
                ..Attrs::default()
            },
        )
        .await
    }

    pub async fn truncate(&self, path: impl Into<RemotePath>, size: u64) -> Result<(), SftpError> {
        self.set_attrs(
            path,
            &Attrs {
                size: Some(size),
                ..Attrs::default()
            },
        )
        .await
    }

    // ---- links -----------------------------------------------------------------------------

    pub async fn readlink(&self, path: impl Into<RemotePath>) -> Result<RemotePath, SftpError> {
        let path = path.into();
        let r = self
            .path_request("readlink", FXP_READLINK, &path, |_| {})
            .await?;
        let name = Self::want_one_name("readlink", Some(&path), r)?;
        if name.contains(&0) {
            return Err(SftpError::Protocol("link target contains NUL".into()));
        }
        Ok(RemotePath::new(name))
    }

    /// Resolve a link lazily: its text and, when it can be reached, what it points at.
    pub async fn link_target(&self, path: impl Into<RemotePath>) -> Result<LinkTarget, SftpError> {
        let path = path.into();
        let target = self.readlink(&path).await?;
        let resolved = self.stat(&path).await.ok();
        Ok(LinkTarget { target, resolved })
    }

    /// Create `link` pointing at `target`. Uses OpenSSH's argument order (target first), which
    /// is what every server in practice implements although the draft says the opposite.
    pub async fn symlink(
        &self,
        target: impl Into<RemotePath>,
        link: impl Into<RemotePath>,
    ) -> Result<(), SftpError> {
        let (target, link) = (target.into(), link.into());
        let r = self
            .request("symlink", |id| {
                let mut w = Wr::new(
                    FXP_SYMLINK,
                    target.as_bytes().len() + link.as_bytes().len() + 16,
                );
                w.u32(id).string(target.as_bytes()).string(link.as_bytes());
                w.finish()
            })
            .await?;
        Self::want_ok("symlink", Some(&link), r)
    }

    // ---- create / remove / rename ----------------------------------------------------------

    pub async fn mkdir(
        &self,
        path: impl Into<RemotePath>,
        mode: Option<u32>,
    ) -> Result<(), SftpError> {
        let path = path.into();
        let attrs = Attrs {
            permissions: mode.map(|m| m & 0o7777),
            ..Attrs::default()
        };
        let r = self
            .path_request("mkdir", FXP_MKDIR, &path, |w| {
                w.attrs(&attrs);
            })
            .await?;
        Self::want_ok("mkdir", Some(&path), r)
    }

    /// `mkdir -p`: create `path` and any missing parents. Succeeds when it already is a
    /// directory; fails when it exists as something else.
    pub async fn mkdir_all(
        &self,
        path: impl Into<RemotePath>,
        mode: Option<u32>,
    ) -> Result<(), SftpError> {
        let path = path.into();
        // Find the deepest ancestor that exists.
        let mut missing: Vec<RemotePath> = Vec::new();
        let mut cur = Some(path.clone());
        while let Some(p) = cur {
            match self.try_stat(&p).await? {
                Some(a) if a.is_dir() => break,
                Some(_) => return Err(SftpError::Exists { path: p.display() }),
                None => {
                    cur = p.parent();
                    missing.push(p);
                    if missing.len() > 1024 {
                        return Err(SftpError::Limit("directory depth"));
                    }
                }
            }
        }
        for p in missing.into_iter().rev() {
            if let Err(e) = self.mkdir(&p, mode).await {
                // Someone else may have made it meanwhile.
                match self.try_stat(&p).await {
                    Ok(Some(a)) if a.is_dir() => {}
                    _ => return Err(e),
                }
            }
        }
        Ok(())
    }

    pub async fn remove_file(&self, path: impl Into<RemotePath>) -> Result<(), SftpError> {
        let path = path.into();
        let r = self
            .path_request("remove", FXP_REMOVE, &path, |_| {})
            .await?;
        Self::want_ok("remove", Some(&path), r)
    }

    pub async fn remove_dir(&self, path: impl Into<RemotePath>) -> Result<(), SftpError> {
        let path = path.into();
        let r = self.path_request("rmdir", FXP_RMDIR, &path, |_| {}).await?;
        Self::want_ok("rmdir", Some(&path), r)
    }

    /// Rename `from` to `to`.
    ///
    /// * `overwrite = false`: fails with [`SftpError::Exists`] when `to` exists (checked first,
    ///   and again when the server refuses, so the error is clear whatever the server says);
    /// * `overwrite = true` with `posix-rename@openssh.com`: atomic replace, refused with
    ///   [`SftpError::Exists`] when `to` is the same file as `from` (the same path written another
    ///   way, a link to it, a case-insensitive server): a replace of a file by itself must never
    ///   delete it. A rename that changes only the case of the last name goes through as a plain
    ///   rename (no overwrite);
    /// * `overwrite = true` without it: [`SftpError::ReplaceUnavailable`]. The client never removes
    ///   `to` first: a lost connection between the steps, or a `to` that is `from`, would lose the file.
    pub async fn rename(
        &self,
        from: impl Into<RemotePath>,
        to: impl Into<RemotePath>,
        overwrite: bool,
    ) -> Result<(), SftpError> {
        let (from, to) = (from.into(), to.into());
        let mut plain_only = false;
        if overwrite {
            if !self.sh().ext.posix_rename {
                return Err(SftpError::ReplaceUnavailable { path: to.display() });
            }
            if let Some(a) = self.try_lstat(&to).await? {
                // `to` exists (as far as the server can say). Is it `from`?
                let rf = self.realpath(from.clone()).await?;
                let rt = self.realpath(to.clone()).await?;
                if rf == rt {
                    let lower = |x: &[u8]| String::from_utf8_lossy(x).to_lowercase();
                    let case_only = from.parent() == to.parent()
                        && matches!((from.file_name(), to.file_name()),
                            (Some(x), Some(y)) if x != y && lower(x) == lower(y));
                    if !case_only {
                        return Err(SftpError::Exists { path: to.display() });
                    }
                    plain_only = true;
                } else if a.is_dir() {
                    return Err(SftpError::Exists { path: to.display() });
                }
            }
            if !plain_only {
                let r = self
                    .extended("posix-rename", b"posix-rename@openssh.com", |w| {
                        w.string(from.as_bytes()).string(to.as_bytes());
                    })
                    .await?;
                return Self::want_ok("posix-rename", Some(&from), r);
            }
        }
        if !plain_only && self.try_lstat(&to).await?.is_some() {
            return Err(SftpError::Exists { path: to.display() });
        }
        let r = self
            .request("rename", |id| {
                let mut w = Wr::new(FXP_RENAME, from.as_bytes().len() + to.as_bytes().len() + 16);
                w.u32(id).string(from.as_bytes()).string(to.as_bytes());
                w.finish()
            })
            .await?;
        match Self::want_ok("rename", Some(&from), r) {
            Err(e) if e.status_code() == Some(StatusCode::FAILURE) => {
                if !plain_only && matches!(self.try_lstat(&to).await, Ok(Some(_))) {
                    Err(SftpError::Exists { path: to.display() })
                } else {
                    Err(e)
                }
            }
            other => other,
        }
    }

    /// `posix-rename` and nothing else: no look at the target, no `realpath`. For the engine, which has
    /// looked at the target itself a moment ago and whose source is its own temporary name (never the
    /// target); [`SftpClient::rename`] is the entry point for everybody else.
    pub(crate) async fn posix_rename_direct(
        &self,
        from: &RemotePath,
        to: &RemotePath,
    ) -> Result<(), SftpError> {
        if !self.sh().ext.posix_rename {
            return Err(SftpError::ReplaceUnavailable { path: to.display() });
        }
        let r = self
            .extended("posix-rename", b"posix-rename@openssh.com", |w| {
                w.string(from.as_bytes()).string(to.as_bytes());
            })
            .await?;
        Self::want_ok("posix-rename", Some(from), r)
    }

    /// A plain `SSH_FXP_RENAME` with no look at the target first (the probe asks the server what it does).
    pub(crate) async fn rename_plain(
        &self,
        from: &RemotePath,
        to: &RemotePath,
    ) -> Result<(), SftpError> {
        let r = self
            .request("rename", |id| {
                let mut w = Wr::new(FXP_RENAME, from.as_bytes().len() + to.as_bytes().len() + 16);
                w.u32(id).string(from.as_bytes()).string(to.as_bytes());
                w.finish()
            })
            .await?;
        Self::want_ok("rename", Some(from), r)
    }

    /// `hardlink@openssh.com`: make `new` another name of `existing`. Fails (it never replaces) when
    /// `new` exists; [`SftpError::Exists`] then, whatever the server's status says.
    pub(crate) async fn hardlink(
        &self,
        existing: &RemotePath,
        new: &RemotePath,
    ) -> Result<(), SftpError> {
        if !self.sh().ext.hardlink {
            return Err(SftpError::Unsupported {
                what: "hardlink@openssh.com",
            });
        }
        let r = self
            .extended("hardlink", b"hardlink@openssh.com", |w| {
                w.string(existing.as_bytes()).string(new.as_bytes());
            })
            .await?;
        match Self::want_ok("hardlink", Some(existing), r) {
            Err(e) if e.status_code() == Some(StatusCode::FAILURE) => {
                if matches!(self.try_lstat(new).await, Ok(Some(_))) {
                    Err(SftpError::Exists {
                        path: new.display(),
                    })
                } else {
                    Err(e)
                }
            }
            other => other,
        }
    }

    // ---- file system information -----------------------------------------------------------

    /// Free space and inode counts (`statvfs@openssh.com`).
    pub async fn statvfs(&self, path: impl Into<RemotePath>) -> Result<VfsStat, SftpError> {
        if !self.sh().ext.statvfs {
            return Err(SftpError::Unsupported {
                what: "statvfs@openssh.com",
            });
        }
        let path = path.into();
        let r = self
            .extended("statvfs", b"statvfs@openssh.com", |w| {
                w.string(path.as_bytes());
            })
            .await?;
        match r {
            Reply::Extended(b) => {
                let mut rd = Rd::new(&b);
                let mut n = || {
                    rd.u64()
                        .map_err(|WireError(w)| SftpError::Protocol(format!("statvfs reply: {w}")))
                };
                Ok(VfsStat {
                    block_size: n()?,
                    fragment_size: n()?,
                    blocks: n()?,
                    blocks_free: n()?,
                    blocks_avail: n()?,
                    files: n()?,
                    files_free: n()?,
                    files_avail: n()?,
                    fsid: n()?,
                    flags: n()?,
                    name_max: n()?,
                })
            }
            Reply::Status { code, message } => Err(SftpError::status(
                "statvfs",
                code,
                &message,
                Some(path.as_bytes()),
            )),
            other => Err(unexpected("statvfs", &other)),
        }
    }

    // ---- files -----------------------------------------------------------------------------

    /// Open a file. `attrs` (usually just permissions) applies when the file is created.
    pub async fn open_file(
        &self,
        path: impl Into<RemotePath>,
        flags: OpenFlags,
        attrs: &Attrs,
    ) -> Result<SftpFile, SftpError> {
        let path = path.into();
        let permit = self.acquire_handle().await?;
        let r = self
            .path_request("open", FXP_OPEN, &path, |w| {
                w.u32(flags.0).attrs(attrs);
            })
            .await?;
        let h = Self::want_handle("open", Some(&path), r)?;
        Ok(SftpFile {
            client: self.clone(),
            handle: Arc::new(h),
            closed: Arc::new(AtomicBool::new(false)),
            path,
            permit: Mutex::new(permit),
        })
    }

    /// Open a file for reading.
    pub async fn open_read(&self, path: impl Into<RemotePath>) -> Result<SftpFile, SftpError> {
        self.open_file(path, OpenFlags::READ, &Attrs::default())
            .await
    }

    // ---- directories -----------------------------------------------------------------------

    /// Start listing a directory. Entries arrive in batches through [`DirReader::next_batch`], so
    /// a directory of millions of entries never has to fit in memory.
    pub async fn read_dir(&self, path: impl Into<RemotePath>) -> Result<DirReader, SftpError> {
        let path = path.into();
        let permit = self.acquire_handle().await?;
        let r = self
            .path_request("opendir", FXP_OPENDIR, &path, |_| {})
            .await?;
        let h = Self::want_handle("opendir", Some(&path), r)?;
        Ok(DirReader {
            permit: Mutex::new(permit),
            saw_dot: false,
            saw_dotdot: false,
            client: self.clone(),
            handle: Arc::new(h),
            closed: Arc::new(AtomicBool::new(false)),
            path,
            seen: std::collections::HashSet::new(),
            hasher: RandomState::new(),
            total: 0,
            repeat_batches: 0,
            rejected: Vec::new(),
            rejected_count: 0,
            done: false,
        })
    }

    /// The whole listing in memory (bounded by [`SftpOptions::max_dir_entries`]).
    pub async fn list_dir(&self, path: impl Into<RemotePath>) -> Result<Vec<DirEntry>, SftpError> {
        let mut rd = self.read_dir(path).await?;
        let mut all = Vec::new();
        while let Some(b) = rd.next_batch().await? {
            all.extend(b);
        }
        rd.close().await;
        Ok(all)
    }

    pub(crate) async fn close_handle(&self, h: &[u8]) -> Result<(), SftpError> {
        let r = self.handle_request("close", FXP_CLOSE, h, |_| {}).await?;
        Self::want_ok("close", None, r)
    }
}

fn unexpected(op: &'static str, r: &Reply) -> SftpError {
    SftpError::Protocol(format!(
        "{op}: the server answered with a {} packet",
        r.kind()
    ))
}

fn parse_version(frame: &[u8]) -> Result<Extensions, SftpError> {
    let bad = |w: &str| SftpError::Protocol(format!("version reply: {w}"));
    let mut r = Rd::new(frame);
    let ty = r.u8().map_err(|WireError(w)| bad(w))?;
    if ty != FXP_VERSION {
        return Err(bad("not a VERSION packet"));
    }
    let v = r.u32().map_err(|WireError(w)| bad(w))?;
    if v != 3 {
        return Err(SftpError::Protocol(format!(
            "server speaks SFTP version {v}, only 3 is supported"
        )));
    }
    let mut ext = Extensions::default();
    let mut n = 0;
    while r.remaining() > 0 {
        n += 1;
        if n > MAX_EXT_PAIRS {
            return Err(bad("too many extensions"));
        }
        let name = r.string().map_err(|WireError(w)| bad(w))?;
        let ver = r.string().map_err(|WireError(w)| bad(w))?;
        match (name, ver) {
            (b"posix-rename@openssh.com", b"1") => ext.posix_rename = true,
            (b"statvfs@openssh.com", b"2") => ext.statvfs = true,
            (b"fsync@openssh.com", b"1") => ext.fsync = true,
            (b"limits@openssh.com", b"1") => ext.limits = true,
            (b"hardlink@openssh.com", b"1") => ext.hardlink = true,
            _ => {}
        }
    }
    Ok(ext)
}

/// The text for a read that ended because the whole connection was lost. The SFTP channel
/// closing is only how the loss shows up here; naming the server for it would blame the wrong
/// side when the link froze or reset.
fn link_loss_text(why: &str) -> String {
    format!("the connection to the server was lost ({why})")
}

/// A read error that is a closed stream, explained by the connection's loss reason when the
/// connection has one (it gets a moment to say so: the channel can end just before it does).
async fn explain_by_link_loss(
    e: SftpError,
    loss: Option<&mut tokio::sync::watch::Receiver<Option<crate::ssh::SshError>>>,
) -> SftpError {
    let (SftpError::ConnectionLost(_), Some(loss)) = (&e, loss) else {
        return e;
    };
    let seen = tokio::time::timeout(Duration::from_millis(300), loss.wait_for(Option::is_some))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|v| v.clone());
    match seen {
        Some(crate::ssh::SshError::ConnectionLost(why)) => {
            SftpError::ConnectionLost(link_loss_text(&why))
        }
        _ => e,
    }
}

/// Read one frame (`u32 length`, then the payload). A length above `cap` or of zero is a
/// protocol error. `progress` is touched whenever bytes arrive, so the watchdog sees a slow
/// transfer as alive.
async fn read_frame<R: AsyncRead + Unpin>(
    rd: &mut R,
    cap: usize,
    progress: Option<(&Instant, &AtomicU64)>,
) -> Result<Bytes, SftpError> {
    let mut lenb = [0u8; 4];
    rd.read_exact(&mut lenb).await.map_err(|e| {
        SftpError::ConnectionLost(match e.kind() {
            std::io::ErrorKind::UnexpectedEof => "the server closed the SFTP channel".to_string(),
            _ => e.to_string(),
        })
    })?;
    let len = u32::from_be_bytes(lenb) as usize;
    if len == 0 {
        return Err(SftpError::Protocol("empty packet".into()));
    }
    if len > cap {
        return Err(SftpError::Protocol(format!(
            "packet of {len} bytes exceeds the limit of {cap}"
        )));
    }
    let mut buf = BytesMut::with_capacity(len);
    while buf.len() < len {
        let want = (len - buf.len()).min(64 * 1024);
        let before = buf.len();
        let mut limited = (&mut *rd).take(want as u64);
        let n = limited
            .read_buf(&mut buf)
            .await
            .map_err(|e| SftpError::ConnectionLost(e.to_string()))?;
        if n == 0 || buf.len() == before {
            return Err(SftpError::ConnectionLost(
                "the server closed the SFTP channel in the middle of a packet".into(),
            ));
        }
        if let Some((start, last_rx_ms)) = progress {
            let ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            last_rx_ms.store(ms, Ordering::Release);
        }
    }
    Ok(buf.freeze())
}

/// An open remote file. Close it with [`close`](Self::close); dropping closes it in the
/// background (best effort).
pub struct SftpFile {
    client: SftpClient,
    handle: Arc<Vec<u8>>,
    closed: Arc<AtomicBool>,
    path: RemotePath,
    /// The server-side handle slot, returned on close or drop.
    permit: Mutex<Option<OwnedSemaphorePermit>>,
}

impl std::fmt::Debug for SftpFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SftpFile")
            .field("path", &self.path)
            .finish()
    }
}

impl SftpFile {
    pub fn path(&self) -> &RemotePath {
        &self.path
    }

    /// The session's request size limits.
    pub fn limits(&self) -> Limits {
        self.client.limits()
    }

    /// Read up to `len` bytes at `offset`. An empty result is the end of the file. The server
    /// may return fewer bytes than asked without being at the end; it never returns more.
    pub async fn read_at(&self, offset: u64, len: u32) -> Result<Bytes, SftpError> {
        self.read_at_notifying(offset, len, || {}).await
    }

    /// Like [`read_at`](Self::read_at), invoking `on_sent` immediately after the request frame is
    /// enqueued to the session writer channel.
    pub(crate) async fn read_at_notifying(
        &self,
        offset: u64,
        len: u32,
        on_sent: impl FnOnce(),
    ) -> Result<Bytes, SftpError> {
        let len = len.min(self.client.limits().read_len).max(1);
        let r = self
            .client
            .handle_request_notifying(
                "read",
                FXP_READ,
                &self.handle,
                |w| {
                    w.u64(offset).u32(len);
                },
                on_sent,
            )
            .await?;
        match r {
            Reply::Data(d) if d.is_empty() => {
                Err(SftpError::Protocol("read: empty data packet".into()))
            }
            Reply::Data(d) if d.len() > len as usize => Err(SftpError::Protocol(
                "read: the server sent more than was asked".into(),
            )),
            Reply::Data(d) => Ok(d),
            Reply::Status { code, .. } if code == StatusCode::EOF => Ok(Bytes::new()),
            Reply::Status { code, message } => Err(SftpError::status(
                "read",
                code,
                &message,
                Some(self.path.as_bytes()),
            )),
            other => Err(unexpected("read", &other)),
        }
    }

    /// One write request of at most [`Limits::write_len`] bytes (larger data is an error here;
    /// use [`write_all_at`](Self::write_all_at) to split).
    pub async fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), SftpError> {
        if data.len() > self.client.limits().write_len as usize {
            return Err(SftpError::Limit("write larger than the server's limit"));
        }
        let r = self
            .client
            .handle_request_with_cap("write", FXP_WRITE, &self.handle, data.len(), |w| {
                w.u64(offset).string(data);
            })
            .await?;
        SftpClient::want_ok("write", Some(&self.path), r)
    }

    /// Write any amount of data, split to the server's limit, one request after the other.
    pub async fn write_all_at(&self, offset: u64, data: &[u8]) -> Result<(), SftpError> {
        let step = self.client.limits().write_len as usize;
        let mut off = offset;
        for c in data.chunks(step) {
            self.write_at(off, c).await?;
            off += c.len() as u64;
        }
        Ok(())
    }

    pub async fn fstat(&self) -> Result<Attrs, SftpError> {
        self.fstat_notifying(|| {}).await
    }

    /// Like [`fstat`](Self::fstat), invoking `on_sent` immediately after the request frame is
    /// enqueued to the session writer channel.
    pub(crate) async fn fstat_notifying(&self, on_sent: impl FnOnce()) -> Result<Attrs, SftpError> {
        let r = self
            .client
            .handle_request_notifying("fstat", FXP_FSTAT, &self.handle, |_| {}, on_sent)
            .await?;
        SftpClient::want_attrs("fstat", Some(&self.path), r)
    }

    pub async fn set_attrs(&self, attrs: &Attrs) -> Result<(), SftpError> {
        let r = self
            .client
            .handle_request("fsetstat", FXP_FSETSTAT, &self.handle, |w| {
                w.attrs(attrs);
            })
            .await?;
        SftpClient::want_ok("fsetstat", Some(&self.path), r)
    }

    /// Flush to disk on the server (`fsync@openssh.com`).
    pub async fn fsync(&self) -> Result<(), SftpError> {
        if !self.client.sh().ext.fsync {
            return Err(SftpError::Unsupported {
                what: "fsync@openssh.com",
            });
        }
        let r = self
            .client
            .extended("fsync", b"fsync@openssh.com", |w| {
                w.string(&self.handle);
            })
            .await?;
        SftpClient::want_ok("fsync", Some(&self.path), r)
    }

    pub async fn close(&self) -> Result<(), SftpError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let permit = lock(&self.permit).take();
        // Spawn a single task owning `permit` and sending at most one `FXP_CLOSE`. If this future
        // is cancelled while awaiting the reply, the task detaches and still finishes closing and
        // releases `permit` once the server replies — never sending a duplicate `FXP_CLOSE`.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (c, h) = (self.client.clone(), self.handle.clone());
            let task = rt.spawn(async move {
                let _permit = permit;
                c.close_handle(&h).await
            });
            match task.await {
                Ok(r) => r,
                Err(_) => Ok(()),
            }
        } else {
            let _permit = permit;
            self.client.close_handle(&self.handle).await
        }
    }
}

impl Drop for SftpFile {
    fn drop(&mut self) {
        close_in_background(&self.client, &self.handle, &self.closed, &self.permit);
    }
}

fn close_in_background(
    client: &SftpClient,
    handle: &Arc<Vec<u8>>,
    closed: &Arc<AtomicBool>,
    permit: &Mutex<Option<OwnedSemaphorePermit>>,
) {
    if closed.swap(true, Ordering::AcqRel) {
        return;
    }
    let permit = lock(permit).take();
    if client.is_closed() {
        return;
    }
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let (c, h) = (client.clone(), handle.clone());
        rt.spawn(async move {
            let _permit = permit;
            let _ = c.close_handle(&h).await;
        });
    }
}

/// A directory being listed.
pub struct DirReader {
    client: SftpClient,
    handle: Arc<Vec<u8>>,
    closed: Arc<AtomicBool>,
    path: RemotePath,
    seen: std::collections::HashSet<u64>,
    hasher: RandomState,
    total: usize,
    repeat_batches: u32,
    rejected: Vec<Untrusted>,
    rejected_count: usize,
    done: bool,
    permit: Mutex<Option<OwnedSemaphorePermit>>,
    saw_dot: bool,
    saw_dotdot: bool,
}

/// Remember at most this many refused names for display.
const MAX_REJECTED_KEPT: usize = 16;

impl DirReader {
    pub fn path(&self) -> &RemotePath {
        &self.path
    }

    /// Entries returned so far.
    pub fn count(&self) -> usize {
        self.total
    }

    /// How many names the server listed that were refused (`/`, NUL, empty, ...), and the
    /// first few of them for display.
    pub fn rejected(&self) -> (usize, &[Untrusted]) {
        (self.rejected_count, &self.rejected)
    }

    /// The next batch, or `None` at the end. `.` and `..` are dropped, so is any name that is
    /// not one plain component, and any name already listed (duplicates are counted as
    /// rejected). Fails when the listing exceeds [`SftpOptions::max_dir_entries`] or keeps
    /// repeating itself.
    pub async fn next_batch(&mut self) -> Result<Option<Vec<DirEntry>>, SftpError> {
        if self.done {
            return Ok(None);
        }
        loop {
            let r = self
                .client
                .handle_request("readdir", FXP_READDIR, &self.handle, |_| {})
                .await?;
            let names = match r {
                Reply::Name(v) => v,
                Reply::Status { code, .. } if code == StatusCode::EOF => {
                    self.done = true;
                    return Ok(None);
                }
                Reply::Status { code, message } => {
                    return Err(SftpError::status(
                        "readdir",
                        code,
                        &message,
                        Some(self.path.as_bytes()),
                    ));
                }
                other => return Err(unexpected("readdir", &other)),
            };
            if names.is_empty() {
                // A NAME with no entries cannot make progress; treat it like a repeat.
                self.repeat_batches += 1;
                if self.repeat_batches >= 3 {
                    return Err(SftpError::Protocol(
                        "directory listing makes no progress".into(),
                    ));
                }
                continue;
            }
            let mut out = Vec::with_capacity(names.len());
            let mut fresh = 0usize;
            let mut refused = 0usize;
            for n in names {
                if n.name == b"." || n.name == b".." {
                    // Progress only the first time each is listed.
                    let seen = if n.name == b"." {
                        &mut self.saw_dot
                    } else {
                        &mut self.saw_dotdot
                    };
                    if !*seen {
                        *seen = true;
                        fresh += 1;
                    }
                    continue;
                }
                if check_remote_name(&n.name).is_err() {
                    self.reject(&n.name);
                    refused += 1;
                    continue;
                }
                let h = self.hasher.hash_one(&n.name);
                if !self.seen.insert(h) {
                    self.reject(&n.name);
                    continue;
                }
                fresh += 1;
                out.push(DirEntry {
                    name: RemoteName(n.name),
                    attrs: n.attrs,
                });
            }
            if self.rejected_count > self.client.sh().opts.max_rejected_names {
                return Err(SftpError::Protocol(
                    "directory listing is full of refused names".into(),
                ));
            }
            if fresh == 0 && out.is_empty() && refused > 0 {
                // Only refused names: not progress, but bounded by the cap above.
                continue;
            }
            if fresh == 0 {
                self.repeat_batches += 1;
                if self.repeat_batches >= 3 {
                    return Err(SftpError::Protocol(
                        "directory listing repeats itself".into(),
                    ));
                }
                continue;
            }
            self.repeat_batches = 0;
            self.total += out.len();
            if self.total > self.client.sh().opts.max_dir_entries {
                return Err(SftpError::Limit(
                    "directory has more entries than the configured maximum",
                ));
            }
            if out.is_empty() {
                continue;
            }
            return Ok(Some(out));
        }
    }

    fn reject(&mut self, name: &[u8]) {
        self.rejected_count += 1;
        if self.rejected.len() < MAX_REJECTED_KEPT {
            self.rejected.push(super::error::display_bytes(name));
        }
    }

    pub async fn close(&mut self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let permit = lock(&self.permit).take();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (c, h) = (self.client.clone(), self.handle.clone());
            let task = rt.spawn(async move {
                let _permit = permit;
                let _ = c.close_handle(&h).await;
            });
            let _ = task.await;
        } else {
            let _permit = permit;
            let _ = self.client.close_handle(&self.handle).await;
        }
    }
}

impl Drop for DirReader {
    fn drop(&mut self) {
        close_in_background(&self.client, &self.handle, &self.closed, &self.permit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn watchdog_parks_when_idle_and_times_out_hung_request() {
        let (a, mut b) = tokio::io::duplex(64 * 1024);
        let _server = tokio::spawn(async move {
            let mut init = [0u8; 9];
            let _ = b.read_exact(&mut init).await;
            // SFTP v3 version reply (no extensions).
            let ver = [0u8, 0, 0, 5, 2, 0, 0, 0, 3];
            let _ = b.write_all(&ver).await;
            // Read requests and stay silent to trigger request timeout.
            let mut buf = [0u8; 256];
            while let Ok(n) = b.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        });
        let opts = SftpOptions {
            handshake_timeout: Duration::from_millis(500),
            request_timeout: Duration::from_millis(120),
            ..SftpOptions::default()
        };
        let client = SftpClient::from_stream(a, opts).await.unwrap();
        // Idle longer than request_timeout + watchdog tick: session stays alive.
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!client.is_closed(), "idle session must not time out");
        assert!(lock(&client.sh().pending).is_empty());

        // Now issue a request that the server never answers: watchdog wakes and times it out.
        let r = client.stat(&RemotePath::new(b"/x")).await;
        assert!(
            matches!(r, Err(SftpError::Timeout { op: "request" })),
            "expected request timeout, got {r:?}"
        );
        assert!(client.is_closed());
    }

    async fn read_frame(s: &mut tokio::io::DuplexStream) -> Option<(u8, u32, Bytes)> {
        let mut len_buf = [0u8; 4];
        if s.read_exact(&mut len_buf).await.is_err() {
            return None;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut body = vec![0u8; len];
        s.read_exact(&mut body).await.ok()?;
        let mut rd = Rd::new(&body);
        let ty = rd.u8().ok()?;
        let id = rd.u32().ok()?;
        let rest = Bytes::copy_from_slice(&body[rd.pos..]);
        Some((ty, id, rest))
    }

    async fn handshake(s: &mut tokio::io::DuplexStream) {
        let mut init = [0u8; 9];
        s.read_exact(&mut init).await.unwrap();
        // SSH_FXP_VERSION = 3
        s.write_all(&[0, 0, 0, 5, FXP_VERSION, 0, 0, 0, 3])
            .await
            .unwrap();
    }

    #[test]
    fn mask_permission_bits_strips_file_type_and_keeps_special_bits() {
        assert_eq!(mask_permission_bits(0o100_644), 0o0644);
        assert_eq!(mask_permission_bits(0o040_755), 0o0755);
        assert_eq!(mask_permission_bits(0o120_777), 0o0777);
        assert_eq!(mask_permission_bits(0o4755), 0o4755);
        assert_eq!(mask_permission_bits(0o2750), 0o2750);
        assert_eq!(mask_permission_bits(0o1777), 0o1777);
        assert_eq!(mask_permission_bits(0o7777), 0o7777);
        assert_eq!(mask_permission_bits(u32::MAX), 0o7777);
    }

    #[tokio::test]
    async fn set_permissions_refuses_symlinks_via_lstat() {
        let (a, mut b) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            handshake(&mut b).await;
            let (ty, id, _rest) = read_frame(&mut b).await.unwrap();
            assert_eq!(ty, FXP_LSTAT);
            let mut w = Wr::new(FXP_ATTRS, 32);
            w.u32(id).attrs(&Attrs {
                permissions: Some(0o120_777),
                ..Attrs::default()
            });
            b.write_all(&w.finish()).await.unwrap();
            // Client must not send FXP_SETSTAT after seeing a symlink.
            assert!(read_frame(&mut b).await.is_none());
        });
        let client = SftpClient::from_stream(a, SftpOptions::default())
            .await
            .unwrap();
        let err = client
            .set_permissions("/tmp/link", 0o644)
            .await
            .unwrap_err();
        assert!(matches!(err, SftpError::Unsupported { .. }), "{err:?}");
        drop(client);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn set_permissions_masks_and_sends_setstat_for_regular_file() {
        let (a, mut b) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            handshake(&mut b).await;
            let (ty, id, _rest) = read_frame(&mut b).await.unwrap();
            assert_eq!(ty, FXP_LSTAT);
            let mut w = Wr::new(FXP_ATTRS, 32);
            w.u32(id).attrs(&Attrs {
                permissions: Some(0o100_644),
                ..Attrs::default()
            });
            b.write_all(&w.finish()).await.unwrap();

            let (ty2, id2, rest2) = read_frame(&mut b).await.unwrap();
            assert_eq!(ty2, FXP_SETSTAT);
            let mut rd = Rd::new(&rest2);
            assert_eq!(rd.string().unwrap(), b"/tmp/file");
            let attrs = rd.attrs().unwrap();
            assert_eq!(attrs.permissions, Some(0o1755));
            let mut ok = Wr::new(FXP_STATUS, 32);
            ok.u32(id2).u32(0).string(b"").string(b"");
            b.write_all(&ok.finish()).await.unwrap();
        });
        let client = SftpClient::from_stream(a, SftpOptions::default())
            .await
            .unwrap();
        client
            .set_permissions("/tmp/file", 0o101_755)
            .await
            .unwrap();
        drop(client);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn readlink_returns_target_and_rejects_nul() {
        let (a, mut b) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            handshake(&mut b).await;
            // First readlink: valid target.
            let (ty, id, rest) = read_frame(&mut b).await.unwrap();
            assert_eq!(ty, FXP_READLINK);
            let mut rd = Rd::new(&rest);
            assert_eq!(rd.string().unwrap(), b"/tmp/good");
            let mut w = Wr::new(FXP_NAME, 64);
            w.u32(id)
                .u32(1)
                .string(b"../target.txt")
                .string(b"")
                .attrs(&Attrs::default());
            b.write_all(&w.finish()).await.unwrap();

            // Second readlink: hostile NUL in target.
            let (ty2, id2, _rest2) = read_frame(&mut b).await.unwrap();
            assert_eq!(ty2, FXP_READLINK);
            let mut w2 = Wr::new(FXP_NAME, 64);
            w2.u32(id2)
                .u32(1)
                .string(b"bad\0target")
                .string(b"")
                .attrs(&Attrs::default());
            b.write_all(&w2.finish()).await.unwrap();
        });
        let client = SftpClient::from_stream(a, SftpOptions::default())
            .await
            .unwrap();
        let target = client.readlink("/tmp/good").await.unwrap();
        assert_eq!(target.as_bytes(), b"../target.txt");
        let err = client.readlink("/tmp/evil").await.unwrap_err();
        assert!(matches!(err, SftpError::Protocol(_)), "{err:?}");
        drop(client);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_open_closes_late_server_handle() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (a, mut b) = tokio::io::duplex(64 * 1024);
            let (open_seen_tx, open_seen_rx) = tokio::sync::oneshot::channel::<()>();
            let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
            let (close_done_tx, close_done_rx) = tokio::sync::oneshot::channel::<()>();
            let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                handshake(&mut b).await;
                let (ty, id, _rest) = read_frame(&mut b).await.unwrap();
                assert_eq!(ty, FXP_OPEN);
                let _ = open_seen_tx.send(());
                let _ = dropped_rx.await;
                let mut w = Wr::new(FXP_HANDLE, 16);
                w.u32(id).string(b"late-h1");
                b.write_all(&w.finish()).await.unwrap();

                // Even though the caller cancelled open_read, the reader must close the handle.
                let (ty2, id2, rest2) = read_frame(&mut b).await.unwrap();
                assert_eq!(ty2, FXP_CLOSE);
                let mut rd = Rd::new(&rest2);
                assert_eq!(rd.string().unwrap(), b"late-h1");
                let mut ok = Wr::new(FXP_STATUS, 32);
                ok.u32(id2).u32(0).string(b"").string(b"");
                b.write_all(&ok.finish()).await.unwrap();
                let _ = close_done_tx.send(());
                let _ = finish_rx.await;
            });
            let client = SftpClient::from_stream(a, SftpOptions::default())
                .await
                .unwrap();
            let mut fut = Box::pin(client.open_read("/tmp/slow"));
            tokio::select! {
                _ = &mut fut => panic!("open_read should not complete before reply"),
                _ = open_seen_rx => {}
            }
            // Drop the pending open_read future before the server sends FXP_HANDLE.
            drop(fut);
            let _ = dropped_tx.send(());
            tokio::time::timeout(Duration::from_secs(3), close_done_rx)
                .await
                .expect("server timed out waiting for FXP_CLOSE")
                .unwrap();
            assert!(
                !client.is_closed(),
                "closing orphaned handle must keep session alive"
            );
            let _ = finish_tx.send(());
            drop(client);
            tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .expect("server join timed out")
                .unwrap();
        })
        .await
        .expect("cancelled_open_closes_late_server_handle timed out");
    }

    #[tokio::test]
    async fn a_dead_link_is_reported_as_a_lost_connection_not_a_server_closing_sftp() {
        let (a, mut b) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            handshake(&mut b).await;
            // Read the request, then end the stream without answering (the channel closes
            // because the connection's keepalive gave up).
            let _ = read_frame(&mut b).await;
        });
        let (tx, rx) = tokio::sync::watch::channel(None);
        let (rd, wr) = tokio::io::split(a);
        let client = SftpClient::from_parts(rd, wr, SftpOptions::default(), None, None, Some(rx))
            .await
            .unwrap();
        tx.send_replace(Some(crate::ssh::SshError::ConnectionLost(
            "keepalive timeout (no reply from server)".into(),
        )));
        let r = client.stat(&RemotePath::new(b"/x")).await;
        server.await.unwrap();
        let Err(SftpError::ConnectionLost(m)) = r else {
            panic!("expected a lost connection, got {r:?}");
        };
        assert!(m.contains("keepalive timeout"), "{m}");
        assert!(!m.contains("server closed"), "{m}");
    }

    #[tokio::test]
    async fn a_closed_sftp_channel_on_a_live_link_still_says_the_server_closed_it() {
        let (a, mut b) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            handshake(&mut b).await;
            let _ = read_frame(&mut b).await;
        });
        let (_tx, rx) = tokio::sync::watch::channel(None);
        let (rd, wr) = tokio::io::split(a);
        let client = SftpClient::from_parts(rd, wr, SftpOptions::default(), None, None, Some(rx))
            .await
            .unwrap();
        let r = client.stat(&RemotePath::new(b"/x")).await;
        server.await.unwrap();
        let Err(SftpError::ConnectionLost(m)) = r else {
            panic!("expected a lost connection, got {r:?}");
        };
        assert!(m.contains("server closed the SFTP channel"), "{m}");
    }
}
