//! The client as a machine that is told what happened ([`In`]) and says what to do ([`Out`]), and the task that does it.
//!
//! What must change together is changed in one place:
//! * [`Cipher`] counts the packets of its direction, and only sealing or a successful opening raises the count, so the
//!   count is the nonce and the sequence number at once;
//! * [`Machine::seal`] is the only way to seal, and it puts the packet into `backlog` in the same call:
//!   `base + backlog.len() == tx.count()` always;
//! * a packet leaves the backlog only when an authenticated packet says that the server has it (the echo of a keep-alive
//!   that was sealed after it), never because of the unauthenticated sequence header of a reconnect.

use super::crypto::{Cipher, Direction, connect_proof, reset_proof_ok};
use super::wire::{self, CatchupStep, ConnectResponse, Incoming, SequenceHeader, kind, status};
use crate::resilient::handle::{Input, Port};
use crate::resilient::pb::{Reader, Writer};
use crate::resilient::{EtOptions, LinkPhase};
use crate::ssh::Untrusted;
use crate::stream::{Fault, Notice, NoticeKind, SessionEnd, SessionEvent};
use bytes::Bytes;
use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};
use tokio::net::TcpStream;
use zeroize::Zeroizing;

/// Between two tries to connect.
const RETRY: Duration = Duration::from_secs(1);
/// For the TCP connection and for each step of the handshake.
const STEP: Duration = Duration::from_secs(10);
/// Without an answer from the server at all, the start has failed.
const FIRST_CONTACT: Duration = Duration::from_secs(10);
const FIRST_SHELL: Duration = Duration::from_secs(30);
/// For the server to confirm that the session was ended.
const CLOSING: Duration = Duration::from_secs(1);
/// The wall clock ran this much ahead of the monotonic one: the computer slept.
const SLEPT: Duration = Duration::from_secs(5);
/// After a sleep, for the server to answer.
const WAKE: Duration = Duration::from_secs(3);
/// How long the server keeps a session that nobody comes back to, in seconds: 7 days.
const ORPHAN: u64 = 7 * 24 * 60 * 60;
/// Input per packet.
const CHUNK: usize = 16 * 1024;
/// Input after which a keep-alive is sent at once, so that what the server has received is known early.
const PING_AFTER: usize = 64 * 1024;
/// Packets that fail their tag, one connection after another, before the session is given up.
const MAX_BAD: u8 = 3;
/// Resets a session takes; a server that asks for more is not to be believed.
const MAX_RESETS: usize = 64;
/// Unacknowledged keep-alives before a connection is treated as stuck even while other packets arrive.
const MAX_UNACKED_PINGS: usize = 16;

#[derive(Debug)]
pub(super) enum In {
    Dialled,
    DialFailed(io::ErrorKind),
    Received(Vec<u8>),
    /// The socket is gone.
    Lost,
    Input(Input),
    Size(u16, u16),
    Close,
    /// The view is not taking output, so nothing is read and silence means nothing.
    Paused(bool),
    Tick(SystemTime),
}

impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the bytes.
        write!(f, "Input({} bytes)", self.data.len())
    }
}

#[derive(Debug)]
pub(super) enum Out {
    Dial,
    Send(Vec<u8>),
    HangUp,
    Output(Bytes),
    Notice(Notice),
    Phase(LinkPhase),
    /// The last one.
    Finish(SessionEnd),
}

/// Where the connection is.
enum Link {
    Down {
        retry_at: Instant,
    },
    Dialling {
        deadline: Instant,
    },
    /// The connect request is out.
    Asked {
        deadline: Instant,
    },
    /// Our proof is out.
    Proved {
        deadline: Instant,
        challenge: Vec<u8>,
    },
    /// Our sequence header is out.
    Sequenced {
        deadline: Instant,
        reset: Option<Vec<u8>>,
    },
    /// The server's catch-up is coming in.
    CatchingUp {
        deadline: Instant,
        reset: Option<Vec<u8>>,
        /// Packets the server has from us.
        from: u64,
        started: bool,
    },
    Live,
}

struct Sent {
    /// `encrypted ‖ type ‖ box`, sent again exactly as it is.
    packet: Vec<u8>,
    /// It carries typed text.
    typed: bool,
    /// The room the input takes until the server has all of it.
    _input: Option<Input>,
}

