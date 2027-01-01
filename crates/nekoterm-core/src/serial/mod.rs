//! Serial port sessions on the `serialport` crate (libudev off: no system packages needed;
//! on Linux it scans `/sys/class/tty`).
//!
//! ```ignore
//! for p in serial::list_ports()? { println!("{}  {}", p.name, p.description); }
//! let mut opts = SerialOptions::new(115_200);
//! opts.rx_eol = Eol::LfToCrLf;
//! let (session, mut events) = SerialSession::open("/dev/ttyUSB0", opts)?;   // returns at once
//! session.try_write("AT\r".into());                                          // once connected
//! ```
//!
//! The session shape is [`crate::stream::StreamSession`] (`SerialSession` dereferences to it,
//! and implements [`crate::stream::ByteSession`]): output frames through the PTY coalescer,
//! bounded input, lifecycle and exactly one final event. `resize` is accepted and ignored (a
//! serial line has no window size).
//!
//! * **Opening never blocks the caller.** `open` returns a handle in the `Connecting` state;
//!   the port is opened on a helper thread. Success is `StateChanged(Connected)`; an unknown
//!   or busy port, bad settings and so on are the final event.
//! * **Events.** Local echo (`local_echo`) arrives as [`SessionEvent::Echo`], never as output,
//!   and only for input that was really written to the open port (not for input discarded
//!   while the device is away). Link changes are `StateChanged(LinkDown / LinkUp)` plus, with
//!   `announce`, a [`SessionEvent::Notice`]; neither is ever injected into the output bytes, so
//!   a device cannot forge them.
//! * Reads run on a dedicated thread that wakes at least every 20-100 ms (the port library
//!   cannot be interrupted from another thread), so `close()` returns at once and the final
//!   event follows within about 100 ms. The port is released before the final event is sent.
//! * Writes go through a short-timeout write handle shared with the control methods
//!   ([`SerialSession::set_dtr`], [`set_rts`](SerialSession::set_rts),
//!   [`send_break`](SerialSession::send_break), [`set_baud_rate`](SerialSession::set_baud_rate)),
//!   which therefore wait at most one write timeout (100 ms) behind a stalled write.
//! * **BREAK** calls are serialised: a second call while one is running can only lengthen it,
//!   never end it early, and a BREAK is always cleared before the port is released.
//! * Reconnect (optional): when the device vanishes (read error), the session stays `Running`,
//!   [`SerialSession::link`] says `Down`, input is discarded (stale keystrokes are not replayed
//!   into a device that comes back), and the port is reopened with the current settings every
//!   `interval` until it works, `give_up_after` passes, or the session is closed. For a USB
//!   device the vendor/product/serial number seen at open is remembered, and by default
//!   ([`Reconnect::same_device_only`]) a *different* device that took over the port name is not
//!   attached (a `DeviceChanged` notice says so): keystrokes meant for one device are never
//!   sent to another. When the identity was not known at open, or the system does not list the
//!   port, the name alone decides.
//! * What cannot be tested without hardware: that the baud rate, parity and flow control
//!   reach the wire, that DTR/RTS/BREAK move the physical lines, and real unplug behaviour of
//!   each OS driver.
//!
//! **Windows.** There is no `O_NONBLOCK` path for writes: the 100 ms write timeout is what
//! keeps close responsive. The reader and the writer are clones of one handle and share its
//! `COMMTIMEOUTS`, so the reader's changing read timeout also applies to writes. A baud change
//! does not wait for the driver's output buffer to drain. XON/XOFF bytes in the data are sent
//! raw on every OS (software flow control interprets them in the driver, not here).

mod eol;
mod file_send;
mod hex;
#[cfg(test)]
mod mock;
mod ports;
mod tap;

pub use eol::Eol;
pub use file_send::{
    MAX_INTER_BYTE_MS, MAX_INTER_LINE_MS, MAX_RAW_SEND_BYTES, PacedSendConfig, PacedSendEvent,
    PacedSendHandle,
};
pub use hex::{
    HexParseError, HexSuffix, MAX_HEX_PAYLOAD_BYTES, apply_suffix, crc16_modbus,
    format_hex_canonical, parse_hex,
};
pub use ports::{PortIdentity, PortInfo, PortKind, list_ports};
pub use tap::{
    DEFAULT_COPY_HEX_CAP, HexFilter, HexRow, HexTap, MAX_HEX_ROWS, WireDir, format_hex_row,
};

/// `WriteQueue` chunk tag for raw binary serial sends (Send-Hex, macros, paced raw files) that
/// bypass `tx_eol` translation and `local_echo` while staying strictly FIFO-ordered with typing.
const TAG_RAW: u32 = 1;

