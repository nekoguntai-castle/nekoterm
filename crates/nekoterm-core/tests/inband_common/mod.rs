//! Helpers shared by the in-band tests: a fake session with a scripted remote peer, an event
//! collector, a fault-injecting session wrapper and the Docker fixture.
#![allow(dead_code)]

use bytes::Bytes;
use nekoterm_core::inband::testkit::{Faults, Rng};
use nekoterm_core::inband::*;
use nekoterm_core::stream::{
    BoxFuture, ByteSession, SessionEnd, SessionEvent, SessionKind, SessionState,
};
use std::any::Any;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

mod trace;
#[allow(unused_imports)]
pub use trace::{stamp, traced};

// ----- a fake session ------------------------------------------------------------------------------

pub struct Fake {
    pub w: mpsc::UnboundedSender<Bytes>,
}

impl ByteSession for Fake {
    fn kind(&self) -> SessionKind {
        SessionKind::Pty
    }
    fn state(&self) -> SessionState {
        SessionState::Running
    }
    fn try_write(&self, data: Bytes) -> bool {
        self.w.send(data).is_ok()
    }
    fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
        let ok = self.w.send(data).is_ok();
        Box::pin(async move { ok })
    }
    fn write_blocking(&self, data: Bytes) -> bool {
        self.w.send(data).is_ok()
    }
    fn resize(&self, _: u16, _: u16) -> io::Result<()> {
        Ok(())
    }
    fn close(&self) {}
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A fake session whose writes can be made to fail or to never complete (a remote that does not read).
pub struct Gated {
    pub w: mpsc::UnboundedSender<Bytes>,
    pub fail: Arc<std::sync::atomic::AtomicBool>,
    pub stuck: Arc<std::sync::atomic::AtomicBool>,
}

impl ByteSession for Gated {
    fn kind(&self) -> SessionKind {
        SessionKind::Pty
    }
    fn state(&self) -> SessionState {
        SessionState::Running
    }
    fn try_write(&self, data: Bytes) -> bool {
        !self.fail.load(std::sync::atomic::Ordering::SeqCst) && self.w.send(data).is_ok()
    }
    fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if self.stuck.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            !self.fail.load(std::sync::atomic::Ordering::SeqCst) && self.w.send(data).is_ok()
        })
    }
    fn write_blocking(&self, data: Bytes) -> bool {
        self.try_write(data)
    }
    fn resize(&self, _: u16, _: u16) -> io::Result<()> {
        Ok(())
    }
    fn close(&self) {}
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub type GatedParts = (
    Arc<dyn ByteSession>,
    mpsc::Sender<SessionEvent>,
    mpsc::Receiver<SessionEvent>,
    mpsc::UnboundedReceiver<Bytes>,
    Arc<std::sync::atomic::AtomicBool>,
    Arc<std::sync::atomic::AtomicBool>,
);

/// Like [`fake_session`], plus the `fail` and `stuck` switches of the writes.
pub fn gated_session() -> GatedParts {
    let (w, wrx) = mpsc::unbounded_channel();
    let (tx, rx) = mpsc::channel(8);
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stuck = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = Gated {
        w,
        fail: fail.clone(),
        stuck: stuck.clone(),
    };
    (Arc::new(s), tx, rx, wrx, fail, stuck)
}

pub type FakeParts = (
    Arc<dyn ByteSession>,
    mpsc::Sender<SessionEvent>,
    mpsc::Receiver<SessionEvent>,
    mpsc::UnboundedReceiver<Bytes>,
);

/// A session whose output is whatever the test sends on the returned sender and whose input
/// shows up on the returned receiver.
pub fn fake_session() -> FakeParts {
    let (w, wrx) = mpsc::unbounded_channel();
    let (tx, rx) = mpsc::channel(8);
    (Arc::new(Fake { w }), tx, rx, wrx)
}

pub struct Remote {
    /// Everything the driver wrote to it.
    pub got: Arc<Mutex<Vec<u8>>>,
}

