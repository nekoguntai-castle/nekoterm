//! The machine against a stand-in server, with the clock and every byte in the test's hands.

use super::*;
use crate::resilient::EtCredentials;
use crate::resilient::et::crypto::reset_proof;

const ID: &str = "abcdefgh12345678";
const KEY: [u8; 32] = *b"0123456789abcdefghijklmnopqrstuv";

fn options() -> EtOptions {
    EtOptions {
        addr: ([127, 0, 0, 1], 2022).into(),
        creds: EtCredentials {
            id: ID.into(),
            passkey: Zeroizing::new(KEY),
        },
        cols: 80,
        rows: 24,
        env: vec![("A".into(), "b".into())],
        keepalive: Duration::from_secs(5),
    }
}

fn input(bytes: &[u8]) -> In {
    let ((session, events), mut port) =
        crate::resilient::handle::pair(crate::stream::SessionKind::Et, 80, 24);
    // Only the handle can make an `Input`.
    futures_util::FutureExt::now_or_never(port.set_phase(LinkPhase::Connected));
    assert!(session.try_write(Bytes::copy_from_slice(bytes)));
    let input = port.input.try_recv().unwrap();
    drop((session, events));
    In::Input(input)
}

#[derive(Clone, Copy, PartialEq)]
enum Expect {
    Request,
    Proof,
    Header,
    Catchup,
    Packets,
}

/// As much of `etserver` as the protocol needs.
struct Server {
    version7: bool,
    rx: Cipher,
    tx: Cipher,
    incoming: Incoming,
    expect: Expect,
    /// Every packet sent, by sequence number.
    sent: Vec<Vec<u8>>,
    /// The client count told in its sequence header.
    client_has: u64,
    /// Decrypted packets received, in order.
    got: Vec<(u8, Vec<u8>)>,
    status: Option<u64>,
    known: bool,
    reset: Option<Vec<u8>>,
    to_client: Vec<u8>,
    connected: bool,
}

const CHALLENGE: [u8; 32] = [9; 32];

impl Server {
    fn new() -> Server {
        Server {
            version7: true,
            rx: Cipher::new(&KEY, Direction::ToServer),
            tx: Cipher::new(&KEY, Direction::ToClient),
            incoming: Incoming::default(),
            expect: Expect::Request,
            sent: Vec::new(),
            client_has: 0,
            got: Vec::new(),
            status: None,
            known: false,
            reset: None,
            to_client: Vec::new(),
            connected: false,
        }
    }

    fn accept(&mut self) {
        self.incoming = Incoming::default();
        self.expect = Expect::Request;
        self.to_client.clear();
        self.connected = true;
    }

    fn send(&mut self, kind: u8, plain: &[u8]) {
        let packet = wire::packet(kind, &self.tx.seal(plain).unwrap());
        // Kept for a catch-up; written only on a live connection.
        if self.connected && self.expect == Expect::Packets {
            self.to_client.extend(wire::packet_frame(&packet));
        }
        self.sent.push(packet);
    }

    fn output(&mut self, text: &[u8]) {
        let message = Writer::new().bytes(1, text).finish();
        self.send(kind::TERMINAL_BUFFER, &message);
    }

    fn respond(&mut self, code: u64, proof: bool) {
        let mut w = Writer::new();
        w.uint(1, code);
        if proof {
            let salt = self.reset.clone().unwrap_or_default();
            let p = reset_proof(&KEY, ID, &CHALLENGE, code, self.reset.is_some(), &salt);
            w.uint(4, self.reset.is_some().into())
                .bytes(5, &p)
                .bytes(6, &salt);
        }
        self.to_client.extend(wire::framed(&w.finish()));
    }

    fn decide(&mut self, proof: bool) {
        let code = self.status.unwrap_or(if self.known {
            status::RETURNING_CLIENT
        } else {
            status::NEW_CLIENT
        });
        self.respond(code, proof);
        match code {
            status::NEW_CLIENT => {
                self.rx = Cipher::new(&KEY, Direction::ToServer);
                self.tx = Cipher::new(&KEY, Direction::ToClient);
                self.sent.clear();
                self.got.clear();
                self.known = true;
                self.expect = Expect::Packets;
            }
            status::RETURNING_CLIENT => {
                let salt = self.reset.clone();
                let n = if salt.is_some() { 0 } else { self.rx.count() };
                self.to_client
                    .extend(wire::sequence_header(n, salt.as_deref()));
                self.expect = Expect::Header;
            }
            _ => {}
        }
    }