struct Closing {
    deadline: Instant,
    kill_sent: bool,
}

pub(super) struct Machine {
    id: String,
    passkey: Zeroizing<[u8; 32]>,
    env: Vec<(String, String)>,
    keepalive: Duration,
    size: (u16, u16),
    size_unsent: bool,

    tx: Cipher,
    rx: Cipher,
    backlog: VecDeque<Sent>,
    /// The sequence number of the front of the backlog.
    base: u64,
    /// For each keep-alive not yet echoed, the count of packets up to and with it.
    pings: VecDeque<u64>,
    /// Input that has not been sealed.
    queue: VecDeque<Input>,
    incoming: Incoming,
    link: Link,

    /// The server sends challenges (version 7), so an answer without one is not from it.
    challenges: bool,
    salts: Vec<Vec<u8>>,
    /// The server has answered a connect request.
    contacted: bool,
    /// An authentic packet has arrived: the session exists on the server.
    established: bool,
    /// The shell takes input.
    ready: bool,
    bad: u8,
    attempt: u32,
    lost_since: Option<Instant>,
    started: Instant,
    dial_error: io::ErrorKind,
    ping_at: Instant,
    /// Something authentic arrived since the last regular keep-alive.
    heard: bool,
    /// When the oldest unacknowledged keep-alive was sent on this live connection.
    ping_waiting_since: Option<Instant>,
    unpinged: usize,
    /// Since when nothing is read.
    paused_since: Option<Instant>,
    clock: Option<(Instant, SystemTime)>,
    closing: Option<Closing>,
    done: bool,
    out: Vec<Out>,
    /// For the text of a failed start.
    addr: SocketAddr,
}

impl Machine {
    pub fn new(o: EtOptions, now: Instant) -> Machine {
        let key = &o.creds.passkey;
        Machine {
            tx: Cipher::new(key, Direction::ToServer),
            rx: Cipher::new(key, Direction::ToClient),
            id: o.creds.id,
            passkey: o.creds.passkey,
            env: o.env,
            keepalive: o.keepalive.max(Duration::from_millis(100)),
            size: (o.cols, o.rows),
            size_unsent: true,
            backlog: VecDeque::new(),
            base: 0,
            pings: VecDeque::new(),
            queue: VecDeque::new(),
            incoming: Incoming::default(),
            link: Link::Down { retry_at: now },
            challenges: false,
            salts: Vec::new(),
            contacted: false,
            established: false,
            ready: false,
            bad: 0,
            attempt: 0,
            lost_since: None,
            started: now,
            dial_error: io::ErrorKind::TimedOut,
            ping_at: now,
            heard: true,
            ping_waiting_since: None,
            unpinged: 0,
            paused_since: None,
            clock: None,
            closing: None,
            done: false,
            out: Vec::new(),
            addr: o.addr,
        }
    }

    pub fn closing(&self) -> bool {
        self.closing.is_some()
    }

    pub fn step(&mut self, now: Instant, event: In) -> Vec<Out> {
        if !self.done {
            match event {
                In::Dialled => self.dialled(now),
                In::DialFailed(e) => {
                    self.dial_error = e;
                    self.lose(now);
                }
                In::Lost => self.lose(now),
                In::Received(bytes) => self.received(now, &bytes),
                In::Input(input) => {
                    self.queue.push_back(input);
                    self.flush(now);
                }
                In::Size(cols, rows) => {
                    self.size = (cols, rows);
                    self.size_unsent = true;
                    self.flush(now);
                }
                In::Close => self.close(now),
                In::Paused(true) => {
                    self.paused_since.get_or_insert(now);
                }
                In::Paused(false) => {
                    if let Some(since) = self.paused_since.take() {
                        self.postpone(now.saturating_duration_since(since));
                    }
                }
                In::Tick(wall) => self.tick(now, wall),
            }
        }
        std::mem::take(&mut self.out)
    }

    fn finish(&mut self, end: SessionEnd) {
        if !self.done {
            self.done = true;
            self.out.push(Out::HangUp);
            self.out.push(Out::Finish(end));
        }
    }

    fn fail(&mut self, why: impl Into<String>) {
        self.finish(SessionEnd::Failed(why.into()));
    }

    fn notice(&mut self, kind: NoticeKind, text: &str) {
        self.out.push(Out::Notice(Notice {
            kind,
            text: text.to_owned(),
        }));
    }

