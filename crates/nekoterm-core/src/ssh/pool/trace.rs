//! Test-only trace of the pool's transitions, for trace validation against `specs/SshPool.tla`
//! (`specs/SshPoolTrace.tla`, `scripts/ci/pool-trace.sh`).
//!
//! Compiled only with the cargo feature `pool-trace`: never in a release build (nothing in the
//! workspace enables it; `scripts/ci/check-no-test-hooks.sh` guards that), but test builds with
//! `--all-features` compile it in, inert unless `NEKOTERM_POOL_TRACE` is set. With the variable
//! `NEKOTERM_POOL_TRACE` naming a file, every event below is appended to it as one JSON line:
//!
//! ```text
//! {"pool":"4242-1","seq":17,"ev":"hit","kid":2,"ep":0,"ix":5,"fl":0,"call":3,"eid":5,"leases":1}
//! ```
//!
//! - `pool`: process id and a counter, one per `SshConnectionPool`; `seq`: a counter taken under
//!   that pool's own lock, so the order of the lines of one pool is the order the transitions
//!   happened in. State-changing events are written inside the critical section that changes the
//!   state.
//! - `kid`: an opaque number per share key (0 for events that concern every key); `ep`, `ix`,
//!   `fl`: the pool epoch, the id of the key's index entry (0 for none) and whether the key has a
//!   flight in progress, after the event.
//! - `call`: an acquire call (or `register_if_epoch` call); `eid`: a pool entry id.
//!
//! Nothing secret is written: counters, booleans and fixed words only (no host names, no keys).

use super::{PoolState, SshShareKey};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

/// The `call` value of a call that is not traced (a key that grants forwarding is never pooled and
/// is outside the spec).
const SKIP: u64 = u64::MAX;

static POOLS: AtomicU64 = AtomicU64::new(0);
static CALLS: AtomicU64 = AtomicU64::new(0);

static SINK: LazyLock<Option<Mutex<std::fs::File>>> = LazyLock::new(|| {
    let path = std::env::var_os("NEKOTERM_POOL_TRACE")?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
        .map(Mutex::new)
});

/// Per-pool trace state, inside `PoolState` (so it is under the pool lock).
pub(super) struct TraceState {
    pool: String,
    seq: u64,
    keys: HashMap<SshShareKey, u64>,
}

impl Default for TraceState {
    fn default() -> Self {
        Self {
            pool: format!(
                "{}-{}",
                std::process::id(),
                POOLS.fetch_add(1, Ordering::Relaxed) + 1
            ),
            seq: 0,
            keys: HashMap::new(),
        }
    }
}

/// One acquire (or register) call; `TCall(0)` is "no call", `TCall(SKIP)` an untraced one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TCall(pub(super) u64);

impl TCall {
    pub(super) const NONE: TCall = TCall(0);
    pub(super) fn id(self) -> u64 {
        self.0
    }
}

pub(super) enum Val {
    U(u64),
    B(bool),
    S(&'static str),
}

impl From<u64> for Val {
    fn from(v: u64) -> Self {
        Val::U(v)
    }
}
impl From<usize> for Val {
    fn from(v: usize) -> Self {
        Val::U(v as u64)
    }
}
impl From<bool> for Val {
    fn from(v: bool) -> Self {
        Val::B(v)
    }
}
impl From<&'static str> for Val {
    fn from(v: &'static str) -> Self {
        Val::S(v)
    }
}

/// Append one event. `key` ties it to a share key (its state is the `ix`/`fl` snapshot).
pub(super) fn emit(st: &mut PoolState, key: Option<&SshShareKey>, ev: &str, f: &[(&str, Val)]) {
    let Some(sink) = SINK.as_ref() else {
        return;
    };
    if f.iter()
        .any(|(k, v)| *k == "call" && matches!(v, Val::U(u) if *u == SKIP))
    {
        return;
    }
    st.trace.seq += 1;
    let mut line = format!(
        "{{\"pool\":\"{}\",\"seq\":{},\"ev\":\"{ev}\"",
        st.trace.pool, st.trace.seq
    );
    let _ = write!(line, ",\"ep\":{}", st.epoch);
    match key {
        Some(key) => {
            let next = st.trace.keys.len() as u64 + 1;
            let kid = *st.trace.keys.entry(key.clone()).or_insert(next);
            let ix = st.entries.get(key).map_or(0, |e| e.id);
            let _ = write!(
                line,
                ",\"kid\":{kid},\"ix\":{ix},\"fl\":{}",
                u8::from(st.in_flight.contains_key(key))
            );
        }
        None => line.push_str(",\"kid\":0"),
    }
    for (k, v) in f {
        match v {
            Val::U(u) => {
                let _ = write!(line, ",\"{k}\":{u}");
            }
            Val::B(b) => {
                let _ = write!(line, ",\"{k}\":{b}");
            }
            Val::S(s) => {
                let _ = write!(line, ",\"{k}\":\"{s}\"");
            }
        }
    }
    line.push_str("}\n");
    let mut file = sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = file.write_all(line.as_bytes());
}

/// The phase of a pool record as a word, `"None"` without a record.
pub(super) fn phase(st: &PoolState, id: u64) -> &'static str {
    use super::EntryPhase::{Active, Disconnected, Draining};
    match st.records.get(&id).map(|r| r.phase) {
        Some(Active) => "Active",
        Some(Draining) => "Draining",
        Some(Disconnected) => "Disconnected",
        None => "None",
    }
}

/// Start of an acquire: reads the epoch and logs `begin` under one lock hold.
pub(super) fn begin(st: &mut PoolState, key: &SshShareKey) -> (u64, TCall) {
    let epoch = st.epoch;
    if key.grants_forwarding() {
        return (epoch, TCall(SKIP));
    }
    let call = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    emit(st, Some(key), "begin", &[("call", Val::U(call))]);
    (epoch, TCall(call))
}

/// Logs `finish` when an acquire (or register) call ends, however it ends (also when its future
/// is dropped).
pub(super) struct CallEnd {
    pub(super) core: std::sync::Arc<super::PoolCore>,
    pub(super) key: SshShareKey,
    pub(super) call: TCall,
}

impl Drop for CallEnd {
    fn drop(&mut self) {
        let mut st = super::lock(&self.core.state);
        emit(
            &mut st,
            Some(&self.key),
            "finish",
            &[("call", Val::U(self.call.0))],
        );
    }
}

/// Allocate a call id for `register_if_epoch`.
pub(super) fn new_call() -> TCall {
    TCall(CALLS.fetch_add(1, Ordering::Relaxed) + 1)
}