    fn receive(&mut self, bytes: &[u8]) {
        self.incoming.push(bytes);
        loop {
            match self.expect {
                Expect::Request => {
                    let Some(_) = self.incoming.handshake().unwrap() else {
                        return;
                    };
                    if self.version7 && self.status != Some(status::INVALID_KEY) {
                        let m = Writer::new().bytes(3, &CHALLENGE).finish();
                        self.to_client.extend(wire::framed(&m));
                        self.expect = Expect::Proof;
                    } else {
                        self.decide(false);
                    }
                }
                Expect::Proof => {
                    let Some(m) = self.incoming.handshake().unwrap() else {
                        return;
                    };
                    let proof = field_bytes(&m, 1).unwrap();
                    assert_eq!(proof, connect_proof(&KEY, ID, &CHALLENGE, false));
                    self.decide(true);
                }
                Expect::Header => {
                    let Some(m) = self.incoming.handshake().unwrap() else {
                        return;
                    };
                    let h = SequenceHeader::parse(&m).unwrap();
                    self.client_has = h.sequence;
                    let again = if self.reset.is_some() {
                        assert!(h.reset);
                        self.sent.clear();
                        self.rx.rekey(self.reset.as_deref().unwrap());
                        self.tx.rekey(self.reset.as_deref().unwrap());
                        wire::catchup(std::iter::empty())
                    } else {
                        wire::catchup(
                            self.sent[self.client_has as usize..]
                                .iter()
                                .map(Vec::as_slice),
                        )
                    };
                    self.to_client.extend(again);
                    self.expect = Expect::Catchup;
                }
                Expect::Catchup => {
                    // Taken only when all of it is here, as the server reads one message.
                    let mut whole = Incoming::default();
                    std::mem::swap(&mut whole, &mut self.incoming);
                    let Some(packets) = whole_catchup(&mut whole) else {
                        self.incoming = whole;
                        return;
                    };
                    self.incoming = whole;
                    self.expect = Expect::Packets;
                    for p in packets {
                        self.packet(&p);
                    }
                }
                Expect::Packets => {
                    let Some(p) = self.incoming.packet().unwrap() else {
                        return;
                    };
                    self.packet(&p);
                }
            }
        }
    }

    fn packet(&mut self, p: &[u8]) {
        let (kind, boxed) = wire::open_packet(p).unwrap();
        let plain = self.rx.open(boxed).expect("the client's packet opens");
        self.got.push((kind, plain.clone()));
        match kind {
            kind::INITIAL_PAYLOAD => self.send(kind::INITIAL_RESPONSE, &[]),
            kind::KEEP_ALIVE => self.send(kind::KEEP_ALIVE, &[]),
            _ => {}
        }
    }

    fn typed(&self) -> Vec<u8> {
        self.got
            .iter()
            .filter(|(k, _)| *k == kind::TERMINAL_BUFFER)
            .flat_map(|(_, p)| field_bytes(p, 1).unwrap().to_vec())
            .collect()
    }
}

/// The packets of a catch-up if all of it is there; otherwise the buffer is left as it was.
fn whole_catchup(incoming: &mut Incoming) -> Option<Vec<Vec<u8>>> {
    let all = incoming.buffered().to_vec();
    let mut copy = Incoming::default();
    copy.push(&all);
    if !copy.catchup_start().unwrap() {
        return None;
    }
    let mut out = Vec::new();
    loop {
        match copy.catchup_next().unwrap() {
            CatchupStep::Packet(p) => out.push(p.to_vec()),
            CatchupStep::More => return None,
            CatchupStep::Done => {
                *incoming = copy;
                return Some(out);
            }
        }
    }
}

