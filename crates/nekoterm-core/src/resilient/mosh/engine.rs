//! The task around [`sync::Machine`]: sockets, the clock and the channels of the session handle.

use super::RemoteScreen;
use super::sync::{Action, Chunk, Event, Machine, Now};
use crate::resilient::handle::{self, Input, Port};
use crate::resilient::{LinkPhase, MoshOptions};
use crate::stream::{Fault, SessionEnd, SessionEvent, SessionKind, SessionPair, failed};
use bytes::Bytes;
use std::collections::VecDeque;
use std::future::pending;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant, SystemTime};
use tokio::net::UdpSocket;
use tokio::time::sleep_until;

/// Room for a datagram. A larger one is cut, fails its tag and is dropped.
const BUFFER: usize = 2048;
/// An old socket is read this long after a new one takes over.
const OLD_SOCKET: Duration = Duration::from_secs(10);
/// After a socket error, do not ask it again for this long.
const SOCKET_PAUSE: Duration = Duration::from_millis(100);

impl Chunk for Input {
    fn data(&self) -> &Bytes {
        &self.data
    }
}

pub(super) fn spawn<S: RemoteScreen + 'static>(o: MoshOptions, screen: S) -> SessionPair {
    let runtime = match crate::ssh::runtime::handle() {
        Ok(runtime) => runtime,
        Err(e) => return failed(SessionKind::Mosh, e.to_string()),
    };
    let (pair, port) = handle::pair(SessionKind::Mosh, o.cols, o.rows);
    runtime.spawn(run(o, screen, port));
    pair
}

