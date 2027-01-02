//! The Mosh state synchronisation, as a machine without sockets, threads or clocks of its own: [`Machine::step`] takes
//! the time and one event and answers with what to do. [`Machine::next_deadline`] says when to call it again at the
//! latest.
//!
//! What we send are states of the user's input: state `n` is everything typed and every size up to some point. An
//! instruction carries the difference between two of them. The server acknowledges a number, and only then is the input
//! below it let go.
//!
//! * A new state goes as the difference from the acknowledged one while that fits one datagram, so any one datagram that
//!   arrives brings the server up to date. A larger paste goes as a chain of one-datagram steps, at most [`WINDOW`]
//!   bytes ahead of the acknowledgement.
//! * What is not acknowledged in time is sent again, starting from the acknowledged state.
//! * What we acknowledge is what the screen applied, whether or not it has been drawn.

use super::RemoteScreen;
use super::crypto::{Cipher, Side};
use super::wire::{self, Assembly, Instruction, NO_TIMESTAMP, Packet, SHUTDOWN, UserEvent};
use crate::resilient::{LinkPhase, SessionKey};
use crate::stream::SessionEnd;
use bytes::Bytes;
use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime};

/// Input bytes one instruction carries at most: with it the instruction fits one datagram.
const PIECE: u64 = 1024;
/// Input bytes sent and not yet acknowledged.
const WINDOW: u64 = 32 * 1024;
/// States sent and not yet acknowledged, before new input waits.
const MAX_STATES: usize = 256;
/// Wait this long after a key for more of them.
const COLLECT: Duration = Duration::from_millis(8);
const MIN_INTERVAL: Duration = Duration::from_millis(20);
const MAX_INTERVAL: Duration = Duration::from_millis(250);
const ACK_DELAY: Duration = Duration::from_millis(100);
const HEARTBEAT: Duration = Duration::from_secs(3);
const MIN_RTO: Duration = Duration::from_millis(50);
const MAX_RTO: Duration = Duration::from_secs(1);
/// Before the first measurement.
const FIRST_RTO: Duration = Duration::from_millis(250);
const NO_CONTACT: Duration = Duration::from_secs(6);
const NEW_SOCKET: Duration = Duration::from_secs(10);
/// A server nobody reached exits after a minute; after this long it will not answer any more.
const GIVE_UP: Duration = Duration::from_secs(65);
/// The wall clock ahead of the monotonic one by this much, or this long between two steps: the computer slept.
const SLEPT: Duration = Duration::from_secs(5);
const STALLED: Duration = Duration::from_secs(8);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(1);
/// Stay this long after acknowledging the server's end, in case the acknowledgement is lost.
const SERVER_END_LINGER: Duration = Duration::from_millis(500);
/// And this long when its last screen cannot be applied yet.
const SERVER_END_WAIT: Duration = Duration::from_secs(2);
const MAX_SIDE: u16 = 1000;
const MAX_CELLS: u32 = 300_000;

/// Input as the tests and the fuzzer give it.
impl Chunk for Bytes {
    fn data(&self) -> &Bytes {
        self
    }
}