    fn phase(&mut self, phase: LinkPhase) {
        if self.closing.is_none() {
            self.out.push(Out::Phase(phase));
        }
    }

    /// Time in which nothing was read does not count against the server.
    fn postpone(&mut self, time: Duration) {
        self.ping_at += time;
        if let Some(since) = &mut self.ping_waiting_since {
            *since += time;
        }
        match &mut self.link {
            Link::Dialling { deadline }
            | Link::Asked { deadline }
            | Link::Proved { deadline, .. }
            | Link::Sequenced { deadline, .. }
            | Link::CatchingUp { deadline, .. } => *deadline += time,
            Link::Down { .. } | Link::Live => {}
        }
    }

    /// The connection is gone or no good: make another.
    fn lose(&mut self, now: Instant) {
        if matches!(self.link, Link::Down { .. }) {
            return;
        }
        self.out.push(Out::HangUp);
        self.incoming = Incoming::default();
        self.ping_waiting_since = None;
        // While closing there is no time to wait.
        let wait = if self.closing.is_some() {
            Duration::ZERO
        } else {
            RETRY
        };
        self.link = Link::Down {
            retry_at: now + wait,
        };
        if self.ready {
            let since = *self.lost_since.get_or_insert(now);
            self.phase(LinkPhase::Reconnecting {
                since,
                attempt: self.attempt.max(1),
            });
        }
    }

    fn dial(&mut self, now: Instant) {
        self.attempt = self.attempt.saturating_add(1);
        self.link = Link::Dialling {
            deadline: now + STEP,
        };
        self.out.push(Out::Dial);
        if self.ready {
            let since = *self.lost_since.get_or_insert(now);
            self.phase(LinkPhase::Reconnecting {
                since,
                attempt: self.attempt,
            });
        }
    }

    fn dialled(&mut self, now: Instant) {
        if !matches!(self.link, Link::Dialling { .. }) {
            return;
        }
        self.out.push(Out::Send(wire::connect_request(&self.id)));
        self.link = Link::Asked {
            deadline: now + STEP,
        };
    }

    fn received(&mut self, now: Instant, bytes: &[u8]) {
        if matches!(self.link, Link::Down { .. } | Link::Dialling { .. }) {
            return;
        }
        self.incoming.push(bytes);
        if let Link::CatchingUp { deadline, .. } = &mut self.link {
            *deadline = now + STEP;
        }
        while !self.done && self.next(now) {}
    }

    /// Take one thing out of what has arrived. False: nothing more to do until more arrives.
    fn next(&mut self, now: Instant) -> bool {
        match &mut self.link {
            Link::Down { .. } | Link::Dialling { .. } => false,
            Link::Asked { .. } | Link::Proved { .. } => {
                let message = match self.incoming.handshake() {
                    Ok(Some(m)) => m,
                    Ok(None) => return false,
                    Err(_) => return self.give_up_on_connection(now),
                };
                let Ok(response) = ConnectResponse::parse(&message) else {
                    return self.give_up_on_connection(now);
                };
                self.answer(now, response);
                true
            }
            Link::Sequenced { reset, .. } => {
                let reset = reset.clone();
                let message = match self.incoming.handshake() {
                    Ok(Some(m)) => m,
                    Ok(None) => return false,
                    Err(_) => return self.give_up_on_connection(now),
                };
                let Ok(header) = SequenceHeader::parse(&message) else {
                    return self.give_up_on_connection(now);
                };
                match &reset {
                    Some(salt) => {
                        if !header.reset || header.salt != *salt {
                            return self.give_up_on_connection(now);
                        }
                        self.out.push(Out::Send(wire::catchup(std::iter::empty())));
                    }
                    None => {
                        if header.reset || !header.salt.is_empty() {
                            return self.give_up_on_connection(now);
                        }
                        if !(self.base..=self.tx.count()).contains(&header.sequence) {
                            self.fail(
                                "The session was ended: the server asked for text that can no longer be sent again.",
                            );
                            return false;
                        }
                    }
                }
                self.link = Link::CatchingUp {
                    deadline: now + STEP,
                    reset,
                    from: header.sequence,
                    started: false,
                };
                true
            }
            Link::CatchingUp { started, reset, .. } => {
                let is_reset = reset.is_some();
                if !*started {
                    match self.incoming.catchup_start() {
                        Ok(true) => *started = true,
                        Ok(false) => return false,
                        Err(_) => return self.give_up_on_connection(now),
                    }
                }
                match self.incoming.catchup_next() {
                    Ok(CatchupStep::Packet(_)) if is_reset => self.give_up_on_connection(now),
                    Ok(CatchupStep::Packet(packet)) => {
                        self.packet(now, &packet);
                        true
                    }
                    Ok(CatchupStep::More) => false,
                    Ok(CatchupStep::Done) => {
                        self.caught_up(now);
                        true
                    }
                    Err(_) => self.give_up_on_connection(now),
                }
            }
            Link::Live => match self.incoming.packet() {
                Ok(Some(packet)) => {
                    self.packet(now, &packet);
                    true
                }
                Ok(None) => false,
                Err(_) => self.give_up_on_connection(now),
            },
        }
    }

