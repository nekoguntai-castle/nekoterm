//! The machine against a pretend server, with a clock the test moves.

use super::*;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

#[derive(Clone)]
struct Piece {
    data: Bytes,
    /// Counts the pieces the machine still holds.
    _held: Arc<()>,
}

impl Chunk for Piece {
    fn data(&self) -> &Bytes {
        &self.data
    }
}

/// Keeps only the newest screen: its bytes are appended when the base is the newest state.
#[derive(Default)]
struct Latest {
    newest: u64,
    output: Vec<u8>,
    thrown: u64,
    refuse: bool,
    redraws: u32,
}

impl RemoteScreen for Latest {
    fn apply(&mut self, old: u64, new: u64, diff: &[u8]) -> bool {
        if self.refuse {
            return false;
        }
        if new <= self.newest {
            return true;
        }
        if old != self.newest {
            return false;
        }
        self.newest = new;
        self.output.extend_from_slice(diff);
        true
    }
    fn throwaway(&mut self, below: u64) {
        self.thrown = self.thrown.max(below);
    }
    fn newest(&self) -> u64 {
        self.newest
    }
    fn echo_ack(&self) -> u64 {
        0
    }
    fn redraw(&mut self) {
        self.redraws += 1;
    }
    fn take_output(&mut self) -> Option<Bytes> {
        (!self.output.is_empty()).then(|| std::mem::take(&mut self.output).into())
    }
}

/// One unit of the input: a byte, or a size.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unit {
    Byte(u8),
    Size(u16, u16),
}

fn units(mut diff: &[u8]) -> Vec<Unit> {
    use crate::resilient::pb::Reader;
    let mut out = Vec::new();
    for field in Reader::new(std::mem::take(&mut diff)) {
        for field in Reader::new(field.unwrap().1.bytes().unwrap()) {
            let (number, value) = field.unwrap();
            let mut inner = Reader::new(value.bytes().unwrap()).map(Result::unwrap);
            match number {
                2 => out.extend(
                    inner
                        .next()
                        .unwrap()
                        .1
                        .bytes()
                        .unwrap()
                        .iter()
                        .map(|&b| Unit::Byte(b)),
                ),
                3 => {
                    let v: Vec<u64> = inner.map(|(_, v)| v.uint().unwrap()).collect();
                    out.push(Unit::Size(v[0] as u16, v[1] as u16));
                }
                _ => panic!("field {number}"),
            }
        }
    }
    out
}

/// What the server does with what we send, and what it says.
struct Server {
    cipher: Cipher,
    assembly: Assembly,
    /// The input of each state it holds.
    states: BTreeMap<u64, Vec<Unit>>,
    newest: u64,
    /// The instructions it received whole, whether it could apply them or not.
    got: Vec<Instruction>,
    num: u64,
    seqs: Vec<u64>,
    timestamp: u16,
    instruction: u64,
}

impl Server {
    fn new(key: &SessionKey) -> Server {
        Server {
            cipher: Cipher::new(key, Side::Server),
            assembly: Assembly::default(),
            states: BTreeMap::from([(0, Vec::new())]),
            newest: 0,
            got: Vec::new(),
            num: 0,
            seqs: Vec::new(),
            timestamp: 0,
            instruction: 0,
        }
    }

    fn receive(&mut self, datagram: &[u8]) {
        assert!(datagram.len() <= wire::MAX_DATAGRAM, "{}", datagram.len());
        let (seq, plain) = self.cipher.open(datagram).expect("authentic");
        assert!(self.seqs.last().is_none_or(|&l| seq > l), "a nonce again");
        self.seqs.push(seq);
        let packet = Packet::decode(&plain).unwrap();
        self.timestamp = packet.timestamp;
        let Some(stream) = self.assembly.add(packet.fragment) else {
            return;
        };
        let i = Instruction::decode(&stream).unwrap();
        self.got.push(i.clone());
        if i.new_num == SHUTDOWN || i.new_num <= i.old_num || self.states.contains_key(&i.new_num) {
            return;
        }
        let Some(base) = self.states.get(&i.old_num) else {
            return;
        };
        let mut history = base.clone();
        history.extend(units(&i.diff));
        self.states.insert(i.new_num, history);
        self.newest = self.newest.max(i.new_num);
        let keep = i.throwaway_num;
        self.states.retain(|&n, _| n >= keep);
    }