/// A piece of input, kept until the server has it.
pub(crate) trait Chunk: Send {
    fn data(&self) -> &Bytes;
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Now {
    pub mono: Instant,
    pub wall: SystemTime,
}

pub(super) enum Event<C> {
    /// Only the time.
    Tick,
    Datagram(Vec<u8>),
    Input(C),
    Resize(u16, u16),
    Close,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    Send(Vec<u8>),
    /// Send from a new port from now on; keep reading the old one for a while.
    NewSocket,
    Phase(LinkPhase),
    /// Nothing follows.
    End(SessionEnd),
}

enum Item<C> {
    Keys(C),
    Resize(u16, u16),
}

impl<C: Chunk> Item<C> {
    fn len(&self) -> u64 {
        match self {
            Item::Keys(c) => c.data().len() as u64,
            Item::Resize(..) => 1,
        }
    }
}

/// A state we sent: its number, where in the input it ends, and when it was last sent.
#[derive(Clone, Copy)]
struct Sent {
    num: u64,
    end: u64,
    at: Instant,
}

/// The state the server is known to hold.
#[derive(Clone, Copy)]
struct Acked {
    num: u64,
    end: u64,
}

/// Which of the last 64 datagrams of the server have arrived.
#[derive(Default)]
struct Replay {
    highest: Option<u64>,
    seen: u64,
}

impl Replay {
    /// `None` for one seen before or too old to tell; `Some(true)` for the newest so far.
    fn accept(&mut self, seq: u64) -> Option<bool> {
        match self.highest {
            Some(h) if seq <= h => {
                let bit = 1u64.checked_shl(u32::try_from(h - seq).ok()?)?;
                (self.seen & bit == 0).then(|| {
                    self.seen |= bit;
                    false
                })
            }
            h => {
                let shift = h.map_or(64, |h| seq - h);
                self.seen = u32::try_from(shift)
                    .ok()
                    .and_then(|s| self.seen.checked_shl(s))
                    .unwrap_or(0)
                    | 1;
                self.highest = Some(seq);
                Some(true)
            }
        }
    }
}

enum Closing {
    No,
    /// We said that we are leaving and wait for the answer.
    Ours {
        deadline: Instant,
        resend: Instant,
    },
    /// The server said that it is done.
    Theirs {
        deadline: Instant,
    },
    Done,
}

pub(super) struct Machine<S, C> {
    cipher: Cipher,
    screen: S,
    started: Instant,
    last: Now,
    phase: LinkPhase,

    items: VecDeque<Item<C>>,
    /// Where `items[0]` begins, and where the last item ends.
    items_start: u64,
    total: u64,
    states: VecDeque<Sent>,
    acked: Acked,
    last_num: u64,
    /// Since when input has waited to be sent for the first time.
    input_since: Option<Instant>,

    last_send: Instant,
    last_data_send: Option<Instant>,
    ack_due: Option<Instant>,
    last_heard: Instant,
    last_socket: Instant,
    /// Smoothed round trip and its variation.
    rtt: Option<(Duration, Duration)>,
    /// The newest timestamp of the server, and when it came.
    server_time: Option<(u16, Instant)>,
    replay: Replay,
    assembly: Assembly,
    instruction: u64,
    closing: Closing,
    /// The server's last state, with the number that says it is closing, was applied: that is what we acknowledge.
    server_done: bool,
    dirty: bool,
    dropped: u64,
}

fn clamp_size(cols: u16, rows: u16) -> (u16, u16) {
    let cols = cols.clamp(1, MAX_SIDE);
    let most = (MAX_CELLS / u32::from(cols)).min(u32::from(MAX_SIDE)) as u16;
    (cols, rows.clamp(1, most))
}

impl<S: RemoteScreen, C: Chunk> Machine<S, C> {
    /// The first step, a [`Event::Tick`], says hello with the size.
    pub fn new(key: &SessionKey, screen: S, cols: u16, rows: u16, now: Now) -> Self {
        let (cols, rows) = clamp_size(cols, rows);
        Machine {
            cipher: Cipher::new(key, Side::Client),
            screen,
            started: now.mono,
            last: now,
            phase: LinkPhase::AwaitingFirstContact { since: now.mono },
            items: VecDeque::from([Item::Resize(cols, rows)]),
            items_start: 0,
            total: 1,
            states: VecDeque::new(),
            acked: Acked { num: 0, end: 0 },
            last_num: 0,
            input_since: now.mono.checked_sub(COLLECT).or(Some(now.mono)),
            last_send: now.mono,
            last_data_send: None,
            ack_due: None,
            last_heard: now.mono,
            last_socket: now.mono,
            rtt: None,
            server_time: None,
            replay: Replay::default(),
            assembly: Assembly::default(),
            instruction: 0,
            closing: Closing::No,
            server_done: false,
            dirty: false,
            dropped: 0,
        }
    }