use crate::stream::{
    self, Backend, BoxFuture, ByteSession, Chunk, Encoder, Notice, NoticeKind, Read, SessionEnd,
    SessionEvent, SessionKind, SessionState, Shared, Side, Source, StateChange, StreamSession,
};
use bytes::{Bytes, BytesMut};
use eol::Translator;
use serialport::SerialPort;
use std::any::Any;
use std::io::{self, Write};
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Longest the reader sleeps in one read, and the write timeout.
const TICK_IDLE: Duration = Duration::from_millis(100);
const TICK_FAST: Duration = Duration::from_millis(20);
const WRITE_TIMEOUT: Duration = Duration::from_millis(100);
/// Local echo bytes waiting for the reader.
const ECHO_CAP: usize = 64 * 1024;
/// A BREAK longer than this is clamped.
pub const MAX_BREAK: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataBits {
    Five,
    Six,
    Seven,
    Eight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parity {
    None,
    Odd,
    Even,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopBits {
    One,
    Two,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowControl {
    None,
    /// Hardware: RTS/CTS.
    RtsCts,
    /// Software: XON/XOFF.
    XonXoff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialSettings {
    /// Any rate the driver accepts; standard and custom (non-table) rates alike.
    pub baud: u32,
    pub data_bits: DataBits,
    pub parity: Parity,
    pub stop_bits: StopBits,
    pub flow: FlowControl,
}

impl SerialSettings {
    pub fn new(baud: u32) -> SerialSettings {
        SerialSettings {
            baud,
            data_bits: DataBits::Eight,
            parity: Parity::None,
            stop_bits: StopBits::One,
            flow: FlowControl::None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Reconnect {
    /// Time between attempts to reopen the port.
    pub interval: Duration,
    /// Give up (end the session as failed) after the port was away this long; `None` = never.
    pub give_up_after: Option<Duration>,
    /// Refuse to reattach when the USB device at the port name is not the one that was open
    /// (default true). Needs the identity to have been known at open.
    pub same_device_only: bool,
}

impl Default for Reconnect {
    fn default() -> Self {
        Reconnect {
            interval: Duration::from_secs(1),
            give_up_after: None,
            same_device_only: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SerialOptions {
    pub settings: SerialSettings,
    /// Translation of received data (device to terminal).
    pub rx_eol: Eol,
    /// Translation of transmitted data (terminal to device; Enter arrives as CR).
    pub tx_eol: Eol,
    /// Show typed characters locally (for devices that do not echo), as `Echo` events.
    pub local_echo: bool,
    /// Initial DTR / RTS levels; `None` leaves the driver default.
    pub dtr: Option<bool>,
    pub rts: Option<bool>,
    pub reconnect: Option<Reconnect>,
    /// Also send a [`Notice`] event when the link goes down or comes back (text we generate,
    /// never device data). The `StateChanged` events are sent either way.
    pub announce: bool,
}

impl SerialOptions {
    pub fn new(baud: u32) -> SerialOptions {
        SerialOptions {
            settings: SerialSettings::new(baud),
            rx_eol: Eol::Keep,
            tx_eol: Eol::Keep,
            local_echo: false,
            dtr: None,
            rts: None,
            reconnect: None,
            announce: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Up,
    /// The device is gone (or not open yet) and, with reconnect on, being waited for.
    Down,
}

/// How the session reaches the operating system. The real one opens ports with `serialport`;
/// tests substitute fakes.
pub(crate) struct Env {
    pub open: OpenFn,
    pub identify: IdentifyFn,
}

pub(crate) type OpenFn =
    Box<dyn Fn(&str, &SerialSettings, Duration) -> io::Result<Box<dyn SerialPort>> + Send + Sync>;
pub(crate) type IdentifyFn = Box<dyn Fn(&str) -> Option<PortIdentity> + Send + Sync>;

impl Env {
    fn real() -> Env {
        Env {
            open: Box::new(open_port),
            identify: Box::new(ports::identity_of),
        }
    }
}

fn open_port(name: &str, s: &SerialSettings, timeout: Duration) -> io::Result<Box<dyn SerialPort>> {
    if name.is_empty() || name.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid port name",
        ));
    }
    if s.baud == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "baud rate must be positive",
        ));
    }
    let data = match s.data_bits {
        DataBits::Five => serialport::DataBits::Five,
        DataBits::Six => serialport::DataBits::Six,
        DataBits::Seven => serialport::DataBits::Seven,
        DataBits::Eight => serialport::DataBits::Eight,
    };
    let parity = match s.parity {
        Parity::None => serialport::Parity::None,
        Parity::Odd => serialport::Parity::Odd,
        Parity::Even => serialport::Parity::Even,
    };
    let stop = match s.stop_bits {
        StopBits::One => serialport::StopBits::One,
        StopBits::Two => serialport::StopBits::Two,
    };
    let flow = match s.flow {
        FlowControl::None => serialport::FlowControl::None,
        FlowControl::RtsCts => serialport::FlowControl::Hardware,
        FlowControl::XonXoff => serialport::FlowControl::Software,
    };
    let builder = serialport::new(name, s.baud)
        .data_bits(data)
        .parity(parity)
        .stop_bits(stop)
        .flow_control(flow)
        .timeout(timeout);
    open_boxed(builder)
}

/// Unix: the descriptor is made non-blocking. The port library waits for writability with
/// `poll` and then does a plain `write`, which on a blocking descriptor can sit there for the
/// whole buffer when the device (or a flow-control stall) accepts only a few bytes, holding
/// the write lock and with it any close. Clones share the file description, so reads (which
/// poll first) are unaffected.
#[cfg(unix)]
fn open_boxed(b: serialport::SerialPortBuilder) -> io::Result<Box<dyn SerialPort>> {
    use std::os::fd::AsRawFd;
    let p = b.open_native().map_err(io::Error::from)?;
    let fd = p.as_raw_fd();
    // SAFETY: flag update on a descriptor that `p` owns and keeps open for the call.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
    Ok(Box::new(p))
}

#[cfg(not(unix))]
fn open_boxed(b: serialport::SerialPortBuilder) -> io::Result<Box<dyn SerialPort>> {
    b.open().map_err(io::Error::from)
}

/// State shared by the handle, the reader and the writer.
struct Ctl {
    name: String,
    /// The write/control handle (a clone of the reader's port). `None` while the device is
    /// away, and after close (dropping it releases the port).
    slot: Mutex<Option<Box<dyn SerialPort>>>,
    /// Whether `reconnect` is configured (write errors drop the handle and discard input
    /// instead of killing the session).
    reconnect: bool,
    /// Settings as last applied; reconnects reopen with these.
    settings: Mutex<SerialSettings>,
    dtr: Mutex<Option<bool>>,
    rts: Mutex<Option<bool>>,
    link: Mutex<Link>,
    /// Who was open at the start (USB devices).
    identity: Mutex<Option<PortIdentity>>,
    reconnects: AtomicU64,
    discarded: AtomicU64,
    /// Monotonic count of true wire bytes written to the serial port (excludes discarded bytes).
    tx_bytes: AtomicU64,
    /// Monotonic count of true wire bytes read from the serial port (pre-`rx_eol`).
    rx_bytes: AtomicU64,
    /// Bounded in-RAM ring buffer of wire TX/RX bytes for the Hex / ASCII split view.
    tap: Arc<HexTap>,
    /// Set by close: the write handle must be dropped by whoever holds the slot next.
    released: AtomicBool,
    /// When the BREAK in progress ends (`None` = no break). Lock order: `brk` before `slot`.
    brk: Mutex<Option<Instant>>,
    /// A BREAK is set on the line and not yet cleared (readable without the `brk` lock).
    break_active: AtomicBool,
}

impl Ctl {
    fn new(name: &str, opts: &SerialOptions) -> Ctl {
        Ctl {
            name: name.to_string(),
            slot: Mutex::new(None),
            reconnect: opts.reconnect.is_some(),
            settings: Mutex::new(opts.settings.clone()),
            dtr: Mutex::new(opts.dtr),
            rts: Mutex::new(opts.rts),
            link: Mutex::new(Link::Down),
            identity: Mutex::new(None),
            reconnects: AtomicU64::new(0),
            discarded: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            tap: Arc::new(HexTap::new()),
            released: AtomicBool::new(false),
            brk: Mutex::new(None),
            break_active: AtomicBool::new(false),
        }
    }

    /// Drop the write handle, clearing a BREAK first so the line is not left in BREAK. Call
    /// with the slot lock held.
    fn drop_handle(&self, g: &mut Option<Box<dyn SerialPort>>) {
        if let Some(p) = g.take()
            && self.break_active.swap(false, Ordering::SeqCst)
        {
            let _ = p.clear_break();
        }
    }

    /// Install the write handle, unless the session was released meanwhile (checked under the
    /// slot lock, so a close cannot slip in between the check and the store). The handle is
    /// dropped in that case.
    fn install(&self, w: Box<dyn SerialPort>) -> bool {
        let mut g = lock(&self.slot);
        if self.released.load(Ordering::SeqCst) {
            drop(g);
            drop(w);
            return false;
        }
        *g = Some(w);
        true
    }

    fn with_port<T>(
        &self,
        f: impl FnOnce(&mut dyn SerialPort) -> serialport::Result<T>,
    ) -> io::Result<T> {
        let mut g = lock(&self.slot);
        if self.released.load(Ordering::SeqCst) {
            self.drop_handle(&mut g);
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the serial port is closed",
            ));
        }
        let r = match g.as_mut() {
            Some(p) => f(p.as_mut()).map_err(io::Error::from),
            None => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the serial port is not connected",
            )),
        };
        // A close that arrived while `f` ran could not take the slot (its try_lock failed):
        // the handle is ours to drop.
        if self.released.load(Ordering::SeqCst) {
            self.drop_handle(&mut g);
        }
        r
    }

    fn link_state(&self) -> Link {
        *lock(&self.link)
    }

    /// Give everything up: called when the session is over.
    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        let mut b = lock(&self.brk);
        let mut g = lock(&self.slot);
        self.drop_handle(&mut g);
        *b = None;
        drop(g);
        drop(b);
        *lock(&self.link) = Link::Down;
    }
}

struct SerialBackend(Arc<Ctl>);

impl Backend for SerialBackend {
    fn resize(&self, _cols: u16, _rows: u16) -> io::Result<()> {
        Ok(())
    }
    fn wake(&self) {
        // Release our handle so the port is free as soon as the reader drops its own. Never
        // waits for the slot: if a write or a control call holds it, that one drops the handle
        // when it returns, and the reader drops it when it stops.
        self.0.released.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.0.slot.try_lock() {
            self.0.drop_handle(&mut g);
        }
    }
}

struct SlotWriter(Arc<Ctl>);

impl Write for SlotWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut g = lock(&self.0.slot);
        if self.0.released.load(Ordering::SeqCst) {
            self.0.drop_handle(&mut g);
            return Err(io::Error::new(io::ErrorKind::Interrupted, "session closed"));
        }
        let r = match g.as_mut() {
            Some(p) => match p.write(buf) {
                Ok(n) if n > 0 => {
                    self.0.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                    self.0.tap.push(WireDir::Tx, &buf[..n]);
                    Ok(n)
                }
                Ok(0) if !buf.is_empty() && self.0.reconnect => {
                    self.0.drop_handle(&mut g);
                    self.0
                        .discarded
                        .fetch_add(buf.len() as u64, Ordering::Relaxed);
                    Ok(buf.len())
                }
                Err(e)
                    if self.0.reconnect
                        && !matches!(
                            e.kind(),
                            io::ErrorKind::TimedOut
                                | io::ErrorKind::WouldBlock
                                | io::ErrorKind::Interrupted
                        ) =>
                {
                    self.0.drop_handle(&mut g);
                    self.0
                        .discarded
                        .fetch_add(buf.len() as u64, Ordering::Relaxed);
                    Ok(buf.len())
                }
                other => other,
            },
            None => {
                // Device away: input is dropped, not queued for a later replay.
                self.0
                    .discarded
                    .fetch_add(buf.len() as u64, Ordering::Relaxed);
                Ok(buf.len())
            }
        };
        if self.0.released.load(Ordering::SeqCst) {
            self.0.drop_handle(&mut g);
        }
        r
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Turns typed input into wire bytes and, when asked, local echo.
struct SerialEncoder {
    tx: Translator,
    echo_tr: Translator,
    echo: Option<Arc<Mutex<Vec<u8>>>>,
    ctl: Arc<Ctl>,
    /// `Ctl::discarded` as it was when the chunk being written was encoded.
    discarded_at_encode: u64,
}

impl Encoder for SerialEncoder {
    fn encode(&mut self, c: &Chunk, out: &mut Vec<u8>) {
        self.discarded_at_encode = self.ctl.discarded.load(Ordering::Relaxed);
        if c.tag == TAG_RAW {
            out.extend_from_slice(&c.data);
        } else {
            self.tx.apply(&c.data, out);
        }
    }
    fn written(&mut self, c: &Chunk) {
        if c.tag == TAG_RAW {
            return;
        }
        // Echo only what reached the device: input discarded while the link is down was not sent.
        if let Some(e) = &self.echo
            && self.ctl.discarded.load(Ordering::Relaxed) == self.discarded_at_encode
        {
            let mut g = lock(e);
            if g.len() < ECHO_CAP {
                self.echo_tr.apply(&c.data, &mut g);
            }
        }
    }
}

struct SerialSource {
    env: Arc<Env>,
    ctl: Arc<Ctl>,
    shared: Arc<Shared>,
    port: Option<Box<dyn SerialPort>>,
    cur_timeout: Duration,
    rx: Translator,
    echo: Option<Arc<Mutex<Vec<u8>>>>,
    reconnect: Option<Reconnect>,
    announce: bool,
    buf: Box<[u8]>,
    tmp: Vec<u8>,
    down_since: Option<Instant>,
    next_attempt: Instant,
    /// A device change was already announced for this outage.
    mismatch_told: bool,
}

impl SerialSource {
    fn tick(&self) -> Duration {
        if self.echo.is_some() || self.reconnect.is_some() {
            TICK_FAST
        } else {
            TICK_IDLE
        }
    }

    fn notice(&self, side: &mut Vec<Side>, kind: NoticeKind, text: &str) {
        if self.announce {
            side.push(Side::Notice(Notice {
                kind,
                text: text.to_string(),
            }));
        }
    }

    fn lost(&mut self, side: &mut Vec<Side>) {
        self.port = None;
        {
            // Lock order: `brk` before `slot`. Clear any running break timer so a reconnect does
            // not treat a dead port's BREAK deadline as active on the new port.
            let mut b = lock(&self.ctl.brk);
            let mut g = lock(&self.ctl.slot);
            self.ctl.drop_handle(&mut g);
            *b = None;
        }
        *lock(&self.ctl.link) = Link::Down;
        let now = Instant::now();
        self.down_since = Some(now);
        self.next_attempt = now
            + self
                .reconnect
                .as_ref()
                .map_or(Duration::ZERO, |r| r.interval);
        self.mismatch_told = false;
        side.push(Side::State(StateChange::LinkDown));
        self.notice(side, NoticeKind::LinkDown, "serial port disconnected");
    }

    fn try_reopen(&mut self, side: &mut Vec<Side>) {
        let settings = lock(&self.ctl.settings).clone();
        // Is it the device we had? Checked before opening: opening somebody else's device can
        // already do harm (many boards reset when DTR changes).
        let want = self
            .reconnect
            .as_ref()
            .filter(|r| r.same_device_only)
            .and_then(|_| lock(&self.ctl.identity).clone());
        if let Some(want) = want {
            match (self.env.identify)(&self.ctl.name) {
                Some(now) if now == want => {}
                Some(other) => {
                    if !self.mismatch_told {
                        self.mismatch_told = true;
                        let text = format!(
                            "another USB device ({other}) is at this port name now, not the one that was open ({want}); not attaching"
                        );
                        self.notice(side, NoticeKind::DeviceChanged, &text);
                    }
                    return;
                }
                // Not listed (yet): the device is not back.
                None => return,
            }
        }
        let Ok(mut port) = (self.env.open)(&self.ctl.name, &settings, self.tick()) else {
            return;
        };
        let Ok(mut w) = port.try_clone() else { return };
        let _ = w.set_timeout(WRITE_TIMEOUT);
        if let Some(d) = *lock(&self.ctl.dtr) {
            let _ = port.write_data_terminal_ready(d);
        }
        if let Some(r) = *lock(&self.ctl.rts) {
            let _ = port.write_request_to_send(r);
        }
        // Install the write handle only if the session is still running; the check happens
        // under the slot lock, so a close cannot slip in between.
        if !self.ctl.install(w) {
            return;
        }
        self.port = Some(port);
        self.cur_timeout = self.tick();
        *lock(&self.ctl.link) = Link::Up;
        self.ctl.reconnects.fetch_add(1, Ordering::Relaxed);
        self.down_since = None;
        side.push(Side::State(StateChange::LinkUp));
        self.notice(side, NoticeKind::LinkUp, "serial port reconnected");
    }

    /// True when the writer dropped the shared write handle on a link-loss error while
    /// reconnect is active and the session has not been closed.
    fn writer_lost_port(&self) -> bool {
        let g = lock(&self.ctl.slot);
        self.reconnect.is_some()
            && self.shared.life.is_running()
            && !self.ctl.released.load(Ordering::SeqCst)
            && g.is_none()
    }

    /// The device is gone: reconnect if configured, otherwise end the session.
    fn gone(&mut self, side: &mut Vec<Side>, e: io::Error) -> io::Result<Read> {
        if self.reconnect.is_some() && self.shared.life.is_running() {
            self.lost(side);
            Ok(Read::Progress)
        } else {
            Err(e)
        }
    }
}

impl Source for SerialSource {
    fn read_into(
        &mut self,
        pending: &mut BytesMut,
        side: &mut Vec<Side>,
        timeout: Option<Duration>,
    ) -> io::Result<Read> {
        if let Some(e) = &self.echo {
            let mut g = lock(e);
            if !g.is_empty() {
                side.push(Side::Echo(Bytes::from(std::mem::take(&mut *g))));
                return Ok(Read::Timeout);
            }
        }
        let wait = timeout.map_or(self.tick(), |t| t.min(self.tick()));
        if self.port.is_none() {
            let now = Instant::now();
            if let (Some(since), Some(r)) = (self.down_since, &self.reconnect)
                && r.give_up_after
                    .is_some_and(|g| now.duration_since(since) >= g)
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "the serial port did not come back",
                ));
            }
            if now >= self.next_attempt {
                self.try_reopen(side);
                if self.port.is_some() {
                    return Ok(Read::Progress);
                }
                self.next_attempt = now
                    + self
                        .reconnect
                        .as_ref()
                        .map_or(Duration::from_secs(1), |r| r.interval);
            }
            if !side.is_empty() {
                return Ok(Read::Timeout);
            }
            std::thread::sleep(
                wait.min(self.next_attempt.saturating_duration_since(Instant::now()))
                    .max(Duration::from_millis(1)),
            );
            return Ok(Read::Timeout);
        }
        if self.writer_lost_port() {
            self.lost(side);
            return Ok(Read::Progress);
        }
        let Some(port) = self.port.as_mut() else {
            return Ok(Read::Timeout);
        };
        if wait != self.cur_timeout {
            let _ = port.set_timeout(wait);
            self.cur_timeout = wait;
        }
        match port.read(&mut self.buf) {
            Ok(0) => self.gone(
                side,
                io::Error::new(io::ErrorKind::UnexpectedEof, "the serial port closed"),
            ),
            Ok(n) => {
                self.ctl.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                self.ctl.tap.push(WireDir::Rx, &self.buf[..n]);
                if self.rx.is_keep() {
                    pending.extend_from_slice(&self.buf[..n]);
                } else {
                    self.tmp.clear();
                    self.rx.apply(&self.buf[..n], &mut self.tmp);
                    pending.extend_from_slice(&self.tmp);
                }
                Ok(Read::Progress)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if self.writer_lost_port() {
                    self.lost(side);
                    Ok(Read::Progress)
                } else {
                    Ok(Read::Timeout)
                }
            }
            Err(e) => self.gone(side, e),
        }
    }

    fn release(&mut self) {
        // Both handles go before the final event, so the consumer can reopen the port at once.
        self.port = None;
        self.ctl.release();
    }
}