/// Apply faults to a byte stream (`sent` counts bytes for `die_after`).
pub fn apply_faults(f: &Faults, rng: &mut Rng, sent: &mut usize, data: Vec<u8>) -> Vec<u8> {
    if f.drop_ppm == 0
        && f.corrupt_ppm == 0
        && f.garbage_ppm == 0
        && !f.strip_high_bit
        && !f.eat_flow_control
        && f.die_after == 0
        && f.flip_at.is_empty()
    {
        *sent += data.len();
        return data;
    }
    let mut res = Vec::with_capacity(data.len());
    for mut b in data {
        *sent += 1;
        if f.die_after != 0 && *sent > f.die_after {
            continue;
        }
        if f.eat_flow_control && matches!(b & 0x7f, 0x11 | 0x13) {
            continue;
        }
        if f.flip_at.contains(&(*sent - 1)) {
            b ^= 0x10;
        }
        if f.drop_ppm != 0 && rng.below(1_000_000) < f.drop_ppm as u64 {
            continue;
        }
        if f.corrupt_ppm != 0 && rng.below(1_000_000) < f.corrupt_ppm as u64 {
            b ^= 1 << rng.below(8);
        }
        if f.strip_high_bit {
            b &= 0x7f;
        }
        res.push(b);
        if f.garbage_ppm != 0 && rng.below(1_000_000) < f.garbage_ppm as u64 {
            res.push(rng.next() as u8);
        }
    }
    res
}