    pub fn step(&mut self, now: Now, event: Event<C>) -> Vec<Action> {
        let mut out = Vec::new();
        if matches!(self.closing, Closing::Done) {
            return out;
        }
        self.wake(now);
        match event {
            Event::Tick => {}
            Event::Datagram(d) => self.receive(now.mono, &d, &mut out),
            Event::Input(c) => self.input(now.mono, c),
            Event::Resize(cols, rows) => self.resize(now.mono, cols, rows),
            Event::Close => self.close(now.mono, &mut out),
        }
        self.timers(now.mono, &mut out);
        self.flush(now.mono, &mut out);
        out
    }

    /// Something may have changed on the screen since the last [`Machine::take_output`].
    pub fn has_output(&self) -> bool {
        self.dirty
    }

    /// Call it only when the bytes can be delivered.
    pub fn take_output(&mut self) -> Option<Bytes> {
        self.dirty = false;
        self.screen.take_output()
    }

    /// Datagrams that were not authentic, or old, or not what they should be.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    // ---- time ----

    /// Notice that the computer slept: what was measured is stale, and the server should hear from us at once.
    fn wake(&mut self, now: Now) {
        let mono = now.mono.saturating_duration_since(self.last.mono);
        let wall = now.wall.duration_since(self.last.wall).unwrap_or_default();
        self.last = now;
        if wall > mono + SLEPT || mono > STALLED {
            self.rtt = None;
            self.ack_due = Some(now.mono);
            for s in &mut self.states {
                s.at = now.mono.checked_sub(MAX_RTO + ACK_DELAY).unwrap_or(s.at);
            }
        }
    }

    fn rto(&self) -> Duration {
        self.rtt
            .map_or(FIRST_RTO, |(s, v)| (s + 4 * v).clamp(MIN_RTO, MAX_RTO))
    }

    fn interval(&self) -> Duration {
        self.rtt.map_or(MIN_INTERVAL, |(s, _)| {
            (s / 2).clamp(MIN_INTERVAL, MAX_INTERVAL)
        })
    }

    fn sample(&mut self, r: Duration) {
        self.rtt = Some(match self.rtt {
            None => (r, r / 2),
            Some((s, v)) => ((s * 7 + r) / 8, (v * 3 + s.abs_diff(r)) / 4),
        });
    }

    fn stamp(&self, now: Instant) -> u16 {
        let t = now.saturating_duration_since(self.started).as_millis() as u16;
        if t == NO_TIMESTAMP { 0 } else { t }
    }

    // ---- input ----

    fn open(&self) -> bool {
        matches!(self.closing, Closing::No)
    }

    fn end_of_last(&self) -> u64 {
        self.states.back().map_or(self.acked.end, |s| s.end)
    }

    fn input(&mut self, now: Instant, c: C) {
        if !self.open() || c.data().is_empty() {
            return;
        }
        if self.total == self.end_of_last() {
            self.input_since = Some(now);
        }
        self.total += c.data().len() as u64;
        self.items.push_back(Item::Keys(c));
    }

    fn resize(&mut self, now: Instant, cols: u16, rows: u16) {
        if !self.open() {
            return;
        }
        // The emulator was resized with it, so what it shows is no longer known.
        self.screen.redraw();
        self.dirty = true;
        let (cols, rows) = clamp_size(cols, rows);
        let sent = self.end_of_last();
        // A size that was never sent is replaced: only the last one matters.
        if self.total > sent
            && let Some(Item::Resize(c, r)) = self.items.back_mut()
        {
            (*c, *r) = (cols, rows);
            return;
        }
        if self.total == sent {
            self.input_since = Some(now);
        }
        self.total += 1;
        self.items.push_back(Item::Resize(cols, rows));
    }

    /// The events between two places of the input.
    fn events(&self, from: u64, to: u64) -> Vec<UserEvent<'_>> {
        let mut at = self.items_start;
        let mut events = Vec::new();
        for item in &self.items {
            if at >= to {
                break;
            }
            let next = at + item.len();
            if next > from {
                events.push(match item {
                    Item::Keys(c) => UserEvent::Keys(
                        &c.data()[(from.max(at) - at) as usize..(to.min(next) - at) as usize],
                    ),
                    Item::Resize(cols, rows) => UserEvent::Resize(*cols, *rows),
                });
            }
            at = next;
        }
        events
    }