/// A serial connection. Dereferences to [`StreamSession`] for input and close.
pub struct SerialSession {
    stream: StreamSession,
    ctl: Arc<Ctl>,
}

impl Deref for SerialSession {
    type Target = StreamSession;
    fn deref(&self) -> &StreamSession {
        &self.stream
    }
}

impl SerialSession {
    /// Open `port` (a name from [`list_ports`], or any device path) and start the session.
    /// Returns at once (see the module docs); `Err` only when a thread could not be started.
    pub fn open(
        port: &str,
        opts: SerialOptions,
    ) -> io::Result<(SerialSession, mpsc::Receiver<SessionEvent>)> {
        Self::open_with(Arc::new(Env::real()), port, opts)
    }

    pub(crate) fn open_with(
        env: Arc<Env>,
        port: &str,
        opts: SerialOptions,
    ) -> io::Result<(SerialSession, mpsc::Receiver<SessionEvent>)> {
        let ctl = Arc::new(Ctl::new(port, &opts));
        let c2 = ctl.clone();
        let (stream, parts, rx) = stream::new_session(move |_q| Box::new(SerialBackend(c2)));
        let stream::Parts { shared, out_tx } = parts;
        let c3 = ctl.clone();
        std::thread::Builder::new()
            .name("serial-session".into())
            .spawn(move || {
                shared.set_reader();
                match start(&env, &c3, &shared, opts) {
                    Ok(source) => stream::run_reader(shared, out_tx, source),
                    Err(end) => {
                        c3.release();
                        stream::finish_early(&shared, out_tx, end)
                    }
                }
            })?;
        Ok((SerialSession { stream, ctl }, rx))
    }