    fn give_up_on_connection(&mut self, now: Instant) -> bool {
        self.lose(now);
        false
    }

    /// The server's answer to the connect request or to the proof.
    fn answer(&mut self, now: Instant, r: ConnectResponse) {
        let challenged = match &self.link {
            Link::Proved { challenge, .. } => Some(challenge.clone()),
            _ => None,
        };
        if challenged.is_none()
            && let Some(challenge) = &r.challenge
        {
            if challenge.len() != 32 {
                return self.lose(now);
            }
            let proof = connect_proof(&self.passkey, &self.id, challenge, false);
            self.out.push(Out::Send(wire::connect_auth(&proof)));
            self.link = Link::Proved {
                deadline: now + STEP,
                challenge: challenge.clone(),
            };
            return;
        }
        let Some(code) = r.status else {
            return self.lose(now);
        };
        let welcome = matches!(code, status::NEW_CLIENT | status::RETURNING_CLIENT);
        let reset = match &challenged {
            Some(challenge) => {
                if welcome {
                    if !reset_proof_ok(
                        &self.passkey,
                        &self.id,
                        challenge,
                        code,
                        r.reset,
                        &r.salt,
                        &r.proof,
                    ) {
                        return self.lose(now);
                    }
                    // The server proved it holds the passkey: never accept an unchallenged answer later.
                    self.challenges = true;
                }
                welcome && r.reset
            }
            // No challenge: a version 6 server, whose answers carry no proof; it knows no reset. A server that has
            // sent an authenticated challenge before does not stop doing so.
            None if welcome && self.challenges => return self.lose(now),
            None => false,
        };
        let error = Untrusted::line(&r.error, 200);
        match code {
            status::NEW_CLIENT if !self.established => {
                self.contacted = true;
                // Nothing from the server was ever read, so what was sent, if anything, is sent again as it was.
                self.link = Link::Live;
                for sent in &self.backlog {
                    self.out.push(Out::Send(wire::packet_frame(&sent.packet)));
                }
                self.live(now);
            }
            status::NEW_CLIENT => {
                self.contacted = true;
                self.fail(
                    "The server no longer has this session. It was not replaced with a new one.",
                );
            }
            status::RETURNING_CLIENT => {
                let salt = reset.then_some(r.salt);
                if let Some(salt) = &salt
                    && (salt.len() != 32
                        || self.salts.contains(salt)
                        || self.salts.len() >= MAX_RESETS)
                {
                    // A salt used before would mean the same key and the same nonces again.
                    return self.lose(now);
                }
                self.contacted = true;
                let sequence = if salt.is_some() { 0 } else { self.rx.count() };
                self.out
                    .push(Out::Send(wire::sequence_header(sequence, salt.as_deref())));
                self.link = Link::Sequenced {
                    deadline: now + STEP,
                    reset: salt,
                };
            }
            status::INVALID_KEY if self.closing.as_ref().is_some_and(|c| c.kill_sent) => {
                self.contacted = true;
                self.finish(SessionEnd::ClosedLocally);
            }
            // A version 6 server sends no exit status: this is how its shell's end looks.
            status::INVALID_KEY if self.established && !self.challenges => {
                self.contacted = true;
                self.finish(SessionEnd::ClosedByRemote);
            }
            status::INVALID_KEY if self.established => {
                self.contacted = true;
                self.fail("The session no longer exists on the server.");
            }
            status::INVALID_KEY => {
                self.contacted = true;
                self.fail(format!(
                    "The Eternal Terminal server refused this session: {}",
                    error.as_str()
                ));
            }
            status::MISMATCHED_PROTOCOL => {
                self.contacted = true;
                self.fail(format!(
                    "This server speaks another version of Eternal Terminal: {}",
                    error.as_str()
                ));
            }
            status::RETRY_LATER => self.lose(now),
            _ => self.lose(now),
        }
    }