    // ---- sending ----

    /// One instruction, in as many datagrams as it needs.
    fn transmit(
        &mut self,
        now: Instant,
        base: Acked,
        new_num: u64,
        new_end: u64,
        out: &mut Vec<Action>,
    ) {
        let diff = wire::user_diff(self.events(base.end, new_end));
        let instruction = Instruction::new(
            base.num,
            new_num,
            if self.server_done {
                SHUTDOWN
            } else {
                self.screen.newest()
            },
            self.acked.num,
            diff,
        );
        let Ok(stream) = instruction.encode() else {
            return;
        };
        let reply = match self.server_time.take() {
            Some((t, at)) if now.saturating_duration_since(at) < MAX_RTO => {
                t.wrapping_add(now.saturating_duration_since(at).as_millis() as u16)
            }
            _ => NO_TIMESTAMP,
        };
        self.instruction += 1;
        let mut reply = Some(reply);
        for fragment in wire::fragments(self.instruction, &stream) {
            let packet = Packet {
                timestamp: self.stamp(now),
                reply: reply.take().unwrap_or(NO_TIMESTAMP),
                fragment,
            };
            match self.cipher.seal(&packet.encode()) {
                Ok(d) => out.push(Action::Send(d)),
                Err(_) => {
                    self.finish(
                        SessionEnd::Failed("the session has sent too much; start a new one".into()),
                        out,
                    );
                    return;
                }
            }
        }
        self.last_send = now;
        self.ack_due = None;
    }

    /// A new state that ends at `end`, which may be where the last one ends.
    fn send_state(&mut self, now: Instant, end: u64, out: &mut Vec<Action>) {
        // An empty state that nobody acknowledged is replaced, so that a silent server does not make the list grow.
        // Its number is not used again. An acknowledgement of it still covers everything before it.
        if end == self.end_of_last()
            && let Some(last) = self.states.back()
        {
            let before = self
                .states
                .len()
                .checked_sub(2)
                .map_or(self.acked.end, |i| self.states[i].end);
            if last.end == before {
                self.states.pop_back();
            }
        }
        let base = if end - self.acked.end <= PIECE {
            self.acked
        } else {
            self.states.back().map_or(self.acked, |s| Acked {
                num: s.num,
                end: s.end,
            })
        };
        self.last_num += 1;
        let num = self.last_num;
        self.states.push_back(Sent { num, end, at: now });
        self.transmit(now, base, num, end, out);
    }

    /// Input is waiting and there is room for it.
    fn can_send_input(&self) -> bool {
        let sent = self.end_of_last();
        self.total > sent && sent - self.acked.end < WINDOW && self.states.len() < MAX_STATES
    }

    fn input_due(&self) -> Option<Instant> {
        if !self.can_send_input() {
            return None;
        }
        let collected = self.input_since? + COLLECT;
        Some(match self.last_data_send {
            Some(t) => collected.max(t + self.interval()),
            None => collected,
        })
    }

    fn retransmit_due(&self) -> Option<Instant> {
        if self.end_of_last() == self.acked.end {
            return None;
        }
        Some(self.states.front()?.at + self.rto() + ACK_DELAY)
    }

    /// Everything not acknowledged again, from the acknowledged state, in as few datagrams as hold it.
    fn retransmit(&mut self, now: Instant, out: &mut Vec<Action>) {
        let mut base = self.acked;
        let mut i = 0;
        while i < self.states.len() && !matches!(self.closing, Closing::Done) {
            let mut j = i;
            while self
                .states
                .get(j + 1)
                .is_some_and(|s| s.end - base.end <= PIECE)
            {
                j += 1;
            }
            for s in self.states.range_mut(i..=j) {
                s.at = now;
            }
            let to = self.states[j];
            self.transmit(now, base, to.num, to.end, out);
            base = Acked {
                num: to.num,
                end: to.end,
            };
            i = j + 1;
        }
    }