    pub fn port_name(&self) -> &str {
        &self.ctl.name
    }

    /// `Down` while the device is away and being waited for (reconnect on), and before the
    /// port is open.
    pub fn link(&self) -> Link {
        *lock(&self.ctl.link)
    }

    /// The USB identity recorded when the port was opened, if the system knew it.
    pub fn identity(&self) -> Option<PortIdentity> {
        lock(&self.ctl.identity).clone()
    }

    /// How many times the port was reopened after a loss.
    pub fn reconnects(&self) -> u64 {
        self.ctl.reconnects.load(Ordering::Relaxed)
    }

    /// Bytes of input dropped while the device was away.
    pub fn discarded_input(&self) -> u64 {
        self.ctl.discarded.load(Ordering::Relaxed)
    }

    /// Monotonic count of wire bytes written to the serial port (never counts discarded input).
    pub fn tx_bytes(&self) -> u64 {
        self.ctl.tx_bytes.load(Ordering::Relaxed)
    }

    /// Monotonic count of wire bytes read from the serial port (pre-`rx_eol`).
    pub fn rx_bytes(&self) -> u64 {
        self.ctl.rx_bytes.load(Ordering::Relaxed)
    }

    /// Bounded in-RAM wire byte capture for the Hex / ASCII split view.
    pub fn hex_tap(&self) -> Arc<HexTap> {
        self.ctl.tap.clone()
    }