    /// Both catch-ups have been exchanged, or are about to be.
    fn caught_up(&mut self, now: Instant) {
        let Link::CatchingUp { reset, from, .. } = std::mem::replace(&mut self.link, Link::Live)
        else {
            return;
        };
        match reset {
            None => {
                // The range was checked when the header came, and nothing leaves the backlog before it.
                let skip = usize::try_from(from.saturating_sub(self.base)).unwrap_or(usize::MAX);
                let again = self.backlog.iter().skip(skip);
                self.out
                    .push(Out::Send(wire::catchup(again.map(|s| s.packet.as_slice()))));
            }
            Some(salt) => {
                let typed = self.backlog.iter().any(|s| s.typed);
                self.tx.rekey(&salt);
                self.rx.rekey(&salt);
                self.salts.push(salt);
                self.backlog.clear();
                self.base = 0;
                self.pings.clear();
                self.ping_waiting_since = None;
                self.unpinged = 0;
                self.established = true;
                self.ready = true;
                self.size_unsent = true;
                self.notice(
                    NoticeKind::TextMayBeMissing,
                    if typed {
                        "The server was restarted. Some output may be missing, and the last keys typed may not have arrived."
                    } else {
                        "The server was restarted. Some output may be missing."
                    },
                );
            }
        }
        self.live(now);
    }

    /// The connection carries packets now. `link` is already [`Link::Live`].
    fn live(&mut self, now: Instant) {
        self.attempt = 0;
        self.lost_since = None;
        self.heard = true;
        self.ping_waiting_since = (!self.pings.is_empty()).then_some(now);
        // Before the shell is ready, the answer to the first packet gets the time of a handshake step.
        self.ping_at = now + if self.ready { self.keepalive } else { STEP };
        if self.tx.count() == 0 && !self.established {
            let mut payload = Writer::new();
            payload.uint(1, 0);
            for (name, value) in &self.env {
                let entry = Writer::new()
                    .bytes(1, name.as_bytes())
                    .bytes(2, value.as_bytes())
                    .finish();
                payload.bytes(3, &entry);
            }
            let payload = payload.uint(6, 1).uint(8, ORPHAN).finish();
            self.seal(kind::INITIAL_PAYLOAD, &payload, false, None);
        }
        if self.ready {
            self.phase(LinkPhase::Connected);
            self.flush(now);
            self.kill();
        }
    }

    fn seal(&mut self, kind: u8, plain: &[u8], typed: bool, input: Option<Input>) {
        let Some(boxed) = self.tx.seal(plain) else {
            return self.fail("The session was ended: it has sent all that one key may protect.");
        };
        let packet = wire::packet(kind, &boxed);
        if matches!(self.link, Link::Live) {
            self.out.push(Out::Send(wire::packet_frame(&packet)));
        }
        self.backlog.push_back(Sent {
            packet,
            typed,
            _input: input,
        });
    }

    fn ping(&mut self, now: Instant) {
        self.seal(kind::KEEP_ALIVE, &[], false, None);
        self.pings.push_back(self.tx.count());
        self.ping_waiting_since.get_or_insert(now);
        self.unpinged = 0;
    }

    fn terminal_info(&self) -> Writer {
        let mut w = Writer::new();
        w.uint(2, self.size.1.into())
            .uint(3, self.size.0.into())
            .uint(4, 0)
            .uint(5, 0);
        w
    }

    /// Seal what waits, if the shell can take it.
    fn flush(&mut self, now: Instant) {
        if !matches!(self.link, Link::Live) || !self.ready || self.closing.is_some() {
            return;
        }
        if std::mem::take(&mut self.size_unsent) {
            let info = self.terminal_info().finish();
            self.seal(kind::TERMINAL_INFO, &info, false, None);
        }
        while let Some(input) = self.queue.pop_front() {
            let data = input.data.clone();
            let mut input = Some(input);
            let mut chunks = data.chunks(CHUNK).peekable();
            while let Some(chunk) = chunks.next() {
                let message = Writer::new().bytes(1, chunk).finish();
                let last = chunks.peek().is_none();
                let hold = if last { input.take() } else { None };
                self.seal(kind::TERMINAL_BUFFER, &message, true, hold);
                self.unpinged += chunk.len();
            }
            if self.unpinged >= PING_AFTER {
                self.ping(now);
            }
        }
    }