    fn flush(&mut self, now: Instant, out: &mut Vec<Action>) {
        match self.closing {
            Closing::Done => return,
            Closing::Ours { deadline, resend } => {
                if now >= resend {
                    let next = now + self.rto().max(ACK_DELAY);
                    self.closing = Closing::Ours {
                        deadline,
                        resend: next,
                    };
                    let base = self.acked;
                    self.transmit(now, base, SHUTDOWN, base.end, out);
                }
                return;
            }
            // The server is done: nothing of ours matters to it but the acknowledgement, which `receive` sends.
            Closing::Theirs { .. } => return,
            Closing::No => {}
        }
        if self.retransmit_due().is_some_and(|t| now >= t) {
            self.retransmit(now, out);
        }
        if self.input_due().is_some_and(|t| now >= t) {
            while self.can_send_input() && !matches!(self.closing, Closing::Done) {
                let end = (self.end_of_last() + PIECE)
                    .min(self.total)
                    .min(self.acked.end + WINDOW);
                self.send_state(now, end, out);
            }
            self.last_data_send = Some(now);
            self.input_since = (self.total > self.end_of_last()).then_some(now);
        }
        let quiet = now >= self.last_send + HEARTBEAT;
        // The first words are the input above; a heartbeat before them would say nothing.
        if self.last_num > 0 && (quiet || self.ack_due.is_some_and(|t| now >= t)) {
            let end = self.end_of_last();
            self.send_state(now, end, out);
        }
    }

    // ---- receiving ----

    fn receive(&mut self, now: Instant, datagram: &[u8], out: &mut Vec<Action>) {
        let Some((newest, packet)) = self.cipher.open(datagram).and_then(|(seq, plain)| {
            let newest = self.replay.accept(seq)?;
            Some((newest, Packet::decode(&plain)?))
        }) else {
            self.dropped += 1;
            return;
        };
        self.last_heard = now;
        if matches!(
            self.phase,
            LinkPhase::AwaitingFirstContact { .. } | LinkPhase::NoContact { .. }
        ) && self.open()
        {
            self.set_phase(LinkPhase::Connected, out);
        }
        if newest {
            self.server_time = Some((packet.timestamp, now));
            if packet.reply != NO_TIMESTAMP {
                let r = self.stamp(now).wrapping_sub(packet.reply);
                // Anything else is an echo from before a sleep, or nonsense.
                if r < 10_000 {
                    self.sample(Duration::from_millis(r.into()));
                }
            }
        }
        let Some(stream) = self.assembly.add(packet.fragment) else {
            return;
        };
        let Some(i) = Instruction::decode(&stream).filter(|i| i.version == 2) else {
            self.dropped += 1;
            return;
        };
        self.acknowledged(i.ack_num);

        let mut applied = false;
        if i.new_num > i.old_num {
            applied = self.screen.apply(i.old_num, i.new_num, &i.diff);
            if applied {
                self.dirty = true;
                // An empty one needs no answer of its own: the next thing we send acknowledges it. Answering it would
                // make the server answer the answer.
                if !i.diff.is_empty() && self.ack_due.is_none() {
                    self.ack_due = Some(now + ACK_DELAY);
                }
            }
        }
        self.screen.throwaway(i.throwaway_num);

        let server_ends = i.new_num == SHUTDOWN && i.new_num > i.old_num;
        self.server_done |= server_ends && applied;
        match self.closing {
            Closing::Ours { .. } if i.ack_num == SHUTDOWN => {
                if server_ends {
                    self.answer_end(now, out);
                }
                self.finish(SessionEnd::ClosedLocally, out);
            }
            Closing::Ours { .. } if server_ends => self.answer_end(now, out),
            Closing::No if server_ends => {
                let wait = if applied {
                    SERVER_END_LINGER
                } else {
                    SERVER_END_WAIT
                };
                self.closing = Closing::Theirs {
                    deadline: now + wait,
                };
                self.answer_end(now, out);
            }
            Closing::Theirs { deadline } if server_ends => {
                if applied {
                    self.closing = Closing::Theirs {
                        deadline: deadline.min(now + SERVER_END_LINGER),
                    };
                }
                self.answer_end(now, out);
            }
            _ => {}
        }
    }