/// The machine, the server and the wire between them.
struct World {
    m: Machine,
    s: Server,
    now: Instant,
    wall: SystemTime,
    to_server: Vec<u8>,
    dialling: bool,
    open: bool,
    output: Vec<u8>,
    notices: Vec<NoticeKind>,
    phases: Vec<LinkPhase>,
    end: Option<SessionEnd>,
    hangups: u32,
}

impl World {
    fn new() -> World {
        let now = Instant::now();
        World {
            m: Machine::new(options(), now),
            s: Server::new(),
            now,
            wall: SystemTime::now(),
            to_server: Vec::new(),
            dialling: false,
            open: false,
            output: Vec::new(),
            notices: Vec::new(),
            phases: Vec::new(),
            end: None,
            hangups: 0,
        }
    }

    fn event(&mut self, event: In) {
        for out in self.m.step(self.now, event) {
            match out {
                Out::Dial => self.dialling = true,
                Out::Send(b) => self.to_server.extend(b),
                Out::HangUp => {
                    self.hangups += 1;
                    self.open = false;
                    self.s.connected = false;
                    self.to_server.clear();
                    self.s.to_client.clear();
                }
                Out::Output(b) => self.output.extend_from_slice(&b),
                Out::Notice(n) => self.notices.push(n.kind),
                Out::Phase(p) => self.phases.push(p),
                Out::Finish(e) => self.end = Some(e),
            }
        }
    }

    fn pass(&mut self, time: Duration) {
        let step = Duration::from_millis(100);
        for _ in 0..time.as_millis() / step.as_millis() {
            self.now += step;
            self.wall += step;
            self.event(In::Tick(self.wall));
            self.settle();
        }
    }

    fn connect(&mut self) {
        if self.dialling {
            self.dialling = false;
            self.open = true;
            self.s.accept();
            self.event(In::Dialled);
        }
    }

    /// Deliver up to `n` bytes in one direction.
    fn deliver(&mut self, to_server: bool, n: usize) {
        if !self.open {
            return;
        }
        if to_server {
            let n = n.min(self.to_server.len());
            let bytes: Vec<u8> = self.to_server.drain(..n).collect();
            self.s.receive(&bytes);
        } else {
            let n = n.min(self.s.to_client.len());
            let bytes: Vec<u8> = self.s.to_client.drain(..n).collect();
            if !bytes.is_empty() {
                self.event(In::Received(bytes));
            }
        }
    }

    /// Until nothing is in flight.
    fn settle(&mut self) {
        loop {
            self.connect();
            if !self.open || (self.to_server.is_empty() && self.s.to_client.is_empty()) {
                return;
            }
            self.deliver(true, usize::MAX);
            self.deliver(false, usize::MAX);
        }
    }

    fn cut(&mut self) {
        if self.open {
            self.open = false;
            self.s.connected = false;
            self.to_server.clear();
            self.s.to_client.clear();
            self.event(In::Lost);
        }
    }

    fn up() -> World {
        let mut w = World::new();
        w.pass(Duration::from_millis(300));
        assert_eq!(w.phases.last(), Some(&LinkPhase::Connected));
        w
    }
}

#[test]
fn the_first_connection_sends_the_payload_and_then_the_size() {
    let w = World::up();
    let kinds: Vec<u8> = w.s.got.iter().map(|g| g.0).collect();
    assert_eq!(kinds, [kind::INITIAL_PAYLOAD, kind::TERMINAL_INFO]);
    let payload = &w.s.got[0].1;
    assert_eq!(field_uint(payload, 6), Some(1), "we take the exit status");
    assert_eq!(field_uint(payload, 8), Some(ORPHAN));
    assert_eq!(
        field_bytes(field_bytes(payload, 3).unwrap(), 1),
        Some(&b"A"[..])
    );
    let info = &w.s.got[1].1;
    assert_eq!(
        (field_uint(info, 2), field_uint(info, 3)),
        (Some(24), Some(80))
    );
}