    /// Queue raw bytes directly onto the serial wire, bypassing `tx_eol` translation and
    /// `local_echo`, while remaining strictly FIFO-ordered on the shared data lane.
    pub fn try_send_raw(&self, data: Bytes) -> Result<(), crate::stream::TryWriteError> {
        self.stream.try_send_tagged(data, TAG_RAW)
    }

    /// Stream a regular file onto the serial wire on a dedicated worker thread with optional
    /// inter-byte / inter-line pacing. Dropping the returned handle cancels the send promptly.
    pub fn send_file_paced(
        &self,
        path: std::path::PathBuf,
        config: PacedSendConfig,
    ) -> io::Result<(PacedSendHandle, mpsc::UnboundedReceiver<PacedSendEvent>)> {
        file_send::spawn_file_send(self.stream.shared_arc(), self.ctl.clone(), path, config)
    }

    /// The DTR level as last set (by the options or [`set_dtr`](Self::set_dtr)); `None` while the
    /// driver's own level is untouched. This is what a reconnect re-applies.
    pub fn dtr(&self) -> Option<bool> {
        *lock(&self.ctl.dtr)
    }

    /// The RTS level as last set; see [`dtr`](Self::dtr).
    pub fn rts(&self) -> Option<bool> {
        *lock(&self.ctl.rts)
    }

