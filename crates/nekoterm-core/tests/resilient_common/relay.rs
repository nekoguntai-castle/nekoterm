//! A bad network on 127.0.0.1 for the Mosh and Eternal Terminal tests: a UDP and a TCP relay in front of a server.
//!
//! Use it with `#[path = "resilient_common/relay.rs"] mod relay;`. The relays run on plain threads, so a test needs no
//! runtime. What happens to the n-th datagram of a direction is decided by the seed alone; the timing around it is the
//! machine's.
//!
//! * [`UdpRelay`]: delay, jitter, loss, duplication, reordering, silence, and a new source port towards the server (what a
//!   NAT does when it forgets a client).
//! * [`TcpRelay`]: delay, silence (bytes wait, nothing is lost), cut connections, refused connections.

#![allow(dead_code)] // each test uses its own part

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(20);

/// What is done to traffic, in both directions.
#[derive(Debug, Clone, Copy, Default)]
pub struct Faults {
    /// One way; a round trip takes twice this.
    pub delay: Duration,
    /// Up to this much more, drawn for each datagram.
    pub jitter: Duration,
    /// Chance (0 to 1) that a datagram is lost.
    pub loss: f64,
    /// Chance that a datagram arrives twice.
    pub duplicate: f64,
    /// Chance that a datagram is held back so that later ones overtake it.
    pub reorder: f64,
}

impl Faults {
    pub fn delayed(delay: Duration) -> Self {
        Faults {
            delay,
            ..Faults::default()
        }
    }

    pub fn lossy(loss: f64) -> Self {
        Faults {
            loss,
            ..Faults::default()
        }
    }
}

/// Which way a datagram travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    ToServer,
    ToClient,
}

/// How long a reordered datagram is held back beyond its delay.
const HOLD_BACK: Duration = Duration::from_millis(40);