#[test]
fn a_cut_at_any_byte_loses_and_repeats_nothing() {
    // Two inputs and two outputs, with the connection cut after `cut` bytes of one direction.
    for to_server in [true, false] {
        for cut in 0.. {
            let mut w = World::up();
            w.event(input(b"typed-one "));
            w.s.output(b"out-one ");
            w.event(input(b"typed-two "));
            w.s.output(b"out-two ");
            let flying = if to_server {
                w.to_server.len()
            } else {
                w.s.to_client.len()
            };
            w.deliver(to_server, cut);
            w.cut();
            // Both sides go on producing while the connection is away.
            w.s.output(b"out-gap ");
            w.event(input(b"typed-gap "));
            w.pass(Duration::from_secs(2));
            w.s.output(b"after");
            w.event(input(b"after"));
            w.settle();
            let at = format!("to_server {to_server}, cut {cut}");
            assert_eq!(w.output, b"out-one out-two out-gap after", "{at}");
            assert_eq!(w.s.typed(), b"typed-one typed-two typed-gap after", "{at}");
            assert!(w.end.is_none(), "{at}");
            if cut >= flying {
                break;
            }
        }
    }
}

#[test]
fn a_cut_during_the_recovery_is_recovered_from() {
    // Cut the second connection after `cut` bytes towards each side, then let the third through.
    for to_server in [true, false] {
        for cut in 0..400 {
            let mut w = World::up();
            w.event(input(b"one "));
            w.s.output(b"uno ");
            w.cut();
            w.s.output(b"dos ");
            w.event(input(b"two "));
            w.now += Duration::from_secs(2);
            w.event(In::Tick(w.wall));
            w.connect();
            let (mut up, mut down) = (0, 0);
            loop {
                let (a, b) = (w.to_server.len(), w.s.to_client.len());
                if a == 0 && b == 0 {
                    break;
                }
                let a = if to_server { a.min(cut - up) } else { a };
                let b = if to_server { b } else { b.min(cut - down) };
                if a == 0 && b == 0 {
                    break;
                }
                w.deliver(true, a);
                w.deliver(false, b);
                (up, down) = (up + a, down + b);
            }
            w.cut();
            w.pass(Duration::from_secs(3));
            let at = format!("to_server {to_server}, cut {cut}");
            assert_eq!(w.output, b"uno dos ", "{at}");
            assert_eq!(w.s.typed(), b"one two ", "{at}");
            assert!(w.end.is_none(), "{at}: {:?}", w.end);
        }
    }
}

#[test]
fn a_first_connection_lost_after_any_byte_still_starts_one_shell() {
    for to_server in [true, false] {
        for cut in 0..250 {
            for forgets in [false, true] {
                let mut w = World::new();
                w.event(In::Tick(w.wall));
                w.connect();
                let (mut up, mut down) = (0, 0);
                loop {
                    let (a, b) = (w.to_server.len(), w.s.to_client.len());
                    let a = if to_server { a.min(cut - up) } else { a };
                    let b = if to_server { b } else { b.min(cut - down) };
                    if a == 0 && b == 0 {
                        break;
                    }
                    w.deliver(true, a);
                    w.deliver(false, b);
                    (up, down) = (up + a, down + b);
                }
                w.cut();
                // A server that gave the half-made connection up answers as for a new client.
                if forgets && w.output.is_empty() && !w.phases.contains(&LinkPhase::Connected) {
                    w.s.known = false;
                }
                w.pass(Duration::from_secs(3));
                w.event(input(b"hello"));
                w.settle();
                let at = format!("to_server {to_server}, cut {cut}, forgets {forgets}");
                assert!(w.end.is_none(), "{at}: {:?}", w.end);
                assert_eq!(w.s.typed(), b"hello", "{at}");
                let payloads = w.s.got.iter().filter(|g| g.0 == kind::INITIAL_PAYLOAD);
                assert_eq!(payloads.count(), 1, "{at}");
            }
        }
    }
}