    /// The baud rate in force: the one opened with, or the last one set. A reconnect reopens with it.
    pub fn baud_rate(&self) -> u32 {
        lock(&self.ctl.settings).baud
    }

    /// The data bits the port was opened with (a 5-, 6- or 7-bit line cannot carry the high bit).
    pub fn data_bits(&self) -> DataBits {
        lock(&self.ctl.settings).data_bits
    }

    pub fn set_dtr(&self, level: bool) -> io::Result<()> {
        // Update cached signal under `slot` so concurrent calls serialize identically on port and cache.
        self.ctl.with_port(|p| {
            p.write_data_terminal_ready(level)?;
            *lock(&self.ctl.dtr) = Some(level);
            Ok(())
        })
    }

    pub fn set_rts(&self, level: bool) -> io::Result<()> {
        self.ctl.with_port(|p| {
            p.write_request_to_send(level)?;
            *lock(&self.ctl.rts) = Some(level);
            Ok(())
        })
    }

    /// Change the baud rate of the open port (standard or custom).
    pub fn set_baud_rate(&self, baud: u32) -> io::Result<()> {
        if baud == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "baud rate must be positive",
            ));
        }
        self.ctl.with_port(|p| {
            p.set_baud_rate(baud)?;
            lock(&self.ctl.settings).baud = baud;
            Ok(())
        })
    }

    /// Hold the line in the BREAK state for `duration` (at most [`MAX_BREAK`]). Returns once the
    /// break has started; a helper thread ends it. A call while a BREAK is running only
    /// lengthens it (the later end wins); it never ends it early.
    pub fn send_break(&self, duration: Duration) -> io::Result<()> {
        if self.ctl.released.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the serial port is closed",
            ));
        }
        let until = Instant::now() + duration.min(MAX_BREAK);
        let mut b = lock(&self.ctl.brk);
        if self.ctl.released.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the serial port is closed",
            ));
        }
        if let Some(cur) = *b {
            if until > cur {
                *b = Some(until);
            }
            return Ok(());
        }
        // Set `break_active` inside `with_port` (under `slot`) so a concurrent `wake`/`release`/
        // `lost` cannot drop the handle without seeing `break_active == true` and clearing BREAK.
        self.ctl.with_port(|p| {
            p.set_break()?;
            self.ctl.break_active.store(true, Ordering::SeqCst);
            Ok(())
        })?;
        *b = Some(until);
        let ctl = self.ctl.clone();
        let spawned = std::thread::Builder::new()
            .name("serial-break".into())
            .spawn(move || {
                loop {
                    let mut b = lock(&ctl.brk);
                    let Some(end) = *b else { return };
                    let now = Instant::now();
                    if now >= end || ctl.released.load(Ordering::SeqCst) {
                        // Decided and cleared under the `brk` lock: a call that arrives now sees
                        // either the running break (and extends it) or none (and starts its own).
                        if ctl.break_active.load(Ordering::SeqCst) {
                            let _ = ctl.with_port(|p| {
                                let r = p.clear_break();
                                ctl.break_active.store(false, Ordering::SeqCst);
                                r
                            });
                        }
                        *b = None;
                        return;
                    }
                    drop(b);
                    std::thread::sleep((end - now).min(Duration::from_millis(50)));
                }
            });
        if let Err(e) = spawned {
            if self.ctl.break_active.load(Ordering::SeqCst) {
                let _ = self.ctl.with_port(|p| {
                    let r = p.clear_break();
                    self.ctl.break_active.store(false, Ordering::SeqCst);
                    r
                });
            }
            *b = None;
            return Err(e);
        }
        Ok(())
    }
}

/// Open the port and bring the session up (on the session's helper thread).
fn start(
    env: &Arc<Env>,
    ctl: &Arc<Ctl>,
    shared: &Arc<Shared>,
    opts: SerialOptions,
) -> Result<SerialSource, SessionEnd> {
    let fail = |what: &str, e: io::Error| SessionEnd::faulted(what, &e);
    let fast = opts.local_echo || opts.reconnect.is_some();
    let tick = if fast { TICK_FAST } else { TICK_IDLE };
    let identity = (env.identify)(&ctl.name);
    let mut p = (env.open)(&ctl.name, &opts.settings, tick)
        .map_err(|e| fail("could not open the serial port", e))?;
    let mut w = p
        .try_clone()
        .map_err(|e| fail("could not open the serial port", io::Error::from(e)))?;
    w.set_timeout(WRITE_TIMEOUT)
        .map_err(|e| fail("could not open the serial port", io::Error::from(e)))?;
    // Line levels the caller asked for; a driver that cannot set them is not an error to open with.
    if let Some(d) = opts.dtr {
        let _ = p.write_data_terminal_ready(d);
    }
    if let Some(r) = opts.rts {
        let _ = p.write_request_to_send(r);
    }
    *lock(&ctl.identity) = identity;
    if !ctl.install(w) {
        return Err(SessionEnd::ClosedLocally);
    }
    *lock(&ctl.link) = Link::Up;
    if !shared.life.opened() {
        return Err(SessionEnd::ClosedLocally);
    }
    let echo = opts.local_echo.then(|| Arc::new(Mutex::new(Vec::new())));
    let enc = SerialEncoder {
        tx: Translator::new(opts.tx_eol),
        echo_tr: Translator::new(Eol::AnyToCrLf),
        echo: echo.clone(),
        ctl: ctl.clone(),
        discarded_at_encode: 0,
    };
    stream::spawn_writer(shared.clone(), SlotWriter(ctl.clone()), enc)
        .map_err(|e| fail("could not start the writer", e))?;
    Ok(SerialSource {
        env: env.clone(),
        ctl: ctl.clone(),
        shared: shared.clone(),
        port: Some(p),
        cur_timeout: tick,
        rx: Translator::new(opts.rx_eol),
        echo,
        reconnect: opts.reconnect,
        announce: opts.announce,
        buf: vec![0u8; 32 * 1024].into_boxed_slice(),
        tmp: Vec::new(),
        down_since: None,
        next_attempt: Instant::now(),
        mismatch_told: false,
    })
}