/// SplitMix64: enough chance for a test, and no dependency.
struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// The times at which one datagram is delivered: none (lost), one or two. Always the same number of rolls.
    fn fate(&mut self, f: &Faults) -> Vec<Duration> {
        let (lost, jitter, held, twice, second) = (
            self.roll(),
            self.roll(),
            self.roll(),
            self.roll(),
            self.roll(),
        );
        if lost < f.loss {
            return Vec::new();
        }
        let mut at = f.delay + f.jitter.mul_f64(jitter);
        if held < f.reorder {
            at += f.jitter + HOLD_BACK;
        }
        let mut out = vec![at];
        if twice < f.duplicate {
            out.push(f.delay + f.jitter.mul_f64(second));
        }
        out
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Due {
    at: Instant,
    n: u64,
    way: u8,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct UdpState {
    faults: Faults,
    silent: bool,
    client: Option<SocketAddr>,
    /// Every source address a client datagram came from, in the order first seen.
    clients: Vec<SocketAddr>,
    upstream: Option<Arc<UdpSocket>>,
    upstream_generation: u64,
    queue: BinaryHeap<Reverse<Due>>,
    queued: u64,
    dice: [u64; 2],
}

struct UdpShared {
    state: Mutex<UdpState>,
    changed: Condvar,
    stop: AtomicBool,
    server: SocketAddr,
    /// Datagrams received from each side, before any fault.
    seen: [AtomicU64; 2],
}

impl UdpShared {
    /// Put a datagram that just arrived on the queue, as often and as late as the dice say.
    fn accept(&self, st: &mut UdpState, way: Way, bytes: &[u8]) {
        let i = way as usize;
        self.seen[i].fetch_add(1, Ordering::Relaxed);
        let mut dice = Dice(st.dice[i]);
        let fate = dice.fate(&st.faults);
        st.dice[i] = dice.0;
        if st.silent {
            return;
        }
        let now = Instant::now();
        for late in fate {
            st.queued += 1;
            st.queue.push(Reverse(Due {
                at: now + late,
                n: st.queued,
                way: way as u8,
                bytes: bytes.to_vec(),
            }));
        }
        self.changed.notify_all();
    }
}

/// A UDP relay from [`UdpRelay::addr`] to a server. Serves the client it heard from last.
pub struct UdpRelay {
    addr: SocketAddr,
    shared: Arc<UdpShared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

fn udp_socket() -> std::io::Result<UdpSocket> {
    let s = UdpSocket::bind("127.0.0.1:0")?;
    s.set_read_timeout(Some(TICK))?;
    Ok(s)
}

impl UdpRelay {
    pub fn start(server: SocketAddr, seed: u64, faults: Faults) -> std::io::Result<UdpRelay> {
        let listen = Arc::new(udp_socket()?);
        let shared = Arc::new(UdpShared {
            state: Mutex::new(UdpState {
                faults,
                dice: [seed, seed ^ 0xdead_beef_0bad_cafe],
                ..UdpState::default()
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            server,
            seen: Default::default(),
        });
        let relay = UdpRelay {
            addr: listen.local_addr()?,
            shared: shared.clone(),
            threads: Mutex::new(Vec::new()),
        };
        relay.change_source_port()?;

        let (s, l) = (shared.clone(), listen.clone());
        let from_client = thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while !s.stop.load(Ordering::SeqCst) {
                let Ok((n, from)) = l.recv_from(&mut buf) else {
                    continue;
                };
                let mut st = lock(&s.state);
                st.client = Some(from);
                if !st.clients.contains(&from) {
                    st.clients.push(from);
                }
                s.accept(&mut st, Way::ToServer, &buf[..n]);
            }
        });

        let s = shared;
        let sender = thread::spawn(move || {
            let mut st = lock(&s.state);
            while !s.stop.load(Ordering::SeqCst) {
                let now = Instant::now();
                let wait = match st.queue.peek() {
                    Some(Reverse(d)) if d.at <= now => Duration::ZERO,
                    Some(Reverse(d)) => (d.at - now).min(TICK),
                    None => TICK,
                };
                if wait > Duration::ZERO {
                    st = s
                        .changed
                        .wait_timeout(st, wait)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                    continue;
                }
                let Some(Reverse(due)) = st.queue.pop() else {
                    continue;
                };
                // A datagram in flight when the silence began is lost too.
                if st.silent {
                    continue;
                }
                if due.way == Way::ToServer as u8 {
                    if let Some(up) = &st.upstream {
                        let _ = up.send(&due.bytes);
                    }
                } else if let Some(client) = st.client {
                    let _ = listen.send_to(&due.bytes, client);
                }
            }
        });
        lock(&relay.threads).extend([from_client, sender]);
        Ok(relay)
    }

    /// Where the client sends to, in place of the server.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn set_faults(&self, faults: Faults) {
        lock(&self.shared.state).faults = faults;
    }

    /// While silent, everything that arrives or is in flight is lost.
    pub fn set_silent(&self, silent: bool) {
        lock(&self.shared.state).silent = silent;
        self.shared.changed.notify_all();
    }

    /// Talk to the server from a new port. Answers sent to the old one are lost.
    pub fn change_source_port(&self) -> std::io::Result<()> {
        let up = udp_socket()?;
        up.connect(self.shared.server)?;
        let up = Arc::new(up);
        let generation = {
            let mut st = lock(&self.shared.state);
            st.upstream = Some(up.clone());
            st.upstream_generation += 1;
            st.upstream_generation
        };
        let s = self.shared.clone();
        let reader = thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while !s.stop.load(Ordering::SeqCst) {
                let got = up.recv(&mut buf);
                let mut st = lock(&s.state);
                if st.upstream_generation != generation {
                    return;
                }
                match got {
                    Ok(n) => s.accept(&mut st, Way::ToClient, &buf[..n]),
                    // A refused datagram (no server) comes back at once; do not spin on it.
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                        drop(st);
                        thread::sleep(TICK);
                    }
                    Err(_) => {}
                }
            }
        });
        lock(&self.threads).push(reader);
        Ok(())
    }

    /// The port the server sees at present.
    pub fn source_port(&self) -> u16 {
        lock(&self.shared.state)
            .upstream
            .as_ref()
            .and_then(|u| u.local_addr().ok())
            .map_or(0, |a| a.port())
    }

    /// Every address the client has sent from.
    pub fn client_addrs(&self) -> Vec<SocketAddr> {
        lock(&self.shared.state).clients.clone()
    }

    /// Datagrams that reached the relay from one side, lost ones included.
    pub fn seen(&self, way: Way) -> u64 {
        self.shared.seen[way as usize].load(Ordering::Relaxed)
    }
}