/// Drive a peer machine as the remote end: its output becomes `Data` events cut at random sizes
/// (so signatures straddle chunks) after `faults`; what the driver writes is fed to it (after
/// `wfaults`). `suffix` is sent once the peer is over (the shell prompt).
#[allow(clippy::too_many_arguments)]
pub fn run_peer_faulty(
    mut peer: Box<dyn Machine>,
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    tx: mpsc::Sender<SessionEvent>,
    mut wrx: mpsc::UnboundedReceiver<Bytes>,
    seed: u64,
    cut: usize,
    faults: Faults,
    wfaults: Faults,
) -> Remote {
    let got = Arc::new(Mutex::new(Vec::new()));
    let got2 = got.clone();
    tokio::spawn(async move {
        let mut rng = Rng::new(seed);
        let mut frng = Rng::new(seed ^ 0xabc);
        let mut wrng = Rng::new(seed ^ 0xdef);
        let (mut sent_out, mut sent_in) = (0usize, 0usize);
        // Cut `data` into random chunks and send them as events.
        async fn send(
            tx: &mpsc::Sender<SessionEvent>,
            data: Vec<u8>,
            rng: &mut Rng,
            cut: usize,
        ) -> bool {
            let mut i = 0;
            while i < data.len() {
                let n = (1 + rng.below(cut as u64) as usize).min(data.len() - i);
                if tx
                    .send(SessionEvent::Data(Bytes::copy_from_slice(&data[i..i + n])))
                    .await
                    .is_err()
                {
                    return false;
                }
                i += n;
            }
            true
        }
        if !prefix.is_empty() && !send(&tx, prefix, &mut rng, cut).await {
            return;
        }
        let mut suffix = Some(suffix);
        loop {
            let mut out = Vec::new();
            let mut ev = Vec::new();
            if peer.wants_pump() {
                peer.pump(&mut Io {
                    out: &mut out,
                    events: &mut ev,
                    now: Instant::now(),
                });
            }
            let o = apply_faults(&faults, &mut frng, &mut sent_out, std::mem::take(&mut out));
            if !o.is_empty() && !send(&tx, o, &mut rng, cut).await {
                return;
            }
            if peer.phase() != Phase::Running
                && let Some(s) = suffix.take()
                && !send(&tx, s, &mut rng, cut).await
            {
                return;
            }
            // Input that arrived meanwhile (a real remote reads while it writes).
            while let Ok(b) = wrx.try_recv() {
                got2.lock().unwrap().extend_from_slice(&b);
                let b = apply_faults(&wfaults, &mut wrng, &mut sent_in, b.to_vec());
                let mut o2 = Vec::new();
                peer.input(
                    &mut Io {
                        out: &mut o2,
                        events: &mut ev,
                        now: Instant::now(),
                    },
                    &b,
                );
                let o2 = apply_faults(&faults, &mut frng, &mut sent_out, o2);
                if !o2.is_empty() && !send(&tx, o2, &mut rng, cut).await {
                    return;
                }
            }
            // The peer may have finished on input it read just above (several writes were queued
            // when it looked): its prompt goes out now, not after the next write, which never comes.
            if suffix.is_some() && peer.phase() != Phase::Running {
                continue;
            }
            if peer.wants_pump() {
                tokio::task::yield_now().await;
                continue;
            }
            let dl = peer.deadline().filter(|_| peer.phase() == Phase::Running);
            let sleep = async {
                match dl {
                    Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                b = wrx.recv() => {
                    let Some(b) = b else { return };
                    got2.lock().unwrap().extend_from_slice(&b);
                    let b = apply_faults(&wfaults, &mut wrng, &mut sent_in, b.to_vec());
                    peer.input(&mut Io { out: &mut out, events: &mut ev, now: Instant::now() }, &b);
                }
                _ = sleep => peer.tick(&mut Io { out: &mut out, events: &mut ev, now: Instant::now() }),
            }
            let o = apply_faults(&faults, &mut frng, &mut sent_out, out);
            if !o.is_empty() && !send(&tx, o, &mut rng, cut).await {
                return;
            }
        }
    });
    Remote { got }
}

pub fn run_peer(
    peer: Box<dyn Machine>,
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    tx: mpsc::Sender<SessionEvent>,
    wrx: mpsc::UnboundedReceiver<Bytes>,
    seed: u64,
    cut: usize,
) -> Remote {
    run_peer_faulty(
        peer,
        prefix,
        suffix,
        tx,
        wrx,
        seed,
        cut,
        Faults::default(),
        Faults::default(),
    )
}

// ----- collecting events --------------------------------------------------------------------------------

#[derive(Default)]
pub struct Seen {
    pub text: Vec<u8>,
    pub tx_events: Vec<TransferEvent>,
    /// The id of each entry of `tx_events`.
    pub ids: Vec<TransferId>,
    pub ignored: Vec<ControlIgnored>,
    pub end: Option<SessionEnd>,
    /// "transfer" / "end" in arrival order.
    pub order: Vec<&'static str>,
}

impl Seen {
    /// The id of the last offer seen (the one to answer).
    pub fn offer_id(&self) -> TransferId {
        let i = self
            .tx_events
            .iter()
            .rposition(is_offer)
            .expect("no offer was seen");
        self.ids[i]
    }
}

/// Collect events until `stop` holds (checked after each event) or the timeout passes.
pub async fn collect(ib: &mut Inband, secs: u64, mut stop: impl FnMut(&Seen) -> bool) -> Seen {
    let mut s = Seen::default();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while !stop(&s) {
        match tokio::time::timeout_at(deadline, ib.events.recv()).await {
            Ok(Some(InbandEvent::Session(SessionEvent::Data(b)))) => s.text.extend_from_slice(&b),
            Ok(Some(InbandEvent::Session(SessionEvent::End(e)))) => {
                s.order.push("end");
                s.end = Some(e);
            }
            Ok(Some(InbandEvent::Transfer { id, event })) => {
                s.order.push("transfer");
                s.ids.push(id);
                s.tx_events.push(event);
            }
            Ok(Some(InbandEvent::ControlIgnored(i))) => s.ignored.push(i),
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    s
}

pub fn is_final(e: &TransferEvent) -> bool {
    matches!(
        e,
        TransferEvent::Finished { .. }
            | TransferEvent::Cancelled { .. }
            | TransferEvent::Failed(_)
            | TransferEvent::OfferExpired
    )
}

pub fn is_offer(e: &TransferEvent) -> bool {
    matches!(e, TransferEvent::Offered(_))
}

pub fn data(len: usize, seed: u64) -> Vec<u8> {
    Rng::new(seed).bytes(len)
}

pub fn sha256_hex(d: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(d);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_file(p: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

// ----- a session that damages what passes through it -----------------------------------------------------

/// Wraps a real session: bytes we write and bytes we read pass through [`Faults`].
pub struct Lossy {
    inner: Arc<dyn ByteSession>,
    faults: Faults,
    rng: Mutex<(Rng, usize)>,
}

impl ByteSession for Lossy {
    fn kind(&self) -> SessionKind {
        self.inner.kind()
    }
    fn state(&self) -> SessionState {
        self.inner.state()
    }
    fn try_write(&self, data: Bytes) -> bool {
        let d = self.damage(data);
        self.inner.try_write(d)
    }
    fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
        let d = self.damage(data);
        self.inner.write(d)
    }
    fn write_blocking(&self, data: Bytes) -> bool {
        let d = self.damage(data);
        self.inner.write_blocking(d)
    }
    fn resize(&self, c: u16, r: u16) -> io::Result<()> {
        self.inner.resize(c, r)
    }
    fn close(&self) {
        self.inner.close()
    }
    fn as_any(&self) -> &dyn Any {
        self.inner.as_any()
    }
}

impl Lossy {
    fn damage(&self, data: Bytes) -> Bytes {
        let mut g = self.rng.lock().unwrap();
        let (rng, sent) = &mut *g;
        Bytes::from(apply_faults(&self.faults, rng, sent, data.to_vec()))
    }
}

/// Put faults on both directions of a session. Reads go through a forwarding task.
pub fn lossy(
    session: Arc<dyn ByteSession>,
    mut rx: mpsc::Receiver<SessionEvent>,
    down: Faults,
    up: Faults,
    seed: u64,
) -> (Arc<dyn ByteSession>, mpsc::Receiver<SessionEvent>) {
    let (tx, out) = mpsc::channel(8);
    tokio::spawn(async move {
        let mut rng = Rng::new(seed);
        let mut sent = 0usize;
        while let Some(ev) = rx.recv().await {
            let ev = match ev {
                SessionEvent::Data(b) => {
                    let d = apply_faults(&down, &mut rng, &mut sent, b.to_vec());
                    if d.is_empty() {
                        continue;
                    }
                    SessionEvent::Data(Bytes::from(d))
                }
                other => other,
            };
            if tx.send(ev).await.is_err() {
                break;
            }
        }
    });
    (
        Arc::new(Lossy {
            inner: session,
            faults: up,
            rng: Mutex::new((Rng::new(seed ^ 0x77), 0)),
        }),
        out,
    )
}

// ----- the Docker fixture ---------------------------------------------------------------------------------

pub struct Fx {
    pub rt: String,
    pub container: String,
    pub ssh_port: u16,
}

/// True when `NEKOTERM_INBAND_TESTS=skip`.
pub fn skip_allowed() -> bool {
    std::env::var("NEKOTERM_INBAND_TESTS").is_ok_and(|v| v.eq_ignore_ascii_case("skip"))
}

/// Start (or reuse) the fixture. `NEKOTERM_INBAND_TESTS=skip` returns `None` before anything is
/// started or probed; any other failure to start panics (the test fails).
pub fn fixture() -> Option<&'static Fx> {
    static FX: OnceLock<Option<Fx>> = OnceLock::new();
    FX.get_or_init(|| {
        if skip_allowed() {
            eprintln!("SKIP (NEKOTERM_INBAND_TESTS=skip)");
            return None;
        }
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/inband-fixture.sh");
        let out = Command::new("bash").arg(&script).arg("start").output().unwrap_or_else(|e| panic!("cannot run inband-fixture.sh: {e}"));
        if !out.status.success() {
            panic!("the in-band fixture did not start: {}\n(needs docker or podman; set NEKOTERM_INBAND_TESTS=skip to skip these tests on purpose)", String::from_utf8_lossy(&out.stderr));
        }
        let env: HashMap<String, String> = String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))).collect();
        let get = |k: &str| env.get(k).cloned().unwrap_or_else(|| panic!("inband-fixture.sh printed no {k}"));
        Some(Fx { rt: get("INBAND_RUNTIME"), container: get("INBAND_CONTAINER"), ssh_port: get("INBAND_SSH_PORT").parse().unwrap_or(0) })
    })
    .as_ref()
}

#[macro_export]
macro_rules! ifx {
    () => {
        match inband_common::fixture() {
            Some(f) => f,
            None => {
                eprintln!("SKIPPED (NEKOTERM_INBAND_TESTS=skip): in-band fixture not used");
                return;
            }
        }
    };
}

impl Fx {
    /// Run a command in the container as the test user and return its stdout.
    pub fn exec(&self, cmd: &str) -> String {
        let out = Command::new(&self.rt)
            .args([
                "exec",
                "-u",
                "tester",
                "-w",
                "/home/tester/work",
                &self.container,
                "bash",
                "-c",
                cmd,
            ])
            .output();
        out.map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    }
}

/// A unique directory name per call.
pub fn unique(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{prefix}-{}-{}-{}",
        std::process::id(),
        t % 1_000_000_000,
        N.fetch_add(1, Ordering::Relaxed)
    )
}