    /// The input of the newest state.
    fn input(&self) -> &[Unit] {
        &self.states[&self.newest]
    }

    fn keys(&self) -> Vec<u8> {
        self.input()
            .iter()
            .filter_map(|u| match u {
                Unit::Byte(b) => Some(*b),
                Unit::Size(..) => None,
            })
            .collect()
    }

    fn datagrams(&mut self, i: &Instruction, reply: u16) -> Vec<Vec<u8>> {
        self.instruction += 1;
        wire::fragments(self.instruction, &i.encode().unwrap())
            .into_iter()
            .map(|fragment| {
                let p = Packet {
                    timestamp: 1,
                    reply,
                    fragment,
                };
                self.cipher.seal(&p.encode()).unwrap()
            })
            .collect()
    }

    /// A new state with these bytes on the screen, based on the one before, acknowledging all it has.
    fn says(&mut self, diff: &[u8]) -> Vec<u8> {
        self.num += 1;
        let i = Instruction::new(self.num - 1, self.num, self.newest, 0, diff.to_vec());
        self.datagrams(&i, NO_TIMESTAMP).remove(0)
    }
}

struct Sim {
    m: Machine<Latest, Piece>,
    server: Server,
    start: Instant,
    ms: u64,
    /// The wall clock is this far ahead of the monotonic one.
    skew: u64,
    held: Arc<()>,
    /// What the machine sent and the network has not yet delivered.
    sent: Vec<(u64, Vec<u8>)>,
    phases: Vec<LinkPhase>,
    new_sockets: Vec<u64>,
    end: Option<(u64, SessionEnd)>,
}

impl Sim {
    fn new() -> Sim {
        let key = SessionKey::new([5; 16]);
        let start = Instant::now();
        let now = Now {
            mono: start,
            wall: UNIX_EPOCH + Duration::from_secs(1000),
        };
        let mut sim = Sim {
            m: Machine::new(&key, Latest::default(), 80, 24, now),
            server: Server::new(&key),
            start,
            ms: 0,
            skew: 0,
            held: Arc::new(()),
            sent: Vec::new(),
            phases: Vec::new(),
            new_sockets: Vec::new(),
            end: None,
        };
        sim.step(Event::Tick);
        sim
    }

    fn now(&self) -> Now {
        Now {
            mono: self.start + Duration::from_millis(self.ms),
            wall: UNIX_EPOCH + Duration::from_millis(1_000_000 + self.ms + self.skew),
        }
    }

    fn step(&mut self, event: Event<Piece>) {
        let now = self.now();
        for action in self.m.step(now, event) {
            assert!(self.end.is_none(), "something after the end");
            match action {
                Action::Send(d) => self.sent.push((self.ms, d)),
                Action::NewSocket => self.new_sockets.push(self.ms),
                Action::Phase(p) => self.phases.push(p),
                Action::End(e) => self.end = Some((self.ms, e)),
            }
        }
    }

    /// Let time pass, waking the machine when it asked to be.
    fn run(&mut self, ms: u64) {
        let until = self.ms + ms;
        let mut still = 0;
        while self.end.is_none() {
            let d = self.m.next_deadline().saturating_duration_since(self.start);
            // Rounded up to whole milliseconds.
            let d = (d.as_micros() as u64).div_ceil(1000).max(self.ms);
            if d > until {
                break;
            }
            still = if d == self.ms { still + 1 } else { 0 };
            assert!(still < 20, "the machine spins at {} ms", self.ms);
            self.ms = d;
            self.step(Event::Tick);
        }
        self.ms = until;
        self.step(Event::Tick);
    }