#[test]
fn a_server_that_lost_the_session_never_gives_a_new_shell() {
    let mut w = World::up();
    w.s.known = false;
    w.cut();
    w.pass(Duration::from_secs(2));
    assert!(
        matches!(&w.end, Some(SessionEnd::Failed(t)) if t.contains("no longer has")),
        "{:?}",
        w.end
    );
    assert_eq!(w.s.got.len(), 0, "nothing was sent to the new client");

    let mut w = World::up();
    w.s.status = Some(status::INVALID_KEY);
    w.cut();
    w.pass(Duration::from_secs(2));
    assert!(
        matches!(&w.end, Some(SessionEnd::Failed(t)) if t.contains("no longer exists")),
        "{:?}",
        w.end
    );
}

#[test]
fn refusals_at_the_start_end_with_the_server_text_made_harmless() {
    for code in [status::INVALID_KEY, status::MISMATCHED_PROTOCOL] {
        let mut w = World::new();
        w.event(In::Tick(w.wall));
        w.connect();
        let m = Writer::new()
            .uint(1, code)
            .bytes(2, "bad\x1b[2J\u{202e}text".as_bytes())
            .finish();
        w.event(In::Received(wire::framed(&m)));
        let Some(SessionEnd::Failed(t)) = &w.end else {
            panic!("{:?}", w.end)
        };
        assert!(t.contains("bad[2Jtext"), "{t:?}");
    }
}

#[test]
fn an_answer_without_a_valid_proof_is_not_believed() {
    // A wrong proof.
    let mut w = World::new();
    w.event(In::Tick(w.wall));
    w.connect();
    let m = Writer::new().bytes(3, &CHALLENGE).finish();
    w.event(In::Received(wire::framed(&m)));
    let m = Writer::new()
        .uint(1, status::NEW_CLIENT)
        .bytes(5, &[0; 32])
        .finish();
    w.event(In::Received(wire::framed(&m)));
    assert_eq!(w.hangups, 1);
    assert_eq!(w.m.tx.count(), 0);
    assert!(w.end.is_none());

    // A v7 server that has proved itself with a valid challenge cannot later downgrade to no challenge.
    let mut w = World::up();
    w.cut();
    let before = w.hangups;
    w.now += Duration::from_millis(1100);
    w.event(In::Tick(w.wall));
    w.connect();
    let m = Writer::new().uint(1, status::RETURNING_CLIENT).finish();
    w.event(In::Received(wire::framed(&m)));
    assert_eq!(w.hangups, before + 1);
    assert!(w.end.is_none());
}

#[test]
fn a_version_6_server_works_and_its_end_is_a_close() {
    let mut w = World::new();
    w.s.version7 = false;
    w.pass(Duration::from_millis(300));
    w.event(input(b"ls"));
    w.cut();
    w.pass(Duration::from_secs(2));
    assert_eq!(w.s.typed(), b"ls");
    w.s.status = Some(status::INVALID_KEY);
    w.cut();
    w.pass(Duration::from_secs(2));
    assert_eq!(w.end, Some(SessionEnd::ClosedByRemote));
}

#[test]
fn a_damaged_packet_is_asked_for_again_and_three_end_the_session() {
    let mut w = World::up();
    w.s.output(b"fine");
    let last = w.s.to_client.len() - 1;
    w.s.to_client[last] ^= 1;
    w.settle();
    w.pass(Duration::from_secs(2));
    assert_eq!(w.output, b"fine");
    assert!(w.end.is_none());
    // One that stays damaged.
    w.s.output(b"never");
    w.s.to_client.clear();
    let n = w.s.sent.len() - 1;
    let end = w.s.sent[n].len() - 1;
    w.s.sent[n][end] ^= 1;
    for _ in 0..3 {
        w.cut();
        w.pass(Duration::from_secs(2));
    }
    assert!(
        matches!(&w.end, Some(SessionEnd::Failed(t)) if t.contains("verified")),
        "{:?}",
        w.end
    );
}

