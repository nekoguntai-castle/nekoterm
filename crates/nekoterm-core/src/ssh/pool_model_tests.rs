//! Randomized model-based test of the shared connection pool.
//!
//! Mirrors the actions of `specs/SshPool.tla` (one share key) against the real pool and a real
//! in-process SSH server, and checks the spec's invariants through the public API after every
//! operation. A failure panics with the sequence number and the full operation trace. Replay a
//! single sequence with `NEKOTERM_POOL_MODEL_SEED=<sequence>`; raise the number of sequences with
//! `NEKOTERM_POOL_MODEL_CASES=<n>` (default 48).

use super::*;
use std::future::Future;
use std::pin::Pin;
use std::time::Instant;
use tokio::sync::oneshot;

const OPS_PER_SEQUENCE: usize = 25;
const MAX_HELD: usize = 10;
const SETTLE: Duration = Duration::from_secs(2);

/// xorshift64*: small, deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn for_sequence(index: u64) -> Self {
        let mut r = Rng(index.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..4 {
            r.next();
        }
        r
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 11) % n as u64) as usize
    }
}

enum Gate {
    Go,
    Fail(SshError),
}

type Acq<'a> = Pin<Box<dyn Future<Output = Result<AcquiredSsh, SshError>> + 'a>>;

struct Held {
    lease: SharedSshLease,
    conn: usize,
}

struct Run {
    seq: u64,
    trace: Vec<String>,
    rng: Rng,
    pool: SshConnectionPool,
    key: SshShareKey,
    opts: ConnectOptions,
    prompter: Arc<AcceptHostAndPassword>,
    srv: MiniSshServer,
    held: Vec<Held>,
    /// Every connection that was ever pooled; holding the `Arc` does not touch the pool's counts.
    conns: Vec<Arc<SshConnection>>,
    /// Closed on purpose by the test (lost, closed from outside, `close_all`): may be closed
    /// while leased.
    killed: Vec<bool>,
    /// The model of the key index: which connection is the index entry, if any.
    active: Option<usize>,
}

impl Run {
    fn fail(&self, what: &str) -> ! {
        panic!(
            "pool model: {what}\nsequence (NEKOTERM_POOL_MODEL_SEED) = {}\ntrace:\n  {}",
            self.seq,
            self.trace.join("\n  ")
        );
    }

    fn register(&mut self, conn: &Arc<SshConnection>) -> usize {
        if let Some(i) = self.conns.iter().position(|c| Arc::ptr_eq(c, conn)) {
            return i;
        }
        self.conns.push(conn.clone());
        self.killed.push(false);
        self.conns.len() - 1
    }

    fn index_of(&self, conn: &Arc<SshConnection>) -> Option<usize> {
        self.conns.iter().position(|c| Arc::ptr_eq(c, conn))
    }

    /// The index entry the model says a new acquire would reuse.
    fn open_active(&self) -> Option<usize> {
        self.active.filter(|&i| !self.killed[i])
    }

    fn connect_fn(
        &self,
        gate: Option<oneshot::Receiver<Gate>>,
    ) -> impl FnOnce() -> BoxFuture<'static, Result<SshConnection, SshError>> + Send + 'static {
        let opts = self.opts.clone();
        let prompter = self.prompter.clone();
        move || {
            Box::pin(async move {
                if let Some(rx) = gate
                    && let Ok(Gate::Fail(e)) = rx.await
                {
                    return Err(e);
                }
                SshConnection::connect(&opts, prompter).await
            })
        }
    }

    fn keep(&mut self, lease: SharedSshLease) -> usize {
        if !lease.is_pooled() {
            self.fail("a lease that should be pooled is unpooled");
        }
        let conn = lease.conn().clone();
        let idx = self.register(&conn);
        self.held.push(Held { lease, conn: idx });
        idx
    }

    fn held_on(&self, conn: usize) -> usize {
        self.held.iter().filter(|h| h.conn == conn).count()
    }

    // ---- operations -------------------------------------------------------------------