    fn input(&mut self, data: &[u8]) {
        let piece = Piece {
            data: Bytes::copy_from_slice(data),
            _held: self.held.clone(),
        };
        self.step(Event::Input(piece));
    }

    fn held(&self) -> usize {
        Arc::strong_count(&self.held) - 1
    }

    /// Everything on the way arrives.
    fn deliver(&mut self) -> usize {
        let sent = std::mem::take(&mut self.sent);
        for (_, d) in &sent {
            self.server.receive(d);
        }
        sent.len()
    }

    fn hear(&mut self, datagram: Vec<u8>) {
        self.step(Event::Datagram(datagram));
    }

    fn reply(&mut self, diff: &[u8]) {
        let d = self.server.says(diff);
        self.hear(d);
    }

    /// Connected, and everything sent so far acknowledged.
    fn connected() -> Sim {
        let mut s = Sim::new();
        s.deliver();
        s.reply(b"$ ");
        s.run(150);
        s.deliver();
        s.reply(b"");
        s.sent.clear();
        s
    }

    fn last(&mut self) -> &Instruction {
        self.deliver();
        self.server.got.last().unwrap()
    }
}

#[test]
fn it_says_hello_with_the_size_until_it_is_heard() {
    let mut s = Sim::new();
    assert_eq!(s.sent.len(), 1);
    s.run(1000);
    // 250 ms before a first measurement, and the delay of the acknowledgement.
    let times: Vec<u64> = s.sent.iter().map(|(t, _)| *t).collect();
    assert_eq!(times, [0, 350, 700]);
    assert!(s.phases.is_empty());
    s.deliver();
    assert_eq!(s.server.input(), [Unit::Size(80, 24)]);
    s.reply(b"$ ");
    assert_eq!(s.phases, [LinkPhase::Connected]);
    s.run(1000);
    s.sent.retain(|(t, _)| *t > 1100);
    assert_eq!(s.sent.len(), 0, "acknowledged: quiet");
}

#[test]
fn a_server_that_never_answers_is_given_up() {
    let mut s = Sim::new();
    s.run(64_900);
    assert!(s.end.is_none());
    s.run(200);
    assert!(matches!(s.end, Some((65_000, SessionEnd::Failed(_)))));
}

#[test]
fn keys_are_collected_and_then_paced() {
    let mut s = Sim::connected();
    s.run(100);
    s.sent.clear();
    let t = s.ms;
    s.input(b"a");
    s.run(3);
    s.input(b"b");
    assert!(s.sent.is_empty());
    s.run(5);
    assert_eq!(s.sent.len(), 1);
    assert_eq!(s.sent[0].0, t + 8);
    assert_eq!(s.deliver(), 1);
    assert_eq!(s.server.keys(), b"ab");
    // The next one waits for the send interval, 20 ms at least.
    s.input(b"c");
    s.run(30);
    assert_eq!(s.sent[0].0, t + 28);
}

#[test]
fn the_round_trip_sets_the_interval_and_the_retransmission() {
    let mut s = Sim::connected();
    // The server echoes our timestamp 200 ms late.
    for _ in 0..40 {
        s.run(20);
        let stamp = s.m.stamp(s.now().mono);
        s.server.num += 1;
        let i = Instruction::new(s.server.num - 1, s.server.num, s.server.newest, 0, vec![]);
        let d = s.server.datagrams(&i, stamp.wrapping_sub(200)).remove(0);
        s.hear(d);
    }
    assert_eq!(s.m.interval(), Duration::from_millis(100));
    assert!(s.m.rto() >= Duration::from_millis(200));
    assert!(s.m.rto() < Duration::from_millis(260), "{:?}", s.m.rto());
}