    /// The server has the packets before sequence number `upto`.
    fn forget(&mut self, upto: u64) {
        while self.base < upto && self.backlog.pop_front().is_some() {
            self.base += 1;
        }
    }

    fn packet(&mut self, now: Instant, packet: &[u8]) {
        let Ok((kind, boxed)) = wire::open_packet(packet) else {
            return self.lose(now);
        };
        let Some(plain) = self.rx.open(boxed) else {
            self.bad += 1;
            if self.bad >= MAX_BAD {
                return self.fail(
                    "The session was ended: what arrives from the server cannot be verified.",
                );
            }
            return self.lose(now);
        };
        self.bad = 0;
        self.heard = true;
        self.established = true;
        match kind {
            kind::KEEP_ALIVE if plain == wire::KILLED => {
                if self.closing.is_some() {
                    self.finish(SessionEnd::ClosedLocally);
                }
            }
            kind::KEEP_ALIVE => {
                if let Some(upto) = self.pings.pop_front() {
                    self.forget(upto);
                }
                if self.pings.is_empty() {
                    self.ping_waiting_since = None;
                } else {
                    self.ping_waiting_since = Some(now);
                }
            }
            kind::TERMINAL_BUFFER => {
                if let Some(bytes) = field_bytes(&plain, 1)
                    && self.closing.is_none()
                {
                    self.out.push(Out::Output(Bytes::copy_from_slice(bytes)));
                }
            }
            kind::EXIT_STATUS => {
                let code = field_uint(&plain, 1).unwrap_or(0);
                if self.closing.is_some() {
                    self.finish(SessionEnd::ClosedLocally);
                } else {
                    // An int32 on the wire.
                    self.finish(SessionEnd::Exited(code as i32));
                }
            }
            kind::INITIAL_RESPONSE if !self.ready => {
                let error = field_bytes(&plain, 1).unwrap_or_default();
                if !error.is_empty() {
                    let error = Untrusted::line(&String::from_utf8_lossy(error), 200);
                    return self.fail(format!(
                        "The Eternal Terminal server could not start the shell: {}",
                        error.as_str()
                    ));
                }
                self.ready = true;
                self.ping_at = now + self.keepalive;
                self.phase(LinkPhase::Connected);
                self.flush(now);
                self.kill();
            }
            _ => {}
        }
    }

    /// End the shell, when closing asked for it and the connection can carry it.
    fn kill(&mut self) {
        if !matches!(self.link, Link::Live) || !self.ready {
            return;
        }
        if self.closing.as_ref().is_none_or(|c| c.kill_sent) {
            return;
        }
        let mut info = self.terminal_info();
        let info = info.uint(6, 1).uint(7, 1).finish();
        self.seal(kind::TERMINAL_INFO, &info, false, None);
        if let Some(closing) = &mut self.closing {
            closing.kill_sent = true;
        }
    }

    fn close(&mut self, now: Instant) {
        if self.closing.is_some() {
            return;
        }
        let deadline = now + CLOSING;
        self.phase(LinkPhase::Closing { deadline });
        self.closing = Some(Closing {
            deadline,
            kill_sent: false,
        });
        if !self.contacted {
            return self.finish(SessionEnd::ClosedLocally);
        }
        if !self.challenges {
            self.notice(
                NoticeKind::ShellMayStillRun,
                "This version of Eternal Terminal cannot end a session from here. The shell on the server may keep running.",
            );
            return self.finish(SessionEnd::ClosedLocally);
        }
        if let Link::Down { retry_at } = &mut self.link {
            *retry_at = now;
        }
        self.kill();
    }