/// A socket the server can answer, on a port of its own. Not connected, so that the source address follows the network.
fn bind(server: SocketAddr) -> io::Result<UdpSocket> {
    let any: SocketAddr = match server {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = std::net::UdpSocket::bind(any)?;
    socket.set_nonblocking(true)?;
    crate::platform::quiet_udp(&socket)?;
    UdpSocket::from_std(socket)
}

/// One socket being read. An error pauses it: it says nothing about the session, which goes on as long as the server
/// can be reached some time.
struct Reader {
    socket: UdpSocket,
    buffer: Box<[u8; BUFFER]>,
    paused: Option<Instant>,
}

impl Reader {
    fn new(socket: UdpSocket) -> Self {
        Reader {
            socket,
            buffer: Box::new([0; BUFFER]),
            paused: None,
        }
    }

    async fn receive(&mut self) -> Vec<u8> {
        loop {
            if let Some(until) = self.paused {
                sleep_until(until.into()).await;
                self.paused = None;
            }
            match self.socket.recv_from(&mut self.buffer[..]).await {
                Ok((n, _)) => return self.buffer[..n].to_vec(),
                Err(_) => self.paused = Some(Instant::now() + SOCKET_PAUSE),
            }
        }
    }
}

async fn receive_on(reader: Option<&mut Reader>) -> Vec<u8> {
    match reader {
        Some(r) => r.receive().await,
        None => pending().await,
    }
}

fn now() -> Now {
    Now {
        mono: Instant::now(),
        wall: SystemTime::now(),
    }
}

struct Engine<S> {
    machine: Machine<S, Input>,
    server: SocketAddr,
    current: Reader,
    old: Option<(Reader, Instant)>,
    /// Phases to publish. Publishing waits until the events have room, so that the session goes on while the view is
    /// busy.
    phases: VecDeque<LinkPhase>,
    end: Option<SessionEnd>,
}

impl<S: RemoteScreen> Engine<S> {
    async fn step(&mut self, event: Event<Input>) {
        for action in self.machine.step(now(), event) {
            match action {
                // A datagram that cannot be sent is a datagram lost: the network may come back.
                Action::Send(d) => {
                    let _ = self.current.socket.send_to(&d, self.server).await;
                }
                Action::NewSocket => {
                    // Without a network there may be none to have; the old one goes on.
                    if let Ok(socket) = bind(self.server) {
                        let before = std::mem::replace(&mut self.current, Reader::new(socket));
                        self.old = Some((before, Instant::now() + OLD_SOCKET));
                    }
                }
                Action::Phase(p) => self.phases.push_back(p),
                Action::End(end) => self.end = Some(end),
            }
        }
    }
}

/// Publish one queued phase. The caller has reserved room for it (two slots for first contact).
async fn publish_one(port: &Port, phases: &mut VecDeque<LinkPhase>) {
    if let Some(p) = phases.pop_front() {
        port.set_phase(p).await;
    }
}

/// Publish any remaining phases at teardown.
async fn publish_all(port: &Port, phases: &mut VecDeque<LinkPhase>) {
    while let Some(p) = phases.pop_front() {
        port.set_phase(p).await;
    }
}

/// What woke the task.
enum Woke {
    Event(Event<Input>),
    /// The events have room.
    Room,
    /// Nobody reads the events any more, or nothing more can come from the handle.
    ListenerGone,
    InputGone,
    SizeGone,
}

async fn run<S: RemoteScreen>(o: MoshOptions, screen: S, mut port: Port) {
    let socket = match bind(o.addr) {
        Ok(s) => s,
        Err(e) => {
            let fault = Fault::of(&e);
            let why = format!("could not open a UDP port: {e}");
            return port.finish(SessionEnd::Faulted { fault, why }).await;
        }
    };
    let (cols, rows) = *port.size.borrow_and_update();
    let mut engine = Engine {
        machine: Machine::new(&o.key, screen, cols, rows, now()),
        server: o.addr,
        current: Reader::new(socket),
        old: None,
        phases: VecDeque::new(),
        end: None,
    };
    drop(o);
    let close = port.close_signal();
    tokio::pin!(close);
    let out = port.out.clone();
    let (mut closed, mut listening, mut typing, mut sizing) = (false, true, true, true);
    engine.step(Event::Tick).await;

    while engine.end.is_none() {
        if engine
            .old
            .as_ref()
            .is_some_and(|(_, until)| *until <= Instant::now())
        {
            engine.old = None;
        }
        let deadline = engine.machine.next_deadline();
        let phases = !engine.phases.is_empty();
        let output = engine.machine.has_output();
        let woke = tokio::select! {
            _ = &mut close, if !closed => {
                closed = true;
                Woke::Event(Event::Close)
            }
            input = port.input.recv(), if typing => {
                input.map_or(Woke::InputGone, |i| Woke::Event(Event::Input(i)))
            }
            changed = port.size.changed(), if sizing => match changed {
                Ok(()) => {
                    let (cols, rows) = *port.size.borrow_and_update();
                    Woke::Event(Event::Resize(cols, rows))
                }
                Err(_) => Woke::SizeGone,
            },
            d = engine.current.receive() => Woke::Event(Event::Datagram(d)),
            d = receive_on(engine.old.as_mut().map(|o| &mut o.0)) => Woke::Event(Event::Datagram(d)),
            // Two events for the first phase: connected, and the link.
            room = out.reserve_many(if phases { 2 } else { 1 }), if listening && (phases || output) => {
                match room {
                    Ok(mut permits) => {
                        // Phases first, and the screen only once they are out, so that no output comes before
                        // "connected".
                        if !phases
                            && let Some(data) = engine.machine.take_output()
                            && let Some(permit) = permits.next()
                        {
                            permit.send(SessionEvent::Data(data));
                        }
                        Woke::Room
                    }
                    Err(_) => Woke::ListenerGone,
                }
            }
            _ = sleep_until(deadline.into()) => Woke::Event(Event::Tick),
        };
        match woke {
            Woke::Event(event) => engine.step(event).await,
            Woke::Room => publish_one(&port, &mut engine.phases).await,
            Woke::ListenerGone => listening = false,
            Woke::InputGone => typing = false,
            Woke::SizeGone => sizing = false,
        }
    }

    // The last screen goes before the end, bounded so a stalled receiver cannot hang shutdown.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        publish_all(&port, &mut engine.phases).await;
        if let Some(data) = engine.machine.take_output() {
            let _ = port.out.send(SessionEvent::Data(data)).await;
        }
    })
    .await;
    if let Some(end) = engine.end {
        let _ = tokio::time::timeout(Duration::from_secs(2), port.finish(end)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::crypto::{Cipher, Side};
    use super::super::wire::{self, Instruction, NO_TIMESTAMP, Packet, SHUTDOWN};
    use crate::resilient::pb::Writer;
    use crate::resilient::{MoshOptions, SessionKey, connect_mosh};
    use crate::stream::{OUT_CHANNEL, SessionEnd, SessionEvent, StateChange};
    use std::net::{SocketAddr, UdpSocket};
    use std::time::{Duration, Instant};

    /// A server made of a socket and the key: it says what the test tells it to.
    struct Server {
        socket: UdpSocket,
        cipher: Cipher,
        client: SocketAddr,
        sent: u64,
    }

    impl Server {
        /// A server, and a session that has said hello to it.
        fn start() -> (Server, crate::stream::SessionPair) {
            let key = || SessionKey::new([3; 16]);
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let pair = connect_mosh(MoshOptions {
                addr: socket.local_addr().unwrap(),
                key: key(),
                cols: 80,
                rows: 24,
            });
            let mut buf = [0; 2048];
            let (_, client) = socket.recv_from(&mut buf).unwrap();
            let cipher = Cipher::new(&key(), Side::Server);
            let server = Server {
                socket,
                cipher,
                client,
                sent: 0,
            };
            (server, pair)
        }

        /// State `new`, which adds `text` to state `old`.
        fn say(&mut self, old: u64, new: u64, text: &str) {
            let output = Writer::new().bytes(4, text.as_bytes()).finish();
            let instruction = Writer::new().bytes(2, &output).finish();
            let diff = Writer::new().bytes(1, &instruction).finish();
            let i = Instruction::new(old, new, 0, 0, diff);
            self.sent += 1;
            for fragment in wire::fragments(self.sent, &i.encode().unwrap()) {
                let p = Packet {
                    timestamp: 0,
                    reply: NO_TIMESTAMP,
                    fragment,
                };
                let d = self.cipher.seal(&p.encode()).unwrap();
                self.socket.send_to(&d, self.client).unwrap();
            }
        }

        /// Wait until the client acknowledges `num`.
        fn acknowledged(&mut self, num: u64) {
            let mut buf = [0; 2048];
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) {
                let (n, _) = self.socket.recv_from(&mut buf).unwrap();
                let (_, plain) = self.cipher.open(&buf[..n]).unwrap();
                let packet = Packet::decode(&plain).unwrap();
                let i = Instruction::decode(&packet.fragment.bytes).unwrap();
                if i.ack_num == num {
                    return;
                }
            }
            panic!("state {num} was never acknowledged");
        }
    }

    #[test]
    fn a_busy_view_does_not_stop_the_session_and_gets_the_newest_screen() {
        let (mut server, (session, mut events)) = Server::start();
        // Nobody reads the events. Every state is applied and acknowledged all the same.
        for n in 1..=30 {
            server.say(n - 1, n, &format!("m{n} "));
            std::thread::sleep(Duration::from_millis(5));
        }
        server.acknowledged(30);
        let mut data = Vec::new();
        let mut connected = false;
        let mut read = |events: &mut tokio::sync::mpsc::Receiver<SessionEvent>,
                        data: &mut Vec<Vec<u8>>| {
            std::thread::sleep(Duration::from_millis(200));
            while let Ok(e) = events.try_recv() {
                match e {
                    SessionEvent::StateChanged(StateChange::Connected) => connected = true,
                    SessionEvent::Data(d) => {
                        assert!(connected, "output before connected");
                        data.push(d.to_vec());
                    }
                    _ => {}
                }
            }
        };
        read(&mut events, &mut data);
        let waited = data.len();
        assert!(waited < OUT_CHANNEL, "{waited}");
        // With room again comes what did not fit, as one difference.
        read(&mut events, &mut data);
        assert_eq!(data.len(), waited + 1);
        assert!(data.len() <= OUT_CHANNEL, "{}", data.len());
        assert!(String::from_utf8_lossy(data.last().unwrap()).contains("m30"));

        // The last words come before the end, also when the view is busy when it ends.
        for n in 31..=45 {
            server.say(n - 1, n, &format!("m{n} "));
            std::thread::sleep(Duration::from_millis(5));
        }
        server.say(45, SHUTDOWN, "goodbye");
        server.acknowledged(SHUTDOWN);
        std::thread::sleep(Duration::from_secs(1));
        let mut data = Vec::new();
        let t = Instant::now();
        let end = loop {
            assert!(t.elapsed() < Duration::from_secs(5), "no end");
            match events.try_recv() {
                Ok(SessionEvent::Data(d)) => data.extend_from_slice(&d),
                Ok(SessionEvent::End(e)) => break e,
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        assert_eq!(end, SessionEnd::ClosedByRemote);
        assert!(String::from_utf8_lossy(&data).contains("goodbye"));
        assert_eq!(events.blocking_recv(), None);
        assert!(session.resize(10, 10).is_err());
    }

    #[test]
    fn dropping_the_events_says_goodbye_to_the_server() {
        let (mut server, (_session, events)) = Server::start();
        server.say(0, 1, "x");
        drop(events);
        let mut buf = [0; 2048];
        let t = Instant::now();
        loop {
            assert!(t.elapsed() < Duration::from_secs(5), "no goodbye");
            let (n, _) = server.socket.recv_from(&mut buf).unwrap();
            let (_, plain) = server.cipher.open(&buf[..n]).unwrap();
            let packet = Packet::decode(&plain).unwrap();
            if Instruction::decode(&packet.fragment.bytes).unwrap().new_num == SHUTDOWN {
                return;
            }
        }
    }
}