#[test]
fn input_is_held_until_the_server_has_it() {
    let mut s = Sim::connected();
    s.input(b"one");
    s.run(30);
    s.input(b"two");
    s.run(30);
    assert_eq!(s.held(), 2);
    // Only the first one arrived.
    let first = s.sent.remove(0).1;
    s.server.receive(&first);
    s.sent.clear();
    s.reply(b"one");
    assert_eq!(s.held(), 1);
    s.run(500);
    s.deliver();
    s.reply(b"two");
    assert_eq!(s.held(), 0);
    assert_eq!(s.server.keys(), b"onetwo");
}

#[test]
fn any_one_datagram_brings_the_server_up_to_date() {
    let mut s = Sim::connected();
    for key in [b"l", b"s", b"\r"] {
        s.input(key);
        s.run(40);
    }
    assert_eq!(s.sent.len(), 3);
    let last = s.sent.pop().unwrap().1;
    s.sent.clear();
    s.server.receive(&last);
    assert_eq!(s.server.keys(), b"ls\r");
}

#[test]
fn what_is_lost_is_sent_again() {
    let mut s = Sim::connected();
    s.input(b"echo");
    s.run(8);
    s.sent.clear(); // lost
    s.run(1500);
    assert!(s.sent.len() >= 3);
    s.deliver();
    assert_eq!(s.server.keys(), b"echo");
    s.reply(b"echo");
    assert_eq!(s.held(), 0);
    s.run(1000);
    s.sent.retain(|(t, _)| *t > s.ms);
    assert!(s.sent.is_empty());
}

/// Paste `len` bytes over a network that drops one datagram in `drop` each way, and count the datagrams.
fn paste(len: usize, drop: u64) -> (usize, u64) {
    let mut s = Sim::connected();
    let text: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
    s.input(&text);
    let mut count = 0;
    // One in `drop` is lost, by chance: a fixed rhythm can lose the same one for ever.
    let mut dice = 0x2545_f491_4f6c_dd1du64;
    let mut lost = move || {
        dice ^= dice << 13;
        dice ^= dice >> 7;
        dice ^= dice << 17;
        drop != 0 && dice.is_multiple_of(drop)
    };
    let started = s.ms;
    while s.held() > 0 {
        s.run(20);
        let mut heard = false;
        for (_, d) in std::mem::take(&mut s.sent) {
            count += 1;
            if !lost() {
                s.server.receive(&d);
                heard = true;
            }
            let (unacked, sent) = (s.m.end_of_last() - s.m.acked.end, s.m.states.len());
            assert!(unacked <= WINDOW, "{unacked}");
            assert!(sent <= MAX_STATES + 1);
        }
        if heard {
            let d = s.server.says(b".");
            if !lost() {
                s.hear(d);
            } else {
                // The screen only takes a difference from what it holds.
                s.server.num -= 1;
            }
        }
        assert!(s.ms - started < 600_000, "stuck");
    }
    let keys = s.server.keys();
    assert_eq!(keys.len(), text.len());
    assert!(keys == text, "the paste arrived changed");
    (count, s.ms - started)
}

#[test]
fn a_megabyte_paste_goes_in_bounded_pieces_and_arrives_once() {
    let (datagrams, ms) = paste(1 << 20, 0);
    assert!((1024..1200).contains(&datagrams), "{datagrams}");
    assert!(ms < 2_000, "{ms} ms");
}

#[test]
fn a_paste_over_a_lossy_network_arrives_once() {
    for drop in [2, 3, 7] {
        paste(200_000, drop);
    }
}

#[test]
fn the_size_is_clamped_and_only_the_last_one_waits() {
    assert_eq!(clamp_size(0, 0), (1, 1));
    assert_eq!(clamp_size(u16::MAX, u16::MAX), (1000, 300));
    assert_eq!(clamp_size(300, 1000), (300, 1000));
    assert_eq!(clamp_size(301, 1000), (301, 996));

    let mut s = Sim::connected();
    s.input(b"a");
    for (c, r) in [(100, 40), (120, 50), (0, 0)] {
        s.step(Event::Resize(c, r));
    }
    s.run(50);
    s.deliver();
    assert_eq!(
        s.server.input(),
        [Unit::Size(80, 24), Unit::Byte(b'a'), Unit::Size(1, 1)]
    );
    // A size already on the way is not replaced.
    s.step(Event::Resize(90, 30));
    s.run(50);
    s.step(Event::Resize(91, 31));
    s.run(50);
    s.deliver();
    assert_eq!(
        s.server.input()[3..],
        [Unit::Size(90, 30), Unit::Size(91, 31)]
    );
}