    /// Acknowledge at once what the server said last.
    fn answer_end(&mut self, now: Instant, out: &mut Vec<Action>) {
        let end = self.end_of_last();
        self.send_state(now, end, out);
    }

    fn acknowledged(&mut self, num: u64) {
        // A number we never used says nothing; SHUTDOWN is read by the caller.
        if num <= self.acked.num || num > self.last_num {
            return;
        }
        while let Some(s) = self.states.front().filter(|s| s.num <= num) {
            self.acked.end = s.end;
            self.states.pop_front();
        }
        self.acked.num = num;
        // Let go of the input that has arrived. This is what makes room for more.
        while let Some(item) = self.items.front() {
            let next = self.items_start + item.len();
            if next > self.acked.end {
                break;
            }
            self.items_start = next;
            self.items.pop_front();
        }
    }

    // ---- life ----

    fn set_phase(&mut self, phase: LinkPhase, out: &mut Vec<Action>) {
        if self.phase != phase {
            self.phase = phase.clone();
            out.push(Action::Phase(phase));
        }
    }

    fn finish(&mut self, end: SessionEnd, out: &mut Vec<Action>) {
        self.closing = Closing::Done;
        out.push(Action::End(end));
    }

    fn close(&mut self, now: Instant, out: &mut Vec<Action>) {
        match self.closing {
            Closing::No => {
                let deadline = now + SHUTDOWN_WAIT;
                self.closing = Closing::Ours {
                    deadline,
                    resend: now,
                };
                self.set_phase(LinkPhase::Closing { deadline }, out);
            }
            // The server is done already.
            Closing::Theirs { .. } => self.finish(SessionEnd::ClosedByRemote, out),
            Closing::Ours { .. } | Closing::Done => {}
        }
    }

    fn timers(&mut self, now: Instant, out: &mut Vec<Action>) {
        match self.closing {
            Closing::Done => return,
            Closing::Ours { deadline, .. } if now >= deadline => {
                return self.finish(SessionEnd::ClosedLocally, out);
            }
            Closing::Theirs { deadline } if now >= deadline => {
                return self.finish(SessionEnd::ClosedByRemote, out);
            }
            _ => {}
        }
        if !self.open() {
            return;
        }
        match self.phase {
            LinkPhase::AwaitingFirstContact { since } if now >= since + GIVE_UP => {
                return self.finish(SessionEnd::Failed("the server never answered".into()), out);
            }
            LinkPhase::Connected if now >= self.last_heard + NO_CONTACT => {
                let since = self.last_heard;
                self.set_phase(LinkPhase::NoContact { since }, out);
            }
            _ => {}
        }
        if now >= self.last_heard.max(self.last_socket) + NEW_SOCKET {
            self.last_socket = now;
            out.push(Action::NewSocket);
            // Let the server learn the new port at once.
            self.ack_due = Some(now);
        }
    }

    /// When [`Machine::step`] has something to do at the latest.
    pub fn next_deadline(&self) -> Instant {
        let mut at = self.last_send + HEARTBEAT;
        let mut also = |t: Option<Instant>| {
            if let Some(t) = t {
                at = at.min(t);
            }
        };
        match self.closing {
            Closing::Done => return self.last.mono + HEARTBEAT,
            Closing::Ours { deadline, resend } => return deadline.min(resend),
            Closing::Theirs { deadline } => return deadline,
            Closing::No => {
                also(match self.phase {
                    LinkPhase::AwaitingFirstContact { since } => Some(since + GIVE_UP),
                    LinkPhase::Connected => Some(self.last_heard + NO_CONTACT),
                    _ => None,
                });
                also(Some(self.last_heard.max(self.last_socket) + NEW_SOCKET));
            }
        }
        also(self.input_due());
        also(self.retransmit_due());
        also(self.ack_due);
        at
    }
}

#[cfg(test)]
mod tests;