#[test]
fn the_backlog_follows_the_count_and_the_echo_empties_it() {
    let mut w = World::up();
    for i in 0..20 {
        w.event(input(format!("{i} ").as_bytes()));
    }
    w.settle();
    assert_eq!(w.m.base + w.m.backlog.len() as u64, w.m.tx.count());
    assert!(
        w.m.backlog.len() >= 22,
        "nothing says yet that the server has them"
    );
    w.pass(Duration::from_secs(6));
    assert_eq!(w.m.base + w.m.backlog.len() as u64, w.m.tx.count());
    assert_eq!(w.m.backlog.len(), 0);
    // A large paste is asked about at once, not at the next interval.
    w.event(input(&vec![b'p'; PING_AFTER]));
    assert_eq!(w.m.pings.len(), 1);
    w.settle();
    assert_eq!(w.m.backlog.len(), 0);
}

#[test]
fn silence_brings_a_reconnect_unless_the_view_is_what_stalls() {
    let mut w = World::up();
    w.pass(Duration::from_secs(60));
    assert_eq!(w.hangups, 0, "an idle server that answers is fine");
    // The server stops answering: bytes are held.
    let hold = |w: &mut World, time: u64| {
        for _ in 0..time * 10 {
            w.now += Duration::from_millis(100);
            w.wall += Duration::from_millis(100);
            w.event(In::Tick(w.wall));
        }
    };
    w.event(In::Paused(true));
    hold(&mut w, 30);
    assert_eq!(w.hangups, 0);
    w.event(In::Paused(false));
    hold(&mut w, 11);
    assert_eq!(w.hangups, 1);
    assert!(matches!(
        w.phases.last(),
        Some(LinkPhase::Reconnecting { attempt: 1, .. })
    ));
}

#[test]
fn after_a_sleep_the_connection_is_tested_at_once() {
    let mut w = World::up();
    w.pass(Duration::from_secs(1));
    let sealed = w.m.tx.count();
    w.now += Duration::from_millis(100);
    w.wall += Duration::from_secs(600);
    w.event(In::Tick(w.wall));
    assert_eq!(w.m.tx.count(), sealed + 1, "a keep-alive at once");
    // No answer within the short wait: a new connection.
    for _ in 0..35 {
        w.now += Duration::from_millis(100);
        w.wall += Duration::from_millis(100);
        w.event(In::Tick(w.wall));
    }
    assert_eq!(w.hangups, 1);
}

#[test]
fn a_restarted_server_resets_both_counts_and_says_what_may_be_gone() {
    let mut w = World::up();
    w.event(input(b"lost?"));
    w.cut();
    w.s.reset = Some(vec![5; 32]);
    w.event(input(b"queued"));
    w.pass(Duration::from_secs(2));
    assert_eq!(w.notices, [NoticeKind::TextMayBeMissing]);
    assert!(w.end.is_none(), "{:?}", w.end);
    // What was typed while away goes out once; what was sent before is not sent again.
    assert_eq!(w.s.typed(), b"queued");
    w.s.output(b"back");
    w.settle();
    assert_eq!(w.output, b"back");
    assert_eq!(w.m.base + w.m.backlog.len() as u64, w.m.tx.count());

    // The same salt again would be the same key and nonces: not taken.
    let sealed = w.m.tx.count();
    w.cut();
    w.now += Duration::from_secs(2);
    w.event(In::Tick(w.wall));
    w.connect();
    for _ in 0..8 {
        w.deliver(true, usize::MAX);
        w.deliver(false, usize::MAX);
    }
    assert_eq!(w.m.tx.count(), sealed);
    assert!(w.hangups >= 3);
}

#[test]
fn a_request_for_text_that_is_gone_ends_the_session() {
    let mut w = World::up();
    w.pass(Duration::from_secs(6));
    assert!(w.m.base > 0);
    w.cut();
    w.s.rx = Cipher::new(&KEY, Direction::ToServer);
    w.pass(Duration::from_secs(2));
    assert!(
        matches!(&w.end, Some(SessionEnd::Failed(t)) if t.contains("no longer be sent")),
        "{:?}",
        w.end
    );
}

#[test]
fn the_exit_status_ends_the_session_after_the_output() {
    let mut w = World::up();
    w.s.output(b"bye");
    let status = Writer::new().uint(1, 5).finish();
    w.s.send(kind::EXIT_STATUS, &status);
    w.settle();
    assert_eq!(w.output, b"bye");
    assert_eq!(w.end, Some(SessionEnd::Exited(5)));
}