#[test]
fn a_new_size_asks_the_screen_to_draw_everything_again() {
    let mut s = Sim::connected();
    s.m.take_output();
    s.step(Event::Resize(100, 40));
    assert_eq!(s.m.screen.redraws, 1);
    assert!(s.m.has_output());
}

#[test]
fn it_says_something_every_three_seconds_with_a_new_number() {
    let mut s = Sim::connected();
    let mut times = Vec::new();
    for _ in 0..4 {
        s.run(3000);
        assert_eq!(s.sent.len(), 1, "one, not repeated");
        times.push(s.sent[0].0);
        let i = s.last().clone();
        s.sent.clear();
        assert!(i.diff.is_empty());
        assert!(i.new_num > i.old_num);
        s.reply(b"");
    }
    assert!(times.windows(2).all(|w| w[1] - w[0] == 3000), "{times:?}");
}

#[test]
fn a_silent_server_is_no_contact_and_then_new_ports() {
    let mut s = Sim::connected();
    let heard = s.ms;
    s.run(5_900);
    assert_eq!(s.phases.last(), Some(&LinkPhase::Connected));
    s.run(200);
    assert_eq!(
        s.phases.last(),
        Some(&LinkPhase::NoContact {
            since: s.start + Duration::from_millis(heard)
        })
    );
    s.run(30_000);
    assert_eq!(
        s.new_sockets,
        [heard + 10_000, heard + 20_000, heard + 30_000]
    );
    // Something goes out from the new port at once, and no number is used twice (the server checks that).
    for &at in &s.new_sockets {
        assert!(s.sent.iter().any(|(t, _)| *t == at));
    }
    // The list of unanswered states does not grow with time.
    assert!(s.m.states.len() <= 2, "{}", s.m.states.len());
    s.run(600_000);
    assert!(s.m.states.len() <= 2);
    assert!(s.end.is_none());
    s.deliver();
    s.reply(b"back");
    assert_eq!(s.phases.last(), Some(&LinkPhase::Connected));
}

#[test]
fn what_is_acknowledged_is_what_was_applied() {
    let mut s = Sim::connected();
    let before = s.m.screen.newest;
    s.run(100);
    // A difference from a state we do not hold.
    let i = Instruction::new(900, 901, 0, 0, b"lost".to_vec());
    let d = s.server.datagrams(&i, NO_TIMESTAMP).remove(0);
    s.hear(d);
    s.run(200);
    assert!(s.sent.is_empty(), "nothing to acknowledge");

    s.reply(b"seen");
    let newest = s.server.num;
    assert!(newest > before);
    // Not drawn yet, acknowledged all the same, within 100 ms.
    assert!(s.m.has_output());
    s.run(100);
    assert_eq!(s.sent.len(), 1);
    assert_eq!(s.last().ack_num, newest);
    assert_eq!(s.m.take_output().as_deref(), Some(&b"$ seen"[..]));
    assert!(!s.m.has_output());
    assert_eq!(s.m.take_output(), None);

    // The same state again means that our acknowledgement was lost.
    s.sent.clear();
    let i = Instruction::new(newest - 1, newest, 0, 0, b"seen".to_vec());
    let d = s.server.datagrams(&i, NO_TIMESTAMP).remove(0);
    s.hear(d);
    s.run(100);
    assert_eq!(s.sent.len(), 1);

    // An empty state is not answered on its own.
    s.sent.clear();
    s.reply(b"");
    s.run(500);
    assert!(s.sent.is_empty());
}

