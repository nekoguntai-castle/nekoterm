//! The Windows lifecycle engine against a fake console and a fake process.

use super::*;
use std::sync::Weak;
use std::sync::atomic::{AtomicUsize, Ordering};

const TIMING: Timing = Timing {
    exit_quiet: Duration::from_millis(150),
    exit_max: Duration::from_millis(800),
    close_grace: Duration::from_millis(150),
    kill_wait: Duration::from_millis(400),
    poll: Duration::from_millis(5),
};

enum Item {
    Data(Vec<u8>),
    Zero,
    Err(String),
}

/// What closing the fake console does.
#[derive(Clone)]
enum CloseMode {
    /// Returns at once, after emitting the frames and then EOF (a console flushing on close).
    Flush(Vec<&'static [u8]>),
    /// Blocks until the gate opens, then flushes the frames and ends the output.
    Gate(Vec<&'static [u8]>),
    /// Blocks until the gate opens and then does nothing (never produces EOF).
    Hang,
}

#[derive(Default)]
struct Queue {
    items: VecDeque<Item>,
    eof: bool,
}

struct Fake {
    q: Mutex<Queue>,
    qcv: Condvar,
    exit: Mutex<Option<u32>>,
    excv: Condvar,
    mode: Mutex<CloseMode>,
    gate: Mutex<bool>,
    gcv: Condvar,
    exit_on_close: Mutex<Option<u32>>,
    probe: Mutex<Option<Box<dyn Fn() -> State + Send>>>,
    log: Mutex<Vec<String>>,
    closes: AtomicUsize,
    terminated: AtomicUsize,
    reads: AtomicUsize,
    input: Mutex<Vec<u8>>,
    resized: Mutex<Vec<(u16, u16)>>,
}

impl Fake {
    fn new(mode: CloseMode) -> Arc<Fake> {
        Arc::new(Fake {
            q: Mutex::new(Queue::default()),
            qcv: Condvar::new(),
            exit: Mutex::new(None),
            excv: Condvar::new(),
            mode: Mutex::new(mode),
            gate: Mutex::new(false),
            gcv: Condvar::new(),
            exit_on_close: Mutex::new(None),
            probe: Mutex::new(None),
            log: Mutex::new(Vec::new()),
            closes: AtomicUsize::new(0),
            terminated: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            input: Mutex::new(Vec::new()),
            resized: Mutex::new(Vec::new()),
        })
    }
    fn feed(&self, b: &[u8]) {
        lock(&self.q).items.push_back(Item::Data(b.to_vec()));
        self.qcv.notify_all();
    }
    fn feed_item(&self, i: Item) {
        lock(&self.q).items.push_back(i);
        self.qcv.notify_all();
    }
    fn end_output(&self) {
        lock(&self.q).eof = true;
        self.qcv.notify_all();
    }
    fn set_exit(&self, code: u32) {
        let mut g = lock(&self.exit);
        if g.is_none() {
            *g = Some(code);
        }
        drop(g);
        self.excv.notify_all();
    }
    fn open_gate(&self) {
        *lock(&self.gate) = true;
        self.gcv.notify_all();
    }
    fn read(&self, buf: &mut BytesMut) -> ReadStep {
        let mut g = lock(&self.q);
        loop {
            self.reads.fetch_add(1, Ordering::SeqCst);
            match g.items.pop_front() {
                Some(Item::Data(d)) => {
                    buf.extend_from_slice(&d);
                    return ReadStep::Data;
                }
                Some(Item::Zero) => return ReadStep::Zero,
                Some(Item::Err(e)) => return ReadStep::Err(e),
                None if g.eof => return ReadStep::Eof,
                None => {
                    g = self
                        .qcv
                        .wait(g)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                }
            }
        }
    }
}

struct FakeOs(Arc<Fake>);

impl Os for FakeOs {
    type Pcon = FakePcon;
    fn resize(&self, _p: &FakePcon, cols: u16, rows: u16) -> Result<(), String> {
        lock(&self.0.resized).push((cols, rows));
        Ok(())
    }
    fn terminate_job(&self) {
        self.0.terminated.fetch_add(1, Ordering::SeqCst);
        self.0.set_exit(1);
    }
    fn wait_exit(&self) -> Result<u32, String> {
        let mut g = lock(&self.0.exit);
        loop {
            if let Some(c) = *g {
                return Ok(c);
            }
            g = self
                .0
                .excv
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
    fn poll_exit(&self) -> Option<Option<u32>> {
        (*lock(&self.0.exit)).map(Some)
    }
}

struct FakePcon(Arc<Fake>);

impl Drop for FakePcon {
    fn drop(&mut self) {
        let f = &self.0;
        let st = lock(&f.probe).as_ref().map(|p| p());
        lock(&f.log).push(format!("close state={st:?}"));
        f.closes.fetch_add(1, Ordering::SeqCst);
        let mode = lock(&f.mode).clone();
        let wait_gate = || {
            let mut g = lock(&f.gate);
            while !*g {
                g = f
                    .gcv
                    .wait(g)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let flush = |frames: Vec<&'static [u8]>| {
            for fr in frames {
                f.feed(fr);
            }
            f.end_output();
        };
        match mode {
            CloseMode::Flush(frames) => flush(frames),
            CloseMode::Gate(frames) => {
                wait_gate();
                flush(frames);
            }
            CloseMode::Hang => wait_gate(),
        }
        if let Some(c) = *lock(&f.exit_on_close) {
            f.set_exit(c);
        }
    }
}

struct Rig {
    engine: Engine<FakeOs>,
    rx: mpsc::Receiver<Event>,
    fake: Arc<Fake>,
}

fn start_fake(
    fake: &Arc<Fake>,
    spawn: Spawner<'_>,
) -> Result<(Engine<FakeOs>, mpsc::Receiver<Event>), String> {
    let (fr, fw) = (fake.clone(), fake.clone());
    let r = start(
        "test",
        FakeOs(fake.clone()),
        4242,
        FakePcon(fake.clone()),
        move |b| fr.read(b),
        move |d| {
            lock(&fw.input).extend_from_slice(d);
            Ok(d.len())
        },
        TIMING,
        spawn,
    );
    if let Ok((e, _)) = &r {
        let w: Weak<Core<FakeOs>> = Arc::downgrade(&e.core);
        *lock(&fake.probe) = Some(Box::new(move || {
            w.upgrade()
                .map_or(State::Failed("gone".into()), |c| c.state())
        }));
    }
    r
}

fn rig(mode: CloseMode) -> Rig {
    let fake = Fake::new(mode);
    let (engine, rx) = start_fake(&fake, &os_thread).expect("start");
    Rig { engine, rx, fake }
}

/// Everything until the final event: (data bytes, final state, all frames).
fn finish(rx: &mut mpsc::Receiver<Event>, within: Duration) -> (Vec<Vec<u8>>, Option<State>) {
    let end = Instant::now() + within;
    let mut frames = Vec::new();
    while Instant::now() < end {
        match rx.try_recv() {
            Ok(Event::Data(b)) => frames.push(b.to_vec()),
            Ok(Event::Exit(s)) => return (frames, Some(s)),
            Err(_) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    (frames, None)
}

fn all(frames: &[Vec<u8>]) -> Vec<u8> {
    frames.concat()
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("timed out waiting for {what}");
}

const LONG: Duration = Duration::from_secs(5);

#[test]
fn a_program_silent_before_exit_still_gets_its_final_frame() {
    // W1: it was quiet for longer than EXIT_QUIET before it exited, and the console only
    // produces its last frame when it is closed.
    let mut r = rig(CloseMode::Flush(vec![b"bye"]));
    r.fake.feed(b"hello");
    std::thread::sleep(TIMING.exit_quiet * 2);
    r.fake.set_exit(0);
    let (frames, end) = finish(&mut r.rx, LONG);
    assert_eq!(all(&frames), b"hellobye");
    assert_eq!(end, Some(State::Exited(0)));
    assert_eq!(r.fake.closes.load(Ordering::SeqCst), 1);
    // IS1/W1: the exit was recorded before the console was closed, and nothing was discarded.
    assert_eq!(
        *lock(&r.fake.log),
        vec!["close state=Some(Exited(0))".to_string()]
    );
}

#[test]
fn the_final_event_is_last_and_comes_once() {
    let mut r = rig(CloseMode::Flush(vec![b"1", b"2"]));
    r.fake.set_exit(3);
    let (_, end) = finish(&mut r.rx, LONG);
    assert_eq!(end, Some(State::Exited(3)));
    std::thread::sleep(Duration::from_millis(50));
    assert!(r.rx.try_recv().is_err(), "nothing follows the final event");
}

#[test]
fn ntstatus_exit_codes_are_terminated() {
    let mut r = rig(CloseMode::Flush(vec![]));
    r.fake.set_exit(0xC000_013A);
    assert_eq!(
        finish(&mut r.rx, LONG).1,
        Some(State::Terminated(0xC000_013A))
    );
}

#[test]
fn kill_during_the_exit_drain_keeps_the_real_exit_code() {
    // IS1: the state is Exited(7) while the console is still closing; kill() must not make it Closed.
    let mut r = rig(CloseMode::Gate(vec![b"tail"]));
    r.fake.set_exit(7);
    until("exit recorded", || r.engine.state() == State::Exited(7));
    r.engine.kill();
    r.engine.kill_hard();
    assert_eq!(r.engine.state(), State::Exited(7));
    assert!(
        r.engine.resize(80, 24).is_err(),
        "resize agrees with state()"
    );
    assert!(lock(&r.fake.resized).is_empty());
    r.fake.open_gate();
    let (frames, end) = finish(&mut r.rx, LONG);
    assert_eq!(all(&frames), b"tail", "the drain continued after the kill");
    assert_eq!(end, Some(State::Exited(7)));
}

#[test]
fn kill_while_running_is_closed_and_discards_output() {
    let mut r = rig(CloseMode::Flush(vec![b"late"]));
    *lock(&r.fake.exit_on_close) = Some(0);
    r.engine.kill();
    assert!(matches!(r.engine.state(), State::Closing | State::Closed));
    let (frames, end) = finish(&mut r.rx, LONG);
    assert!(
        frames.is_empty(),
        "output after a close request is dropped: {frames:?}"
    );
    assert_eq!(end, Some(State::Closed));
    assert_eq!(r.fake.closes.load(Ordering::SeqCst), 1);
    assert_eq!(
        r.fake.terminated.load(Ordering::SeqCst),
        0,
        "a child that exits is not terminated"
    );
}

#[test]
fn a_console_that_never_closes_cannot_stop_the_final_event() {
    let mut r = rig(CloseMode::Hang);
    let t0 = Instant::now();
    r.engine.kill();
    let (_, end) = finish(&mut r.rx, LONG);
    assert_eq!(end, Some(State::Closed));
    assert!(t0.elapsed() >= TIMING.close_grace);
    assert_eq!(r.fake.terminated.load(Ordering::SeqCst), 1);
    r.fake.open_gate();
}

#[test]
fn kill_hard_terminates_at_once() {
    let mut r = rig(CloseMode::Flush(vec![]));
    r.engine.kill_hard();
    let (_, end) = finish(&mut r.rx, LONG);
    assert_eq!(end, Some(State::Closed));
    assert!(r.fake.terminated.load(Ordering::SeqCst) >= 1);
}

#[test]
fn a_reader_error_keeps_draining_until_eof_and_fails_the_session() {
    // W8: after the error the reader still consumes (and discards) output until the pipe ends.
    let mut r = rig(CloseMode::Flush(vec![b"after-close"]));
    *lock(&r.fake.exit_on_close) = Some(0);
    r.fake.feed_item(Item::Err("boom".into()));
    for _ in 0..5 {
        r.fake.feed(b"discarded");
    }
    let (frames, end) = finish(&mut r.rx, LONG);
    assert!(frames.is_empty(), "{frames:?}");
    match end {
        Some(State::Failed(m)) => assert!(m.contains("boom"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Every queued chunk and the close-time frame were read: 1 error + 5 data + 1 data + EOF.
    until("reader reached EOF", || {
        r.fake.reads.load(Ordering::SeqCst) >= 8
    });
}

#[test]
fn a_zero_byte_read_is_not_the_end_of_the_output() {
    // W3
    let mut r = rig(CloseMode::Flush(vec![]));
    r.fake.feed_item(Item::Zero);
    r.fake.feed(b"x");
    r.fake.feed_item(Item::Zero);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(r.engine.state(), State::Running);
    r.fake.set_exit(0);
    let (frames, end) = finish(&mut r.rx, LONG);
    assert_eq!(all(&frames), b"x");
    assert_eq!(end, Some(State::Exited(0)));
}

#[test]
fn eof_with_a_live_process_waits_for_the_exit_then_finishes_at_once() {
    let mut r = rig(CloseMode::Flush(vec![]));
    r.fake.feed(b"data");
    r.fake.end_output();
    std::thread::sleep(TIMING.exit_quiet * 2);
    assert_eq!(r.engine.state(), State::Running);
    r.fake.set_exit(3);
    let t0 = Instant::now();
    let (frames, end) = finish(&mut r.rx, LONG);
    assert_eq!(all(&frames), b"data");
    assert_eq!(end, Some(State::Exited(3)));
    assert!(
        t0.elapsed() < TIMING.exit_quiet,
        "EOF was already seen, nothing to wait for"
    );
}

#[test]
fn quiet_is_measured_from_the_exit_not_from_the_last_output() {
    // The console never reaches EOF. The program was silent far longer than `exit_quiet`
    // before it exited; the drain still lasts `exit_quiet` after the exit.
    let mut r = rig(CloseMode::Hang);
    r.fake.feed(b"x");
    std::thread::sleep(TIMING.exit_quiet * 3);
    let t0 = Instant::now();
    r.fake.set_exit(0);
    let (frames, end) = finish(&mut r.rx, LONG);
    assert_eq!(all(&frames), b"x");
    assert_eq!(end, Some(State::Exited(0)));
    assert!(
        t0.elapsed() >= TIMING.exit_quiet - Duration::from_millis(20),
        "{:?}",
        t0.elapsed()
    );
    assert!(t0.elapsed() < TIMING.exit_max + Duration::from_millis(400));
    r.fake.open_gate();
}

#[test]
fn late_output_during_the_drain_is_delivered_and_restarts_the_quiet_window() {
    let mut r = rig(CloseMode::Hang);
    r.fake.set_exit(0);
    until("exit recorded", || r.engine.state() == State::Exited(0));
    std::thread::sleep(TIMING.exit_quiet / 2);
    r.fake.feed(b"late");
    let (frames, end) = finish(&mut r.rx, LONG);
    assert_eq!(all(&frames), b"late");
    assert_eq!(end, Some(State::Exited(0)));
    r.fake.open_gate();
}

#[test]
fn input_reaches_the_console_until_the_session_ends() {
    let mut r = rig(CloseMode::Flush(vec![]));
    assert!(r.engine.try_write(Bytes::from_static(b"ls\r")));
    until("input written", || *lock(&r.fake.input) == b"ls\r");
    r.fake.set_exit(0);
    let _ = finish(&mut r.rx, LONG);
    // The writer thread is gone or going; whatever is queued now is not written.
    std::thread::sleep(Duration::from_millis(50));
    r.engine.try_write(Bytes::from_static(b"late"));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(*lock(&r.fake.input), b"ls\r");
}

#[test]
fn resize_clamps_zero_and_follows_the_state() {
    let mut r = rig(CloseMode::Flush(vec![]));
    assert!(
        r.engine.resize(0, 0).is_ok(),
        "a transient zero-size layout must not fail"
    );
    assert!(r.engine.resize(100, 30).is_ok());
    assert_eq!(*lock(&r.fake.resized), vec![(1, 1), (100, 30)]);
    r.engine.kill();
    assert!(r.engine.resize(80, 24).is_err());
    let _ = finish(&mut r.rx, LONG);
}

#[test]
fn a_dropped_receiver_closes_a_running_session() {
    let Rig { engine, rx, fake } = rig(CloseMode::Flush(vec![]));
    *lock(&fake.exit_on_close) = Some(0);
    drop(rx);
    until("closed", || engine.state() == State::Closed);
    assert_eq!(fake.closes.load(Ordering::SeqCst), 1);
}

#[test]
fn a_dropped_receiver_during_the_exit_drain_keeps_the_exit_state() {
    let Rig { engine, rx, fake } = rig(CloseMode::Gate(vec![]));
    fake.set_exit(5);
    until("exit recorded", || engine.state() == State::Exited(5));
    drop(rx);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(engine.state(), State::Exited(5));
    fake.open_gate();
    drop(engine);
    assert_eq!(fake.terminated.load(Ordering::SeqCst), 0);
}

#[test]
fn a_thread_that_cannot_start_cleans_everything_up() {
    // IS2/W7: whichever worker fails, the child is killed, the console is closed exactly
    // once, the already running workers end and no reference cycle keeps the core alive.
    for fail_at in 0..4 {
        let fake = Fake::new(CloseMode::Flush(vec![]));
        let calls = AtomicUsize::new(0);
        let spawn = |name: String, f: Box<dyn FnOnce() + Send>| -> std::io::Result<()> {
            if calls.fetch_add(1, Ordering::SeqCst) == fail_at {
                return Err(std::io::Error::other("no threads"));
            }
            os_thread(name, f)
        };
        let r = start_fake(&fake, &spawn);
        let err = match r {
            Err(e) => e,
            Ok(_) => panic!("start {fail_at} succeeded"),
        };
        assert!(err.contains("thread spawn failed"), "{err}");
        until("console closed", || fake.closes.load(Ordering::SeqCst) == 1);
        assert_eq!(
            fake.terminated.load(Ordering::SeqCst),
            1,
            "fail_at={fail_at}"
        );
        until("workers gone", || Arc::strong_count(&fake) == 1);
        assert_eq!(fake.closes.load(Ordering::SeqCst), 1, "closed exactly once");
    }
}

// ---- the lifecycle value

#[derive(Clone, Copy, Debug)]
enum Op {
    BeginClose,
    ExitOk,
    ExitCrash,
    FinishNone,
    FinishFail,
    Take,
    Abandon,
}

fn apply(l: &mut Life<u8>, op: Op) {
    match op {
        Op::BeginClose => {
            l.begin_close();
        }
        Op::ExitOk => {
            l.record_exit(7);
        }
        Op::ExitCrash => {
            l.record_exit(0xC000_0005);
        }
        Op::FinishNone => {
            l.finish(None, Some(0));
        }
        Op::FinishFail => {
            l.finish(Some("x"), None);
        }
        Op::Take => {
            l.take_pcon();
        }
        Op::Abandon => l.abandon_output(),
    }
}

#[test]
fn state_console_and_discard_stay_consistent_under_every_transition_order() {
    use Op::*;
    let ops = [
        BeginClose, ExitOk, ExitCrash, FinishNone, FinishFail, Take, Abandon,
    ];
    let mut seqs: Vec<Vec<Op>> = vec![vec![]];
    for _ in 0..4 {
        let mut next = Vec::new();
        for s in &seqs {
            for o in ops {
                let mut n = s.clone();
                n.push(o);
                next.push(n);
            }
        }
        for n in &next {
            let mut l = Life::new(0u8);
            let mut final_state: Option<State> = None;
            for o in n {
                apply(&mut l, *o);
                assert!(l.consistent(), "{n:?}");
                if let Some(f) = &final_state {
                    assert_eq!(&l.state, f, "a final state is never replaced: {n:?}");
                }
                if l.state.is_final() {
                    final_state = Some(l.state.clone());
                }
            }
        }
        seqs = next;
    }
}

#[test]
fn a_real_exit_is_not_overwritten_by_a_later_close() {
    let mut l = Life::new(0u8);
    assert_eq!(l.record_exit(7), State::Exited(7));
    assert!(!l.begin_close());
    assert_eq!(l.finish(None, Some(9)), State::Exited(7));
    let mut l = Life::new(0u8);
    assert!(l.begin_close());
    assert_eq!(
        l.record_exit(7),
        State::Closed,
        "we closed it: Closed whatever the code"
    );
}

#[test]
fn a_running_session_keeps_its_console() {
    let mut l = Life::new(5u8);
    assert_eq!(l.take_pcon(), None);
    assert!(l.begin_close());
    assert_eq!(l.take_pcon(), Some(5));
    assert_eq!(l.take_pcon(), None);
}

#[test]
fn console_dimensions_are_clamped_to_the_console_range() {
    assert_eq!(console_dims(0, 0), (1, 1));
    assert_eq!(console_dims(80, 24), (80, 24));
    assert_eq!(console_dims(u16::MAX, 40000), (i16::MAX, i16::MAX));
}

#[test]
fn stream_event_sink_delivers_data_and_exit_and_closes_on_idle_drop() {
    use crate::stream::{SessionEnd, SessionEvent};

    let fake = Fake::new(CloseMode::Flush(vec![b"bye"]));
    let (fr, fw) = (fake.clone(), fake.clone());
    let (out_tx, mut rx) = mpsc::channel(crate::stream::OUT_CHANNEL);
    let engine = start_with_sink(
        "test-stream",
        FakeOs(fake.clone()),
        4242,
        FakePcon(fake.clone()),
        move |b| fr.read(b),
        move |d| {
            lock(&fw.input).extend_from_slice(d);
            Ok(d.len())
        },
        TIMING,
        &os_thread,
        EventSink::Stream(out_tx),
    )
    .expect("start_with_sink");

    fake.feed(b"hello");
    fake.set_exit(7);

    let mut data = Vec::new();
    let mut end = None;
    let deadline = Instant::now() + LONG;
    while Instant::now() < deadline {
        match rx.try_recv() {
            Ok(SessionEvent::Data(b)) => data.extend_from_slice(&b),
            Ok(SessionEvent::End(e)) => {
                assert!(end.is_none(), "duplicate End event");
                end = Some(e);
            }
            Ok(_) => {}
            Err(mpsc::error::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(2)),
            Err(mpsc::error::TryRecvError::Disconnected) => break,
        }
    }
    assert_eq!(data, b"hellobye");
    assert_eq!(end, Some(SessionEnd::Exited(7)));
    assert_eq!(engine.state(), State::Exited(7));

    // Receiver drop while idle closes cleanly through EventSink::Stream.
    let fake2 = Fake::new(CloseMode::Flush(vec![]));
    *lock(&fake2.exit_on_close) = Some(0);
    let (fr2, fw2) = (fake2.clone(), fake2.clone());
    let (out_tx2, rx2) = mpsc::channel(crate::stream::OUT_CHANNEL);
    let engine2 = start_with_sink(
        "test-stream-drop",
        FakeOs(fake2.clone()),
        4243,
        FakePcon(fake2.clone()),
        move |b| fr2.read(b),
        move |d| {
            lock(&fw2.input).extend_from_slice(d);
            Ok(d.len())
        },
        TIMING,
        &os_thread,
        EventSink::Stream(out_tx2),
    )
    .expect("start_with_sink drop");
    drop(rx2);
    until("closed via EventSink::Stream", || {
        engine2.state() == State::Closed
    });
    assert_eq!(fake2.closes.load(Ordering::SeqCst), 1);
}