#[test]
fn closing_ends_the_shell_or_says_that_it_may_run_on() {
    let killed = |w: &World| {
        w.s.got
            .iter()
            .filter(|g| g.0 == kind::TERMINAL_INFO && field_uint(&g.1, 6) == Some(1))
            .count()
    };
    // Confirmed.
    let mut w = World::up();
    w.event(In::Close);
    w.deliver(true, usize::MAX);
    assert_eq!(killed(&w), 1);
    w.s.send(kind::KEEP_ALIVE, wire::KILLED);
    w.settle();
    assert_eq!(w.end, Some(SessionEnd::ClosedLocally));
    assert!(w.notices.is_empty());
    assert!(matches!(w.phases.last(), Some(LinkPhase::Closing { .. })));
    // Not confirmed.
    let mut w = World::up();
    w.event(In::Close);
    w.pass(Duration::from_millis(1200));
    assert_eq!(w.end, Some(SessionEnd::ClosedLocally));
    assert_eq!(w.notices, [NoticeKind::ShellMayStillRun]);
    // While away: one more connection carries it.
    let mut w = World::up();
    w.cut();
    w.event(In::Close);
    w.pass(Duration::from_millis(300));
    assert_eq!(killed(&w), 1);
    // A version 6 server has no way.
    let mut w = World::new();
    w.s.version7 = false;
    w.pass(Duration::from_millis(300));
    w.event(In::Close);
    assert_eq!(w.end, Some(SessionEnd::ClosedLocally));
    assert_eq!(w.notices, [NoticeKind::ShellMayStillRun]);
    // Nothing was reached: nothing to say.
    let mut w = World::new();
    w.event(In::Close);
    assert_eq!(w.end, Some(SessionEnd::ClosedLocally));
    assert!(w.notices.is_empty());
}

#[test]
fn a_start_that_reaches_nobody_fails_with_the_address() {
    let mut w = World::new();
    for _ in 0..120 {
        w.now += Duration::from_millis(100);
        w.event(In::Tick(w.wall));
        if w.dialling {
            w.dialling = false;
            w.event(In::DialFailed(io::ErrorKind::ConnectionRefused));
        }
    }
    let Some(SessionEnd::Faulted { fault, why }) = &w.end else {
        panic!("{:?}", w.end)
    };
    assert_eq!(*fault, Fault::of(&io::ErrorKind::ConnectionRefused.into()));
    assert!(why.contains("127.0.0.1:2022"), "{why}");
}

#[test]
fn a_server_that_is_refusing_later_connections_is_tried_for_ever() {
    let mut w = World::up();
    w.cut();
    for _ in 0..3000 {
        w.now += Duration::from_millis(100);
        w.event(In::Tick(w.wall));
        if w.dialling {
            w.dialling = false;
            w.event(In::DialFailed(io::ErrorKind::ConnectionRefused));
        }
    }
    assert!(w.end.is_none());
    assert!(matches!(
        w.phases.last(),
        Some(LinkPhase::Reconnecting { attempt: 200.., .. })
    ));
    // And nothing typed is in any debug output.
    let shown = format!("{:?}", input(b"hunter2"));
    assert!(!shown.contains("hunter2"), "{shown}");
}

#[test]
fn short_pauses_of_the_view_do_not_put_the_keep_alive_off_for_ever() {
    // Steady output holds the view for a moment each time.
    let mut w = World::up();
    w.event(input(b"x"));
    for _ in 0..100 {
        w.event(In::Paused(true));
        w.now += Duration::from_millis(10);
        w.event(In::Paused(false));
        w.pass(Duration::from_millis(100));
    }
    assert!(w.m.backlog.is_empty(), "{}", w.m.backlog.len());
}