#[test]
fn the_throwaway_numbers_of_both_sides() {
    let mut s = Sim::connected();
    s.input(b"x");
    s.run(30);
    let i = s.last().clone();
    // Ours: nothing below the acknowledged state is a base again.
    assert_eq!(i.throwaway_num, s.m.acked.num);
    assert!(i.throwaway_num > 0);
    assert_eq!(i.old_num, i.throwaway_num);
    // Theirs is handed to the screen.
    let i = Instruction::new(7, 8, 0, 6, vec![]);
    let d = s.server.datagrams(&i, NO_TIMESTAMP).remove(0);
    s.hear(d);
    assert_eq!(s.m.screen.thrown, 6);
}

#[test]
fn an_acknowledgement_of_a_number_never_sent_says_nothing() {
    let mut s = Sim::connected();
    s.input(b"x");
    s.run(30);
    let i = Instruction::new(0, 500, s.m.last_num + 1, 0, vec![]);
    let d = s.server.datagrams(&i, NO_TIMESTAMP).remove(0);
    s.hear(d);
    assert_eq!(s.held(), 1);
}

#[test]
fn after_a_sleep_it_speaks_at_once() {
    let mut s = Sim::connected();
    s.run(100);
    let stamp = s.m.stamp(s.now().mono);
    s.server.num += 1;
    let i = Instruction::new(s.server.num - 1, s.server.num, s.server.newest, 0, vec![]);
    let d = s.server.datagrams(&i, stamp.wrapping_sub(400)).remove(0);
    s.hear(d);
    assert!(s.m.rtt.is_some());
    s.run(100);
    s.sent.clear();
    // The monotonic clock stood still, the wall clock did not.
    s.skew = 3_600_000;
    s.step(Event::Tick);
    assert_eq!(s.sent.len(), 1);
    assert_eq!(s.m.rtt, None);
    // And a monotonic clock that counts the sleep.
    let mut s = Sim::connected();
    s.ms += 60_000;
    s.step(Event::Tick);
    assert!(!s.sent.is_empty());
}

#[test]
fn only_new_and_authentic_datagrams_are_read() {
    let mut s = Sim::connected();
    s.run(100);
    let dropped = s.m.dropped();
    let old: Vec<Vec<u8>> = (0..70).map(|_| s.server.says(b".")).collect();
    for d in &old[1..] {
        s.hear(d.clone());
    }
    s.m.screen.output.clear();
    assert_eq!(s.m.dropped(), dropped);
    // Again, too old to tell, cut short, changed, our own.
    s.hear(old[69].clone());
    s.hear(old[0].clone());
    s.hear(old[69][..20].to_vec());
    let mut bad = old[69].clone();
    bad[12] ^= 1;
    s.hear(bad);
    s.input(b"k");
    s.run(100);
    let ours = s.sent[0].1.clone();
    s.hear(ours);
    assert_eq!(s.m.dropped(), dropped + 5);
    assert!(s.m.screen.output.is_empty(), "nothing of them was read");
}

#[test]
fn the_replay_window_holds_64() {
    let mut r = Replay::default();
    assert_eq!(r.accept(0), Some(true));
    assert_eq!(r.accept(0), None);
    assert_eq!(r.accept(100), Some(true));
    assert_eq!(r.accept(37), Some(false));
    assert_eq!(r.accept(37), None);
    assert_eq!(r.accept(36), None);
    assert_eq!(r.accept(99), Some(false));
    assert_eq!(r.accept(101), Some(true));
    assert_eq!(r.accept(99), None);
    assert_eq!(r.accept(100), None);
    assert_eq!(r.accept(u64::MAX >> 1), Some(true));
}