impl Drop for UdpRelay {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.changed.notify_all();
        for t in lock(&self.threads).drain(..) {
            let _ = t.join();
        }
    }
}

#[derive(Default)]
struct TcpShared {
    stop: AtomicBool,
    silent: AtomicBool,
    refuse: AtomicBool,
    delay_micros: AtomicU64,
    accepted: AtomicU64,
    /// Both ends of every connection made, to cut them.
    streams: Mutex<Vec<TcpStream>>,
}

impl TcpShared {
    fn cut(&self) {
        for s in lock(&self.streams).drain(..) {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Carry one direction: a reader stamps what arrives, a writer delivers it after the delay, in order.
    fn pump(self: &Arc<Self>, mut from: TcpStream, mut to: TcpStream) {
        let (tx, rx) = mpsc::sync_channel::<(Instant, Vec<u8>)>(256);
        let s = self.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match from.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let late = Duration::from_micros(s.delay_micros.load(Ordering::SeqCst));
                        if tx.send((Instant::now() + late, buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let s = self.clone();
        thread::spawn(move || {
            while let Ok((at, bytes)) = rx.recv() {
                thread::sleep(at.saturating_duration_since(Instant::now()));
                while s.silent.load(Ordering::SeqCst) && !s.stop.load(Ordering::SeqCst) {
                    thread::sleep(TICK);
                }
                if to.write_all(&bytes).is_err() {
                    break;
                }
            }
            // The end of one side reaches the other after everything before it.
            let _ = to.shutdown(Shutdown::Write);
        });
    }
}

/// A TCP relay from [`TcpRelay::addr`] to a server, for any number of connections.
pub struct TcpRelay {
    addr: SocketAddr,
    shared: Arc<TcpShared>,
    accept: Option<JoinHandle<()>>,
}

impl TcpRelay {
    pub fn start(server: SocketAddr, delay: Duration) -> std::io::Result<TcpRelay> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(TcpShared::default());
        shared
            .delay_micros
            .store(delay.as_micros() as u64, Ordering::SeqCst);
        let addr = listener.local_addr()?;
        let s = shared.clone();
        let accept = thread::spawn(move || {
            while !s.stop.load(Ordering::SeqCst) {
                let Ok((client, _)) = listener.accept() else {
                    thread::sleep(TICK);
                    continue;
                };
                if s.refuse.load(Ordering::SeqCst) {
                    continue;
                }
                let pair = || -> std::io::Result<()> {
                    client.set_nonblocking(false)?;
                    let up = TcpStream::connect(server)?;
                    client.set_nodelay(true)?;
                    up.set_nodelay(true)?;
                    let (c2, u2) = (client.try_clone()?, up.try_clone()?);
                    let (c3, u3) = (client.try_clone()?, up.try_clone()?);
                    lock(&s.streams).extend([c3, u3]);
                    s.accepted.fetch_add(1, Ordering::SeqCst);
                    s.pump(client, up);
                    s.pump(u2, c2);
                    Ok(())
                };
                // A server that refuses: the client's connection is dropped with it.
                let _ = pair();
            }
        });
        Ok(TcpRelay {
            addr,
            shared,
            accept: Some(accept),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn set_delay(&self, delay: Duration) {
        self.shared
            .delay_micros
            .store(delay.as_micros() as u64, Ordering::SeqCst);
    }

    /// While silent, bytes wait in the relay and connections stay open.
    pub fn set_silent(&self, silent: bool) {
        self.shared.silent.store(silent, Ordering::SeqCst);
    }

    /// Close every connection now. Bytes in flight are lost.
    pub fn cut(&self) {
        self.shared.cut();
    }

    /// Close new connections as soon as they are made.
    pub fn set_refuse(&self, refuse: bool) {
        self.shared.refuse.store(refuse, Ordering::SeqCst);
    }

    /// Connections carried to the server so far.
    pub fn accepted(&self) -> u64 {
        self.shared.accepted.load(Ordering::SeqCst)
    }
}

impl Drop for TcpRelay {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.cut();
        if let Some(t) = self.accept.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;

    /// A UDP server that answers each datagram with itself.
    fn echo() -> SocketAddr {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = s.local_addr().unwrap();
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while let Ok((n, from)) = s.recv_from(&mut buf) {
                let _ = s.send_to(&buf[..n], from);
            }
        });
        addr
    }

    fn client(relay: &UdpRelay) -> UdpSocket {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.connect(relay.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        s
    }

    /// The first bytes of everything that comes back until nothing more does.
    fn drain(s: &UdpSocket) -> Vec<u8> {
        let mut buf = [0u8; 2048];
        std::iter::from_fn(|| s.recv(&mut buf).ok().map(|_| buf[0])).collect()
    }

    fn run(seed: u64, faults: Faults) -> Vec<u8> {
        let relay = UdpRelay::start(echo(), seed, faults).unwrap();
        let c = client(&relay);
        for i in 0..100u8 {
            c.send(&[i]).unwrap();
            thread::sleep(Duration::from_millis(2));
        }
        drain(&c)
    }

    #[test]
    fn the_seed_decides_what_is_lost_doubled_and_overtaken() {
        let clean = run(1, Faults::default());
        assert_eq!(clean, (0..100).collect::<Vec<u8>>());
        let lossy = run(7, Faults::lossy(0.3));
        assert!((25..75).contains(&lossy.len()), "{}", lossy.len());
        assert_eq!(lossy, run(7, Faults::lossy(0.3)));
        let odd = run(
            3,
            Faults {
                duplicate: 0.3,
                reorder: 0.2,
                ..Faults::default()
            },
        );
        assert!(odd.len() > 120);
        assert!(odd.windows(2).any(|w| w[1] < w[0]));
    }

    #[test]
    fn silence_and_a_new_source_port() {
        let relay = UdpRelay::start(echo(), 1, Faults::default()).unwrap();
        let c = client(&relay);
        relay.set_silent(true);
        c.send(&[1]).unwrap();
        assert!(drain(&c).is_empty());
        relay.set_silent(false);
        let before = relay.source_port();
        relay.change_source_port().unwrap();
        assert_ne!(before, relay.source_port());
        c.send(&[2]).unwrap();
        assert_eq!(drain(&c), [2]);
        assert_eq!(relay.seen(Way::ToServer), 2);
        assert_eq!(relay.client_addrs(), [c.local_addr().unwrap()]);
    }

    #[test]
    fn tcp_holds_in_silence_and_can_be_cut() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        thread::spawn(move || {
            for s in server.incoming().flatten() {
                thread::spawn(move || {
                    let mut r = s.try_clone().unwrap();
                    let mut w = s;
                    let _ = std::io::copy(&mut r, &mut w);
                });
            }
        });
        let relay = TcpRelay::start(addr, Duration::from_millis(5)).unwrap();
        let mut c = TcpStream::connect(relay.addr()).unwrap();
        c.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut b = [0u8; 3];
        relay.set_silent(true);
        c.write_all(b"abc").unwrap();
        assert!(c.read_exact(&mut b).is_err());
        relay.set_silent(false);
        c.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"abc");
        relay.cut();
        assert_eq!(c.read(&mut b).unwrap_or(0), 0);
        assert_eq!(relay.accepted(), 1);
        relay.set_refuse(true);
        let mut d = TcpStream::connect(relay.addr()).unwrap();
        assert_eq!(d.read(&mut b).unwrap_or(0), 0);
        assert_eq!(relay.accepted(), 1);
    }
}