    async fn op_acquire(&mut self) {
        let expect_reuse = self.open_active();
        self.trace.push(format!(
            "acquire (model: {})",
            match expect_reuse {
                Some(i) => format!("reuse conn {i}"),
                None => "connect".into(),
            }
        ));
        let pool = self.pool.clone();
        let res = tokio::time::timeout(
            Duration::from_secs(15),
            pool.acquire_or_connect(self.key.clone(), self.connect_fn(None)),
        )
        .await;
        let acq = match res {
            Ok(Ok(a)) => a,
            Ok(Err(e)) => self.fail(&format!("sequential acquire failed: {e}")),
            Err(_) => self.fail("sequential acquire timed out"),
        };
        let known_before = self.conns.len();
        let idx = self.keep(acq.lease);
        match (expect_reuse, acq.status) {
            (Some(i), AcquireStatus::Reused) if i == idx => {}
            (None, AcquireStatus::Connected) if idx >= known_before => {
                self.active = Some(idx);
            }
            (m, s) => self.fail(&format!(
                "Reuse matches the model: model {m:?}, got {s:?} on conn {idx}"
            )),
        }
    }

    async fn op_pair(&mut self) {
        let kind = self.rng.below(5);
        let had_active = self.open_active();
        let pool = self.pool.clone();
        let (ga_tx, ga_rx) = oneshot::channel();
        let (gb_tx, gb_rx) = oneshot::channel();
        let mut a: Option<Acq<'_>> = Some(Box::pin(
            pool.acquire_or_connect(self.key.clone(), self.connect_fn(Some(ga_rx))),
        ));
        let mut b: Option<Acq<'_>> = Some(Box::pin(
            pool.acquire_or_connect(self.key.clone(), self.connect_fn(Some(gb_rx))),
        ));
        // The follower's own connect (if it ever runs) goes straight through.
        let _ = gb_tx.send(Gate::Go);

        let mut ra = None;
        let mut rb = None;
        if let std::task::Poll::Ready(r) = futures_util::poll!(a.as_mut().expect("a")) {
            ra = Some(r);
            a = None;
        }
        if let std::task::Poll::Ready(r) = futures_util::poll!(b.as_mut().expect("b")) {
            rb = Some(r);
            b = None;
        }

        if had_active.is_some() {
            self.trace.push(format!(
                "pair (index entry open: both reuse) kind {kind} ignored"
            ));
            if a.is_some() || b.is_some() || pool.in_flight_len() != 0 {
                self.fail("pair on an open index entry did not finish at once");
            }
        } else {
            if a.is_none() || b.is_none() || pool.in_flight_len() != 1 {
                self.fail("pair: expected leader and follower pending on one in-flight connect");
            }
            let name = [
                "leader ok",
                "leader error",
                "leader cancelled",
                "leader dropped",
                "detach_all then release",
            ][kind];
            self.trace.push(format!("pair: {name}"));
            match kind {
                0 => {
                    let _ = ga_tx.send(Gate::Go);
                }
                1 => {
                    let _ = ga_tx.send(Gate::Fail(SshError::ConnectionLost("model".into())));
                }
                2 => {
                    let _ = ga_tx.send(Gate::Fail(SshError::Cancelled));
                }
                3 => {
                    a = None;
                    drop(ga_tx);
                }
                _ => {
                    pool.detach_all();
                    self.active = None;
                    let _ = ga_tx.send(Gate::Go);
                }
            }
        }

        let driven = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(
                async {
                    match a {
                        Some(f) => Some(f.await),
                        None => None,
                    }
                },
                async {
                    match b {
                        Some(f) => Some(f.await),
                        None => None,
                    }
                }
            )
        })
        .await;
        let (da, db) = match driven {
            Ok(x) => x,
            Err(_) => self.fail("pair did not finish within 20 s"),
        };
        let ra = ra.or(da);
        let rb = rb.or(db);

        if let Some(i) = had_active {
            let (Some(Ok(x)), Some(Ok(y))) = (ra, rb) else {
                self.fail("pair on an open entry: an acquire failed");
            };
            for acq in [x, y] {
                if acq.status != AcquireStatus::Reused {
                    self.fail("Reuse matches the model: pair on open entry was not Reused");
                }
                if self.keep(acq.lease) != i {
                    self.fail("pair reused a different connection than the model's");
                }
            }
            return;
        }
        let known_before = self.conns.len();
        match kind {
            0 => {
                let (Some(Ok(x)), Some(Ok(y))) = (ra, rb) else {
                    self.fail("pair ok: an acquire failed");
                };
                if x.status != AcquireStatus::Connected || y.status != AcquireStatus::Reused {
                    self.fail("pair ok: expected Connected + Reused");
                }
                let i = self.keep(x.lease);
                let j = self.keep(y.lease);
                if i != j || i < known_before {
                    self.fail("pair ok: follower did not share the leader's new connection");
                }
                self.active = Some(i);
            }
            1 => {
                if !matches!(ra, Some(Err(SshError::ConnectionLost(_))))
                    || !matches!(rb, Some(Err(SshError::ConnectionLost(_))))
                {
                    self.fail("pair error: leader and follower should both get the leader's error");
                }
            }
            2 | 3 => {
                match (kind, &ra) {
                    (2, Some(Err(SshError::Cancelled))) | (3, None) => {}
                    _ => self.fail("pair cancel: unexpected leader result"),
                }
                let Some(Ok(y)) = rb else {
                    self.fail("pair cancel: the follower did not take over as leader");
                };
                if y.status != AcquireStatus::Connected {
                    self.fail("pair cancel: follower should have connected itself");
                }
                let j = self.keep(y.lease);
                if j < known_before {
                    self.fail("pair cancel: follower did not open a new connection");
                }
                self.active = Some(j);
            }
            _ => {
                let (Some(Ok(x)), Some(Ok(y))) = (ra, rb) else {
                    self.fail("pair detach_all: an acquire failed");
                };
                for acq in [x, y] {
                    if acq.lease.is_pooled() || acq.status != AcquireStatus::Connected {
                        self.fail("pair detach_all: expected unpooled, Connected leases");
                    }
                }
            }
        }
    }

    fn op_clone(&mut self) {
        let i = self.rng.below(self.held.len());
        self.trace
            .push(format!("clone lease #{i} (conn {})", self.held[i].conn));
        let lease = self.held[i].lease.clone();
        let conn = self.held[i].conn;
        self.held.push(Held { lease, conn });
    }

    fn op_drop(&mut self) {
        let i = self.rng.below(self.held.len());
        let conn = self.held[i].conn;
        self.trace.push(format!("drop lease #{i} (conn {conn})"));
        let h = self.held.swap_remove(i);
        drop(h);
        if self.held_on(conn) == 0 && self.active == Some(conn) {
            self.active = None;
        }
    }

    fn op_detach_lease(&mut self) {
        let i = self.rng.below(self.held.len());
        let conn = self.held[i].conn;
        self.trace.push(format!("detach_lease #{i} (conn {conn})"));
        let was_index = self.active == Some(conn);
        let got = self.pool.detach_lease(&self.held[i].lease);
        if got != was_index {
            self.fail(&format!(
                "detach_lease returned {got}, model says index entry = {was_index}"
            ));
        }
        if was_index {
            self.active = None;
        }
    }

    fn op_evict(&mut self) {
        self.trace.push("evict".into());
        let got = self.pool.evict(&self.key);
        if got != self.active.is_some() {
            self.fail(&format!(
                "evict returned {got}, model says index entry = {:?}",
                self.active
            ));
        }
        self.active = None;
    }

    fn op_detach_all(&mut self) {
        self.trace.push("detach_all".into());
        self.pool.detach_all();
        self.active = None;
    }

    fn op_close_all(&mut self) {
        self.trace.push("close_all_in_background".into());
        self.pool.close_all_in_background();
        self.active = None;
        self.killed.fill(true);
    }

    /// The network drops every transport of the server; the loss watchers must see it.
    fn op_lose_all(&mut self) {
        self.trace
            .push("lose all transports (server drops clients)".into());
        self.srv.drop_all_clients();
        self.active = None;
        self.killed.fill(true);
    }

    /// One held connection is closed from outside the pool (no loss is signalled for a local
    /// close, so the index entry stays until the next lookup finds it closed).
    async fn op_local_close(&mut self) {
        let i = self.rng.below(self.held.len());
        let conn = self.held[i].conn;
        self.trace
            .push(format!("local disconnect of conn {conn} (lease #{i})"));
        self.held[i].lease.conn().disconnect().await;
        self.killed[conn] = true;
        let c = self.conns[conn].clone();
        let t = Instant::now();
        while !c.is_closed() && t.elapsed() < SETTLE {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Whether the handler reports a loss for a local close decides if the watcher evicts it.
        let t = Instant::now();
        while c.loss().is_none() && t.elapsed() < Duration::from_millis(150) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.trace.push(format!(
            "  (loss signalled for local close: {})",
            c.loss().is_some()
        ));
        if c.loss().is_some() && self.active == Some(conn) {
            self.active = None;
        }
    }

    // ---- checks -----------------------------------------------------------------------

    fn check(&mut self) -> Result<(), String> {
        for (n, h) in self.held.iter().enumerate() {
            let want = self.held_on(h.conn);
            let got = h.lease.lease_count();
            if got != want {
                return Err(format!(
                    "LeaseCountIsExact: lease #{n} on conn {} reports {got}, {want} held{}",
                    h.conn,
                    if got == 0 {
                        " (LeaseHasRecord violated: no record)"
                    } else {
                        ""
                    }
                ));
            }
            if !self.killed[h.conn] && self.conns[h.conn].is_closed() {
                return Err(format!(
                    "NoPoliteDisconnectWhileLeased: conn {} is closed while {want} lease(s) are held",
                    h.conn
                ));
            }
        }
        // `get` before the index checks: it evicts a closed index entry (also one whose loss the
        // watcher has not seen yet), and the model follows it.
        match (self.pool.get(&self.key), self.open_active()) {
            (Some(l), Some(i)) => {
                let same = self.index_of(l.conn()) == Some(i);
                let closed = l.conn().is_closed();
                drop(l);
                if closed {
                    return Err("Index: get() returned a closed connection".into());
                }
                if !same {
                    return Err(format!("Index: get() returned another connection than {i}"));
                }
            }
            (None, None) => {
                if self.active.is_some() {
                    // A closed index entry was found and dropped by `get`.
                    self.active = None;
                }
            }
            (Some(l), None) => {
                let c = l.conn().is_closed();
                drop(l);
                return Err(format!(
                    "Index: get() returned a lease (closed = {c}), model has no open index entry"
                ));
            }
            (None, Some(i)) => {
                return Err(format!("Index: get() found nothing, model says conn {i}"));
            }
        }
        let len = self.pool.len();
        if len > 1 {
            return Err(format!("Index: pool.len() = {len}"));
        }
        if len != usize::from(self.active.is_some()) {
            return Err(format!(
                "Index: pool.len() = {len}, model index entry = {:?}",
                self.active
            ));
        }
        let total = self.pool.total_leases();
        if total != self.held.len() {
            return Err(format!(
                "total_leases() = {total}, {} pooled leases held",
                self.held.len()
            ));
        }
        for (i, c) in self.conns.iter().enumerate() {
            if self.held_on(i) == 0 && !c.is_closed() {
                return Err(format!("NoLeak: conn {i} has no lease and is still open"));
            }
        }
        if self.pool.in_flight_len() != 0 {
            return Err("in_flight_len() != 0 between operations".into());
        }
        Ok(())
    }

    async fn settle(&mut self) {
        let start = Instant::now();
        loop {
            match self.check() {
                Ok(()) => return,
                Err(m) if start.elapsed() >= SETTLE => self.fail(&m),
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    }

    fn tally(&self, counts: &mut std::collections::BTreeMap<String, u64>) {
        for t in &self.trace {
            let t = t.trim_start();
            if t.starts_with("--") || t.starts_with("end") {
                continue;
            }
            let key: String = if t.starts_with("(loss") {
                t.to_string()
            } else {
                t.chars().take_while(|c| *c != '(' && *c != '#').collect()
            };
            *counts.entry(key.trim().to_string()).or_default() += 1;
        }
    }

    async fn finish(&mut self) {
        self.trace.push("end: drop everything".into());
        self.held.clear();
        self.active = None;
        let start = Instant::now();
        loop {
            let open: Vec<usize> = (0..self.conns.len())
                .filter(|&i| !self.conns[i].is_closed())
                .collect();
            let ok = open.is_empty()
                && self.pool.total_leases() == 0
                && self.pool.is_empty()
                && self.pool.in_flight_len() == 0;
            if ok {
                return;
            }
            if start.elapsed() >= SETTLE {
                self.fail(&format!(
                    "end of sequence: open conns {open:?}, total_leases {}, len {}, in_flight {}",
                    self.pool.total_leases(),
                    self.pool.len(),
                    self.pool.in_flight_len()
                ));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

async fn run_sequence(seq: u64, dir: &Path, counts: &mut std::collections::BTreeMap<String, u64>) {
    let srv = spawn_mini_server(false, None).await;
    let opts = server_opts(&srv, dir);
    let auth = AuthMaterial::new().with_hop_password(0, b"good");
    let key = SshShareKey::from_options(&opts, &auth).expect("share key");
    let prompter = Arc::new(AcceptHostAndPassword {
        expected_fp: srv.host_fp.clone(),
        password: "good",
        prompts: Arc::new(AtomicU32::new(0)),
    });
    let mut run = Run {
        seq,
        trace: Vec::new(),
        rng: Rng::for_sequence(seq),
        pool: SshConnectionPool::new(),
        key,
        opts,
        prompter,
        srv,
        held: Vec::new(),
        conns: Vec::new(),
        killed: Vec::new(),
        active: None,
    };
    for step in 0..OPS_PER_SEQUENCE {
        let roll = run.rng.below(100);
        let have = !run.held.is_empty();
        let room = run.held.len() < MAX_HELD;
        run.trace.push(format!("-- op {step}"));
        match roll {
            0..=19 if room => run.op_acquire().await,
            20..=33 if room => run.op_pair().await,
            34..=47 if have && room => run.op_clone(),
            48..=65 if have => run.op_drop(),
            66..=71 if have => run.op_detach_lease(),
            72..=76 => run.op_evict(),
            77..=80 => run.op_detach_all(),
            81..=82 => run.op_close_all(),
            83..=85 => run.op_lose_all(),
            86..=89 if have => run.op_local_close().await,
            _ if room => run.op_acquire().await,
            _ => run.op_drop(),
        }
        run.settle().await;
    }
    run.finish().await;
    run.tally(counts);
}

#[tokio::test]
async fn pool_matches_the_spec_model_on_random_sequences() {
    let cases: u64 = std::env::var("NEKOTERM_POOL_MODEL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(48);
    let only: Option<u64> = std::env::var("NEKOTERM_POOL_MODEL_SEED")
        .ok()
        .and_then(|v| v.parse().ok());
    let dir = tempfile::tempdir().expect("tempdir");
    let range = match only {
        Some(s) => s..s + 1,
        None => 0..cases,
    };
    let started = Instant::now();
    let mut n = 0u64;
    let mut counts = std::collections::BTreeMap::new();
    for seq in range {
        run_sequence(seq, dir.path(), &mut counts).await;
        n += 1;
    }
    eprintln!(
        "pool model: {n} sequences x {OPS_PER_SEQUENCE} ops in {:?}",
        started.elapsed()
    );
    eprintln!("pool model: operation counts {counts:?}");
}