#[test]
fn closing_tells_the_server_and_ends_with_its_answer() {
    let mut s = Sim::connected();
    s.input(b"gone");
    s.step(Event::Close);
    assert!(matches!(s.phases.last(), Some(LinkPhase::Closing { .. })));
    let i = s.last().clone();
    assert_eq!((i.new_num, i.diff.len()), (SHUTDOWN, 0));
    s.sent.clear();
    s.run(600);
    assert_eq!(s.sent.len(), 2, "sent again");
    let i = Instruction::new(s.server.num, s.server.num + 1, SHUTDOWN, 0, vec![]);
    let d = s.server.datagrams(&i, NO_TIMESTAMP).remove(0);
    s.hear(d);
    assert_eq!(s.end.clone().map(|e| e.1), Some(SessionEnd::ClosedLocally));
    // Nothing after the end.
    s.sent.clear();
    s.input(b"late");
    s.run(10_000);
    assert!(s.sent.is_empty());
}

#[test]
fn closing_waits_one_second_at_most() {
    let mut s = Sim::connected();
    let t = s.ms;
    s.step(Event::Close);
    s.step(Event::Close);
    s.run(5_000);
    assert_eq!(s.end, Some((t + 1000, SessionEnd::ClosedLocally)));
}

#[test]
fn the_servers_end_is_acknowledged_after_its_last_screen() {
    let mut s = Sim::connected();
    s.run(100);
    let i = Instruction::new(s.server.num, SHUTDOWN, 0, 0, b"bye".to_vec());
    let d = s.server.datagrams(&i, NO_TIMESTAMP).remove(0);
    s.sent.clear();
    s.hear(d);
    assert_eq!(s.m.take_output().as_deref(), Some(&b"$ bye"[..]));
    assert_eq!(s.sent.len(), 1, "at once");
    assert_eq!(s.last().ack_num, SHUTDOWN);
    s.sent.clear();
    // The acknowledgement was lost.
    let d = s.server.datagrams(&i, NO_TIMESTAMP).remove(0);
    s.run(100);
    s.hear(d);
    assert_eq!(s.last().ack_num, SHUTDOWN);
    assert!(s.end.is_none());
    let t = s.ms;
    s.run(2_000);
    assert_eq!(s.end, Some((t + 400, SessionEnd::ClosedByRemote)));
}

#[test]
fn an_end_that_cannot_be_applied_is_still_an_end() {
    let mut s = Sim::connected();
    s.run(100);
    let i = Instruction::new(777, SHUTDOWN, 0, 0, b"bye".to_vec());
    let d = s.server.datagrams(&i, NO_TIMESTAMP).remove(0);
    s.sent.clear();
    s.hear(d);
    assert_ne!(s.last().ack_num, SHUTDOWN, "not applied");
    let t = s.ms;
    s.run(10_000);
    assert_eq!(s.end, Some((t + 2000, SessionEnd::ClosedByRemote)));
}

#[test]
fn input_the_server_never_took_does_not_keep_the_machine_busy_while_it_ends() {
    let mut s = Sim::connected();
    s.input(b"unheard");
    s.run(30);
    // Its end, without an acknowledgement of that input.
    let i = Instruction::new(777, SHUTDOWN, 0, 0, vec![]);
    let d = s.server.datagrams(&i, NO_TIMESTAMP).remove(0);
    s.hear(d);
    // `run` fails when the machine asks to be woken over and over at one moment.
    s.run(10_000);
    assert!(matches!(s.end, Some((_, SessionEnd::ClosedByRemote))));
}

#[test]
fn a_screen_in_several_datagrams_is_applied_once_whole() {
    let mut s = Sim::connected();
    // Bytes that do not compress.
    let mut x = 1u64;
    let big: Vec<u8> = (0..5000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    let i = Instruction::new(s.server.num, s.server.num + 1, 0, 0, big.clone());
    let all = s.server.datagrams(&i, NO_TIMESTAMP);
    assert!(all.len() > 3);
    s.m.screen.output.clear();
    for d in all.iter().rev() {
        assert!(s.m.screen.output.is_empty());
        s.hear(d.clone());
    }
    assert_eq!(s.m.screen.output, big);
}