impl ByteSession for SerialSession {
    fn kind(&self) -> SessionKind {
        SessionKind::Serial
    }
    fn state(&self) -> SessionState {
        self.stream.state()
    }
    fn try_write(&self, data: Bytes) -> bool {
        self.stream.try_write(data)
    }
    fn try_send(&self, data: Bytes) -> Result<(), crate::stream::TryWriteError> {
        self.stream.try_send(data)
    }
    fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
        Box::pin(self.stream.write(data))
    }
    fn write_blocking(&self, data: Bytes) -> bool {
        self.stream.write_blocking(data)
    }
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.stream.resize(cols, rows)
    }
    fn close(&self) {
        self.stream.close();
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod slot_writer_tests {
    use super::*;
    use serialport::{ClearBuffer, SerialPort};
    use std::io::Read;

    #[derive(Clone, Copy)]
    enum WriteBehavior {
        Pass,
        AlwaysErr(io::ErrorKind),
        OnceErr(io::ErrorKind),
    }

    struct FaultyWritePort {
        inner: Box<dyn SerialPort>,
        behavior: Arc<Mutex<WriteBehavior>>,
    }

    impl Read for FaultyWritePort {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl Write for FaultyWritePort {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut b = lock(&self.behavior);
            match *b {
                WriteBehavior::Pass => {
                    drop(b);
                    self.inner.write(buf)
                }
                WriteBehavior::AlwaysErr(kind) => Err(io::Error::new(kind, "EIO")),
                WriteBehavior::OnceErr(kind) => {
                    *b = WriteBehavior::Pass;
                    Err(io::Error::new(kind, "busy"))
                }
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl SerialPort for FaultyWritePort {
        fn name(&self) -> Option<String> {
            self.inner.name()
        }
        fn baud_rate(&self) -> serialport::Result<u32> {
            self.inner.baud_rate()
        }
        fn data_bits(&self) -> serialport::Result<serialport::DataBits> {
            self.inner.data_bits()
        }
        fn flow_control(&self) -> serialport::Result<serialport::FlowControl> {
            self.inner.flow_control()
        }
        fn parity(&self) -> serialport::Result<serialport::Parity> {
            self.inner.parity()
        }
        fn stop_bits(&self) -> serialport::Result<serialport::StopBits> {
            self.inner.stop_bits()
        }
        fn timeout(&self) -> Duration {
            self.inner.timeout()
        }
        fn set_baud_rate(&mut self, b: u32) -> serialport::Result<()> {
            self.inner.set_baud_rate(b)
        }
        fn set_data_bits(&mut self, b: serialport::DataBits) -> serialport::Result<()> {
            self.inner.set_data_bits(b)
        }
        fn set_flow_control(&mut self, f: serialport::FlowControl) -> serialport::Result<()> {
            self.inner.set_flow_control(f)
        }
        fn set_parity(&mut self, p: serialport::Parity) -> serialport::Result<()> {
            self.inner.set_parity(p)
        }
        fn set_stop_bits(&mut self, s: serialport::StopBits) -> serialport::Result<()> {
            self.inner.set_stop_bits(s)
        }
        fn set_timeout(&mut self, t: Duration) -> serialport::Result<()> {
            self.inner.set_timeout(t)
        }
        fn write_request_to_send(&mut self, level: bool) -> serialport::Result<()> {
            self.inner.write_request_to_send(level)
        }
        fn write_data_terminal_ready(&mut self, level: bool) -> serialport::Result<()> {
            self.inner.write_data_terminal_ready(level)
        }
        fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
            self.inner.read_clear_to_send()
        }
        fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
            self.inner.read_data_set_ready()
        }
        fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
            self.inner.read_ring_indicator()
        }
        fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
            self.inner.read_carrier_detect()
        }
        fn bytes_to_read(&self) -> serialport::Result<u32> {
            self.inner.bytes_to_read()
        }
        fn bytes_to_write(&self) -> serialport::Result<u32> {
            self.inner.bytes_to_write()
        }
        fn clear(&self, b: ClearBuffer) -> serialport::Result<()> {
            self.inner.clear(b)
        }
        fn try_clone(&self) -> serialport::Result<Box<dyn SerialPort>> {
            Ok(Box::new(FaultyWritePort {
                inner: self.inner.try_clone()?,
                behavior: self.behavior.clone(),
            }))
        }
        fn set_break(&self) -> serialport::Result<()> {
            self.inner.set_break()
        }
        fn clear_break(&self) -> serialport::Result<()> {
            self.inner.clear_break()
        }
    }

    #[test]
    fn write_error_with_reconnect_transitions_to_link_down_without_killing_session() {
        let dev1 = mock::Device::new();
        let dev2 = mock::Device::new();
        let behavior = Arc::new(Mutex::new(WriteBehavior::Pass));
        let open_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let env = {
            let dev1 = dev1.clone();
            let dev2 = dev2.clone();
            let behavior = behavior.clone();
            let open_count = open_count.clone();
            Arc::new(Env {
                open: Box::new(move |_name, _s, t| {
                    let n = open_count.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        let mut p = dev1.open_handle();
                        let _ = p.set_timeout(t);
                        Ok(Box::new(FaultyWritePort {
                            inner: Box::new(p),
                            behavior: behavior.clone(),
                        }))
                    } else {
                        let mut p = dev2.open_handle();
                        let _ = p.set_timeout(t);
                        Ok(Box::new(p))
                    }
                }),
                identify: Box::new(|_| None),
            })
        };

        let mut opts = SerialOptions::new(9600);
        opts.reconnect = Some(Reconnect {
            interval: Duration::from_millis(20),
            give_up_after: None,
            same_device_only: false,
        });

        let (s, mut rx) = SerialSession::open_with(env, "/dev/mock0", opts).expect("threads");
        let t0 = Instant::now();
        while s.state() != SessionState::Running {
            assert!(t0.elapsed() < Duration::from_secs(5), "never running");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Simulate write failure (e.g. USB unplug caught on write before read notices).
        *lock(&behavior) = WriteBehavior::AlwaysErr(io::ErrorKind::BrokenPipe);
        assert!(s.try_write(Bytes::from_static(b"AT\r")));

        let mut saw_down = false;
        let mut saw_up = false;
        while !(saw_down && saw_up) {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "timed out waiting for LinkDown+LinkUp; state={:?}",
                s.state()
            );
            match rx.try_recv() {
                Ok(SessionEvent::StateChanged(StateChange::LinkDown)) => saw_down = true,
                Ok(SessionEvent::StateChanged(StateChange::LinkUp)) => saw_up = true,
                Ok(SessionEvent::End(e)) => {
                    panic!("write error with reconnect=true killed the session: {e:?}")
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }

        assert_eq!(s.state(), SessionState::Running);
        assert!(s.discarded_input() >= 3, "{}", s.discarded_input());

        // Subsequent write reaches the reconnected port.
        assert!(s.try_write(Bytes::from_static(b"OK\r")));
        let t1 = Instant::now();
        while dev2.written.lock().unwrap().as_slice() != b"OK\r" {
            assert!(t1.elapsed() < Duration::from_secs(5), "never wrote to dev2");
            std::thread::sleep(Duration::from_millis(5));
        }
        s.close();
    }

    #[test]
    fn write_error_without_reconnect_fails_session_and_would_block_retries_when_reconnecting() {
        // 1. `reconnect = false`: write error must still fail the session.
        let dev = mock::Device::new();
        let ctl_no_rec = Arc::new(Ctl::new("p", &SerialOptions::new(9600)));
        let mut p = dev.open_handle();
        let _ = p.set_timeout(Duration::from_millis(20));
        assert!(ctl_no_rec.install(Box::new(FaultyWritePort {
            inner: Box::new(p),
            behavior: Arc::new(Mutex::new(WriteBehavior::AlwaysErr(
                io::ErrorKind::BrokenPipe,
            ))),
        })));
        let mut w_no_rec = SlotWriter(ctl_no_rec.clone());
        let err = w_no_rec.write(b"AT\r").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(ctl_no_rec.discarded.load(Ordering::Relaxed), 0);

        // 2. `reconnect = true` + transient `WouldBlock`: must propagate `WouldBlock` for retry
        // without dropping the handle or counting discarded bytes.
        let mut opts = SerialOptions::new(9600);
        opts.reconnect = Some(Reconnect::default());
        let ctl_rec = Arc::new(Ctl::new("p", &opts));
        assert!(ctl_rec.install(Box::new(FaultyWritePort {
            inner: Box::new(dev.open_handle()),
            behavior: Arc::new(Mutex::new(WriteBehavior::OnceErr(
                io::ErrorKind::WouldBlock,
            ))),
        })));
        let mut w_rec = SlotWriter(ctl_rec.clone());
        let err = w_rec.write(b"AT\r").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(lock(&ctl_rec.slot).is_some(), "handle must stay installed");
        assert_eq!(ctl_rec.discarded.load(Ordering::Relaxed), 0);
        assert_eq!(w_rec.write(b"AT\r").unwrap(), 3);
    }

    #[test]
    fn writer_lost_port_is_false_after_local_close_or_release() {
        let mut opts = SerialOptions::new(9600);
        opts.reconnect = Some(Reconnect::default());
        let ctl = Arc::new(Ctl::new("p", &opts));
        let (stream, parts, _rx) = stream::new_session({
            let ctl = ctl.clone();
            move |_| Box::new(SerialBackend(ctl))
        });
        assert!(parts.shared.life.opened());

        let env = Arc::new(Env {
            open: Box::new(|_, _, _| Err(io::Error::other("unused"))),
            identify: Box::new(|_| None),
        });
        let src = SerialSource {
            env,
            ctl: ctl.clone(),
            shared: parts.shared.clone(),
            port: None,
            cur_timeout: TICK_FAST,
            rx: Translator::new(Eol::Keep),
            echo: None,
            reconnect: opts.reconnect.clone(),
            announce: true,
            buf: vec![0u8; 64].into_boxed_slice(),
            tmp: Vec::new(),
            down_since: None,
            next_attempt: Instant::now(),
            mismatch_told: false,
        };

        // Running, not released, slot empty -> writer lost port.
        assert!(src.writer_lost_port());

        // Local close started (life no longer running) even before ctl.release() -> false.
        stream.close();
        assert!(!src.writer_lost_port());

        // Also test released flag while life is still running.
        let ctl2 = Arc::new(Ctl::new("p2", &opts));
        let (_stream2, parts2, _rx2) = stream::new_session({
            let ctl2 = ctl2.clone();
            move |_| Box::new(SerialBackend(ctl2))
        });
        assert!(parts2.shared.life.opened());
        let src2 = SerialSource {
            env: src.env.clone(),
            ctl: ctl2.clone(),
            shared: parts2.shared.clone(),
            port: None,
            cur_timeout: TICK_FAST,
            rx: Translator::new(Eol::Keep),
            echo: None,
            reconnect: opts.reconnect,
            announce: true,
            buf: vec![0u8; 64].into_boxed_slice(),
            tmp: Vec::new(),
            down_since: None,
            next_attempt: Instant::now(),
            mismatch_told: false,
        };
        assert!(src2.writer_lost_port());
        ctl2.release();
        assert!(!src2.writer_lost_port());
    }
}