    fn tick(&mut self, now: Instant, wall: SystemTime) {
        let slept = self
            .clock
            .replace((now, wall))
            .is_some_and(|(then, before)| {
                let ran = wall.duration_since(before).unwrap_or_default();
                ran > now.saturating_duration_since(then) + SLEPT
            });
        if self.closing.as_ref().is_some_and(|c| now >= c.deadline) {
            self.notice(
                NoticeKind::ShellMayStillRun,
                "The server did not confirm the end of the session. The shell on it may keep running.",
            );
            return self.finish(SessionEnd::ClosedLocally);
        }
        // A server that answers but never gets as far as the shell: retrying for ever would show only "connecting".
        if self.contacted && !self.ready && now >= self.started + FIRST_SHELL {
            return self.fail("The Eternal Terminal server answered but never started the shell.");
        }
        if !self.contacted && now >= self.started + FIRST_CONTACT {
            let e = io::Error::new(
                self.dial_error,
                format!(
                    "no answer from the Eternal Terminal server on TCP {}; a firewall may block the port",
                    self.addr
                ),
            );
            return self.finish(SessionEnd::Faulted {
                fault: Fault::of(&e),
                why: e.to_string(),
            });
        }
        if slept && self.ready {
            match &mut self.link {
                Link::Live => {
                    self.ping(now);
                    self.heard = false;
                    self.ping_at = now + WAKE;
                    return;
                }
                Link::Down { retry_at } => *retry_at = now,
                _ => return self.lose(now),
            }
        }
        match self.link {
            Link::Down { retry_at } if now >= retry_at => self.dial(now),
            Link::Down { .. } => {}
            Link::Dialling { deadline }
            | Link::Asked { deadline }
            | Link::Proved { deadline, .. }
            | Link::Sequenced { deadline, .. }
            | Link::CatchingUp { deadline, .. } => {
                if now >= deadline && self.paused_since.is_none() {
                    self.lose(now);
                }
            }
            Link::Live => {
                let ping_stalled = self.pings.len() >= MAX_UNACKED_PINGS
                    || self.ping_waiting_since.is_some_and(|since| {
                        now.saturating_duration_since(since) >= self.keepalive * 3
                    });
                if self.paused_since.is_some() {
                } else if ping_stalled {
                    self.lose(now);
                } else if now < self.ping_at {
                } else if !self.heard || !self.ready {
                    self.lose(now);
                } else {
                    self.ping(now);
                    self.heard = false;
                    self.ping_at = now + self.keepalive;
                }
            }
        }
    }
}

fn field_bytes(message: &[u8], number: u32) -> Option<&[u8]> {
    Reader::new(message)
        .map_while(Result::ok)
        .find(|(n, _)| *n == number)
        .and_then(|(_, v)| v.bytes().ok())
}

fn field_uint(message: &[u8], number: u32) -> Option<u64> {
    Reader::new(message)
        .map_while(Result::ok)
        .find(|(n, _)| *n == number)
        .and_then(|(_, v)| v.uint().ok())
}

type Dialing = std::pin::Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send>>;

/// What waits for room in the event channel, in order.
enum Item {
    Event(SessionEvent),
    Phase(LinkPhase),
}