#[test]
fn a_server_that_answers_but_never_starts_the_shell_is_given_up_on() {
    let mut w = World::new();
    w.event(In::Tick(w.wall));
    w.connect();
    let m = Writer::new().bytes(3, &CHALLENGE).finish();
    w.event(In::Received(wire::framed(&m)));
    let proof = reset_proof(&KEY, ID, &CHALLENGE, status::NEW_CLIENT, false, &[]);
    let m = Writer::new()
        .uint(1, status::NEW_CLIENT)
        .bytes(5, &proof)
        .finish();
    w.event(In::Received(wire::framed(&m)));
    w.event(In::Lost);
    let mut ended = false;
    for _ in 0..400 {
        w.now += Duration::from_millis(100);
        w.wall += Duration::from_millis(100);
        let out = w.m.step(w.now, In::Tick(w.wall));
        ended |= out.iter().any(
            |o| matches!(o, Out::Finish(SessionEnd::Failed(why)) if why.contains("never started")),
        );
    }
    assert!(ended);
}

#[test]
fn unauthenticated_challenge_or_retry_later_does_not_poison_state() {
    // An unauthenticated 32-byte challenge followed by drop must NOT latch `challenges = true`,
    // so a subsequent real v6 server answer (no challenge) is still accepted.
    let mut w = World::new();
    w.event(In::Tick(w.wall));
    w.connect();
    let fake_challenge = Writer::new().bytes(3, &CHALLENGE).finish();
    w.event(In::Received(wire::framed(&fake_challenge)));
    w.event(In::Lost);
    assert!(!w.m.challenges, "challenge before proof must not latch");

    // RETRY_LATER must not latch `contacted = true` either.
    w.now += Duration::from_secs(2);
    w.event(In::Tick(w.wall));
    w.connect();
    let retry = Writer::new().uint(1, status::RETRY_LATER).finish();
    w.event(In::Received(wire::framed(&retry)));
    assert!(!w.m.contacted, "RETRY_LATER must not latch contacted");

    // A real v6 server now answers NEW_CLIENT without a challenge and succeeds.
    w.s.version7 = false;
    w.pass(Duration::from_secs(3));
    assert!(w.phases.contains(&LinkPhase::Connected));
}

#[test]
fn reset_catchup_with_packets_is_rejected_before_rekey() {
    let mut w = World::up();
    w.cut();
    w.now += Duration::from_secs(2);
    w.event(In::Tick(w.wall));
    w.connect();
    let m = Writer::new().bytes(3, &CHALLENGE).finish();
    w.event(In::Received(wire::framed(&m)));
    let salt = [42u8; 32];
    let proof = reset_proof(&KEY, ID, &CHALLENGE, status::RETURNING_CLIENT, true, &salt);
    let m = Writer::new()
        .uint(1, status::RETURNING_CLIENT)
        .uint(4, 1)
        .bytes(5, &proof)
        .bytes(6, &salt)
        .finish();
    w.event(In::Received(wire::framed(&m)));
    let seq = Writer::new().uint(1, 0).uint(2, 1).bytes(3, &salt).finish();
    w.event(In::Received(wire::framed(&seq)));
    // Server injects a packet inside a reset catch-up buffer: must drop connection instead of
    // decrypting under the pre-rekey cipher.
    let bogus = wire::catchup(std::iter::once(&[1u8, 0, 0, 0][..]));
    let out = w.m.step(w.now, In::Received(bogus));
    assert!(
        out.iter().any(|o| matches!(o, Out::HangUp)),
        "reset catchup carrying packets must hang up: {out:?}"
    );
}

#[test]
fn live_connection_drops_when_server_never_echoes_keepalive() {
    let mut w = World::up();
    let mut hung_up = false;
    // Server keeps sending non-keepalive heartbeats (type 254) so `heard` stays true,
    // but never echoes KEEP_ALIVE.
    for _ in 0..40 {
        w.now += Duration::from_secs(1);
        w.wall += Duration::from_secs(1);
        let hb = wire::packet(254, &w.s.tx.seal(&[]).unwrap());
        let _ = w.m.step(w.now, In::Received(wire::packet_frame(&hb)));
        let out = w.m.step(w.now, In::Tick(w.wall));
        if out.iter().any(|o| matches!(o, Out::HangUp)) {
            hung_up = true;
            break;
        }
    }
    assert!(
        hung_up,
        "connection must drop when keep-alives go unacknowledged despite other traffic"
    );
}