/// Runs the machine: its socket, its clock and the session's handle.
pub(super) async fn run(addr: SocketAddr, mut machine: Machine, mut port: Port) {
    let mut socket: Option<TcpStream> = None;
    let mut dialling: Option<Dialing> = None;
    let mut unsent: Vec<u8> = Vec::new();
    let mut pending: VecDeque<Item> = VecDeque::new();
    let mut end = None;
    let mut paused = false;
    let mut close_seen = false;
    let mut close = Box::pin(port.close_signal());
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut buf = vec![0; 32 * 1024];
    let mut size_open = true;

    while end.is_none() {
        // While the view is behind, nothing is read. After closing, output is thrown away, so that the server's
        // confirmation is read.
        if machine.closing() {
            pending.retain(|i| !matches!(i, Item::Event(SessionEvent::Data(_))));
        }
        let mut outs = Vec::new();
        let blocked = !pending.is_empty() && !machine.closing();
        if blocked != paused {
            paused = blocked;
            outs = machine.step(Instant::now(), In::Paused(blocked));
        }
        if outs.is_empty() {
            let event = tokio::select! {
                _ = &mut close, if !close_seen => {
                    close_seen = true;
                    Some(In::Close)
                }
                result = async { match &mut dialling {
                    Some(d) => d.await,
                    None => std::future::pending().await,
                }}, if dialling.is_some() => {
                    dialling = None;
                    match result {
                        Ok(s) => {
                            let _ = s.set_nodelay(true);
                            socket = Some(s);
                            Some(In::Dialled)
                        }
                        Err(e) => Some(In::DialFailed(e.kind())),
                    }
                }
                permit = port.out.reserve(), if !pending.is_empty() => {
                    match (permit, pending.pop_front()) {
                        (Ok(permit), Some(Item::Event(e))) => permit.send(e),
                        (Ok(permit), Some(Item::Phase(p))) => {
                            drop(permit);
                            port.set_phase(p).await;
                        }
                        // Nobody listens: the close signal ends the session.
                        _ => pending.clear(),
                    }
                    None
                }
                ready = async { match &socket {
                    Some(s) => s.writable().await,
                    None => std::future::pending().await,
                }}, if !unsent.is_empty() && socket.is_some() => {
                    match (ready, &socket) {
                        (Ok(()), Some(s)) => match s.try_write(&unsent) {
                            Ok(n) => {
                                unsent.drain(..n);
                                None
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
                            Err(_) => Some(In::Lost),
                        },
                        _ => Some(In::Lost),
                    }
                }
                ready = async { match &socket {
                    Some(s) => s.readable().await,
                    None => std::future::pending().await,
                }}, if !blocked && socket.is_some() => {
                    match (ready, &socket) {
                        (Ok(()), Some(s)) => match s.try_read(&mut buf) {
                            Ok(0) => Some(In::Lost),
                            Ok(n) => Some(In::Received(buf[..n].to_vec())),
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
                            Err(_) => Some(In::Lost),
                        },
                        _ => Some(In::Lost),
                    }
                }
                input = port.input.recv(), if !machine.closing() => match input {
                    Some(input) => Some(In::Input(input)),
                    // The handle is gone, which the close signal says too.
                    None => Some(In::Close),
                },
                changed = port.size.changed(), if size_open => match changed {
                    Ok(()) => {
                        let (cols, rows) = *port.size.borrow_and_update();
                        Some(In::Size(cols, rows))
                    }
                    Err(_) => {
                        size_open = false;
                        None
                    }
                },
                _ = tick.tick() => Some(In::Tick(SystemTime::now())),
            };
            if let Some(event) = event {
                outs = machine.step(Instant::now(), event);
            }
        }
        for out in outs {
            match out {
                Out::Dial => dialling = Some(Box::pin(TcpStream::connect(addr))),
                Out::Send(bytes) => unsent.extend_from_slice(&bytes),
                Out::HangUp => {
                    socket = None;
                    dialling = None;
                    unsent.clear();
                }
                Out::Output(b) => pending.push_back(Item::Event(SessionEvent::Data(b))),
                Out::Notice(n) => pending.push_back(Item::Event(SessionEvent::Notice(n))),
                Out::Phase(p) => pending.push_back(Item::Phase(p)),
                Out::Finish(e) => end = Some(e),
            }
        }
    }
    drop(close);
    // The last output and notices, then the end. A view that no longer takes them does not hold the task.
    let deliver = async {
        for item in pending {
            match item {
                Item::Event(e) => {
                    let _ = port.out.send(e).await;
                }
                Item::Phase(p) => port.set_phase(p).await,
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), deliver).await;
    if let Some(end) = end {
        let _ = tokio::time::timeout(Duration::from_secs(5), port.finish(end)).await;
    }
}

/// The machine fed with whatever a server without the key may send, over and over reconnecting.
pub(super) fn fuzz(data: &[u8], piece: usize) {
    let mut now = Instant::now();
    let mut wall = SystemTime::now();
    let mut machine = Machine::new(
        EtOptions {
            addr: ([127, 0, 0, 1], 2022).into(),
            creds: crate::resilient::EtCredentials {
                id: "fuzzfuzzfuzzfuzz".into(),
                passkey: Zeroizing::new([7; 32]),
            },
            cols: 80,
            rows: 24,
            env: Vec::new(),
            keepalive: Duration::from_secs(5),
        },
        now,
    );
    for chunk in data.chunks(piece).take(2000) {
        let step = Duration::from_millis(u64::from(chunk[0]) * 20);
        now += step;
        wall += step;
        machine.step(now, In::Tick(wall));
        machine.step(now, In::Dialled);
        machine.step(now, In::Received(chunk.to_vec()));
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
