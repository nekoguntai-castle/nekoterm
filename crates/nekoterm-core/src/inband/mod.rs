//! In-band file transfer over a terminal session: ZMODEM (`rz`/`sz`), XMODEM and YMODEM
//! (`rx`/`sx`, `rb`/`sb`) and trzsz (`trz`/`tsz`). An engine, no UI; the core README section
//! "In-band file transfer" shows the wiring.
//!
//! Layers (each usable alone):
//!
//! * [`Detector`]: in the session's output path. Recognises the start of a ZMODEM or trzsz
//!   transfer across arbitrary chunk boundaries without copying or delaying ordinary output
//!   (it can hold back the few bytes at the end of a chunk that might be the start of a
//!   signature, at most [`DetectorConfig::hold_timeout`]; they are handed back if the match fails).
//! * [`Machine`]: one transfer as a sans-IO state machine (bytes in, bytes out, events, timers).
//!   [`zmodem`], [`xmodem`] (XMODEM and YMODEM) and [`trzsz`] each provide a sender and a
//!   receiver. Files go through [`FileSink`] / [`FileSource`], so memory stays bounded.
//! * [`attach`]: the async driver. It owns a session's event receiver, runs the detector,
//!   offers transfers to the GUI ([`InbandEvent::Transfer`]), obeys [`Control`], honours
//!   backpressure from `ByteSession::write` and hands the terminal back in a sane state.

mod common;
mod crc;
mod detect;
mod driver;
mod files;
mod fsys;
mod names;
#[doc(hidden)]
pub mod testkit;
pub mod trzsz;
pub mod xmodem;
pub mod zmodem;

pub use crc::{crc16_xmodem, crc32_zmodem};

#[cfg(test)]
mod decode_props;
#[cfg(test)]
mod model_tests;
#[cfg(test)]
mod props_tests;
pub use detect::{Detector, DetectorConfig, Scan, Trigger, TriggerKind};
pub use driver::{
    ControlIgnored, ControlKind, IgnoreReason, Inband, InbandControl, InbandEvent, InbandOptions,
    TransferId, attach, attach_on,
};
pub use files::{
    AskAnswer, AskRequest, Collision, DEFAULT_ASK_TIMEOUT, DirSink, DirSource, FileMeta, FileSink,
    FileSource, HiddenNames, LEFTOVER_MIN_AGE, LeftoverRemoval, MAX_ASK_TIMEOUT, MemFile, MemSink,
    MemSource, OutFile, SinkOpen, is_live_temp_name, is_temp_name, list_leftover_temp_files,
    list_removable_leftovers, old_enough_for_leftover, remove_leftover_temp_files,
};
pub use names::{NameError, sanitize_name, sanitize_rel_path};

use std::time::{Duration, Instant};

/// Which way the files go, from the point of view of this (local) side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// The remote side sends, we receive and write files (the remote ran `sz`, `sx`, `sb`, `tsz`).
    Download,
    /// We send files the caller chose (the remote ran `rz`, `rx`, `rb`, `trz`).
    Upload,
}

/// A transfer protocol and its variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    Zmodem,
    /// XMODEM: 128-byte blocks with a checksum, or CRC-16, or 1K blocks (XMODEM-1K, always CRC).
    Xmodem(XmodemKind),
    /// YMODEM batch (1K blocks, CRC, a header block per file); `g` is YMODEM-G (streaming, no ACKs).
    Ymodem {
        g: bool,
    },
    Trzsz,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum XmodemKind {
    /// Original XMODEM: 128-byte blocks, one-byte additive checksum.
    Checksum,
    /// XMODEM-CRC: 128-byte blocks, CRC-16.
    Crc,
    /// XMODEM-1K: 1024-byte blocks, CRC-16.
    OneK,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Protocol::Zmodem => "ZMODEM",
            Protocol::Xmodem(XmodemKind::Checksum) => "XMODEM",
            Protocol::Xmodem(XmodemKind::Crc) => "XMODEM-CRC",
            Protocol::Xmodem(XmodemKind::OneK) => "XMODEM-1K",
            Protocol::Ymodem { g: false } => "YMODEM",
            Protocol::Ymodem { g: true } => "YMODEM-G",
            Protocol::Trzsz => "trzsz",
        })
    }
}

/// What the byte pipe under the session can carry. Over a PTY, SSH, or a telnet connection in
/// binary mode in both directions, all 256 values pass untouched. Anything else must be escaped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeProps {
    /// Bytes with the high bit set pass unchanged (no ZMODEM `ESC8`; trzsz may use binary mode).
    pub eight_bit: bool,
    /// Control characters may be eaten or altered on the path (XON/XOFF flow control, CR/NUL
    /// translation, telnet text mode): ZMODEM `ESCCTL`.
    pub escape_ctl: bool,
}

impl PipeProps {
    /// PTY, SSH and telnet in binary mode in both directions.
    pub const CLEAN: PipeProps = PipeProps {
        eight_bit: true,
        escape_ctl: false,
    };
    /// Telnet without BINARY, a 7-bit serial line, or an unknown path: escape everything doubtful.
    pub const CAUTIOUS: PipeProps = PipeProps {
        eight_bit: false,
        escape_ctl: true,
    };

    /// A telnet connection: clean only when BINARY is on in both directions (otherwise the telnet
    /// layer changes CR, and the path may strip the 8th bit).
    pub fn for_telnet(binary_rx: bool, binary_tx: bool) -> PipeProps {
        if binary_rx && binary_tx {
            PipeProps::CLEAN
        } else {
            PipeProps::CAUTIOUS
        }
    }

    /// A serial line: control characters may be eaten by XON/XOFF, and with fewer than 8 data bits
    /// the high bit is dropped, so the line is not 8-bit clean (audit 5 F2).
    #[cfg(feature = "serial")]
    pub fn for_serial(data_bits: crate::serial::DataBits) -> PipeProps {
        PipeProps {
            eight_bit: data_bits == crate::serial::DataBits::Eight,
            escape_ctl: true,
        }
    }

    /// The properties of a live session: telnet reports what it negotiated; PTY and SSH are clean;
    /// a serial line may carry software flow control, so control characters are escaped, and a
    /// line with fewer than 8 data bits is not 8-bit clean (`for_serial`).
    pub fn of_session(s: &dyn crate::stream::ByteSession) -> PipeProps {
        use crate::stream::SessionKind;
        match s.kind() {
            // Mosh carries a picture of the screen, not bytes, so no transfer is offered there at all.
            SessionKind::Pty | SessionKind::Ssh | SessionKind::Et | SessionKind::Mosh => {
                PipeProps::CLEAN
            }
            SessionKind::Serial => {
                #[cfg(feature = "serial")]
                if let Some(t) = s.as_any().downcast_ref::<crate::serial::SerialSession>() {
                    return PipeProps::for_serial(t.data_bits());
                }
                PipeProps::CAUTIOUS
            }
            SessionKind::Telnet => {
                #[cfg(feature = "telnet")]
                if let Some(t) = s.as_any().downcast_ref::<crate::telnet::TelnetSession>() {
                    let n = t.negotiated();
                    return PipeProps::for_telnet(n.binary_rx, n.binary_tx);
                }
                PipeProps::CAUTIOUS
            }
        }
    }
}

/// Caps and timers. Everything the remote side announces is a hint; these are the limits.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Most bytes accepted for one file (download) whatever size the remote announces.
    pub max_file_bytes: u64,
    /// Most bytes accepted over one batch.
    pub max_batch_bytes: u64,
    /// Most files in one batch.
    pub max_files: u32,
    /// The pipe makes no progress for this long: the transfer fails.
    pub stall_timeout: Duration,
    /// Retries of one packet or exchange before giving up (NAKs, ZRPOS rounds, resends).
    pub max_retries: u32,
    /// How long one protocol wait lasts before a retry (a lost header, a lost ACK).
    pub retry_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_file_bytes: 8 << 30,
            max_batch_bytes: 64 << 30,
            max_files: 10_000,
            stall_timeout: Duration::from_secs(30),
            max_retries: 10,
            retry_timeout: Duration::from_secs(5),
        }
    }
}

/// Why a transfer or file did not complete.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailReason {
    /// The remote cancelled (CAN sequence, trzsz stop/fail). The text may quote the remote.
    RemoteCancelled(String),
    /// Nothing happened for [`Limits::stall_timeout`].
    Stalled,
    /// Too many retries.
    TooManyErrors,
    /// The remote sent something the protocol does not allow.
    Protocol(String),
    /// A size cap from [`Limits`] was hit.
    LimitExceeded(String),
    /// Local file error (the text is ours).
    Io(String),
    /// The remote's file name was refused.
    BadName(String),
    /// The session ended under the transfer.
    SessionEnded,
    /// The connection went down or started over (reconnecting) under the transfer.
    LinkLost,
    /// The caller's accept did not fit the offer.
    Mismatch(String),
    /// Cancelled on this side.
    Cancelled,
}

impl std::fmt::Display for FailReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FailReason::RemoteCancelled(m) if m.is_empty() => {
                f.write_str("the remote side cancelled")
            }
            FailReason::RemoteCancelled(m) => write!(f, "the remote side cancelled: {m}"),
            FailReason::Stalled => f.write_str("no progress: the transfer stalled"),
            FailReason::TooManyErrors => f.write_str("too many errors"),
            FailReason::Protocol(m) => write!(f, "protocol error: {m}"),
            FailReason::LimitExceeded(m) => write!(f, "limit exceeded: {m}"),
            FailReason::Io(m) => write!(f, "file error: {m}"),
            FailReason::BadName(m) => write!(f, "unsafe file name refused: {m}"),
            FailReason::SessionEnded => f.write_str("the session ended during the transfer"),
            FailReason::LinkLost => f.write_str("the connection was lost during the transfer"),
            FailReason::Mismatch(m) => write!(f, "{m}"),
            FailReason::Cancelled => f.write_str("cancelled"),
        }
    }
}

/// How one file ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileResult {
    /// Complete. For a download `stored_as` is what [`FileSink::finish`] returned (the final name).
    Done {
        bytes: u64,
        stored_as: Option<String>,
    },
    /// Not transferred by decision (the sink said skip, the remote already had it, the user skipped it).
    Skipped,
    Failed(FailReason),
}

/// What the GUI is told. File names were sanitised ([`sanitize_name`]) before they got here but
/// are still remote-supplied text: show them as such.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum TransferEvent {
    /// A transfer was recognised and waits for [`Control::Accept`] or [`Control::Decline`]. Nothing
    /// was written or sent yet. `files` lists what the protocol announced so far (empty for
    /// ZMODEM and XMODEM, whose names arrive after the accept; per-file facts then come with
    /// [`TransferEvent::FileStarted`]).
    Offered(Offer),
    /// A file is starting. `index` counts from 0 within the transfer.
    FileStarted {
        index: u32,
        name: String,
        size: Option<u64>,
        resumed_from: u64,
    },
    /// At most about ten per second per file, plus the last one.
    Progress {
        index: u32,
        bytes: u64,
        total: Option<u64>,
        rate_bps: f64,
    },
    FileDone {
        index: u32,
        name: String,
        result: FileResult,
    },
    /// The batch ended normally (individual files may have been skipped or failed).
    ///
    /// `confirmed` is false only for an XMODEM or YMODEM *upload* whose last EOT or closing header
    /// was never acknowledged: every block was acknowledged, but the receiver left (or went silent)
    /// without the final answer, so the file is probably complete and nobody said so. Show it as
    /// "sent, not confirmed", not as success. Text the receiver printed instead of answering is
    /// handed back as ordinary output. Every other protocol and direction always says `true`.
    Finished {
        files_ok: u32,
        files_skipped: u32,
        files_failed: u32,
        bytes: u64,
        confirmed: bool,
    },
    /// The transfer ended because somebody cancelled; `by_user` is true when this side declined or
    /// cancelled.
    Cancelled {
        by_user: bool,
    },
    Failed(FailReason),
    /// Final: an offer nobody answered within `offer_timeout`. Nothing was sent; the output that
    /// was held is shown as ordinary output.
    OfferExpired,
    /// Not final, at most once per transfer: the remote's batch carries directories (trzsz says so
    /// only after the accept). A sink that does not accept directories (the default of
    /// `DirSink`) will fail those entries; a UI that does not want a tree can cancel now.
    CarriesDirectories,
}

/// A recognised transfer, waiting for the caller.
#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub direction: Direction,
    pub protocol: Protocol,
    pub files: Vec<OfferedFile>,
    pub source: OfferSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferSource {
    /// The detector saw a signature in the output.
    Detected,
    /// The caller started it ([`InbandControl::start`]): XMODEM and YMODEM have no signature.
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedFile {
    pub name: String,
    pub size: Option<u64>,
}

/// What the GUI tells a transfer.
#[non_exhaustive]
pub enum Control {
    /// Take part. The role must match the offered direction.
    Accept(Role),
    /// Do not take part. `abort_remote` sends the protocol's abort (the remote really started a
    /// tool); without it nothing is sent, and the bytes that looked like a start are shown as
    /// ordinary output (a `cat` of a captured session).
    Decline { abort_remote: bool },
    /// Skip the current file.
    Skip,
    /// Abort now, with the protocol's own abort sequence.
    Cancel,
}

/// What this side does in an accepted transfer.
pub enum Role {
    Receive(Box<dyn FileSink>),
    Send(Vec<OutFile>),
}

impl Role {
    pub fn direction(&self) -> Direction {
        match self {
            Role::Receive(_) => Direction::Download,
            Role::Send(_) => Direction::Upload,
        }
    }
}

/// What a machine needs from its surroundings for one call: where output bytes go, where
/// events go, and the clock (passed in, so tests control time).
pub struct Io<'a> {
    pub out: &'a mut Vec<u8>,
    pub events: &'a mut Vec<TransferEvent>,
    pub now: Instant,
}

/// Where a machine is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Running,
    /// Ended normally; `take_rest` yields bytes that followed the protocol.
    Done,
    /// Ended by cancel or failure; the abort sequence is already in the output and a final event was emitted.
    Aborted,
}

/// One transfer as a sans-IO state machine. The driver calls, in any interleaving:
///
/// * [`input`](Machine::input) with every chunk from the remote (any size, even one byte);
/// * [`tick`](Machine::tick) when [`deadline`](Machine::deadline) has passed (and may call it early: harmless);
/// * [`pump`](Machine::pump) when everything produced so far was written to the pipe (senders
///   produce one bounded burst (at most about 64 KiB) per pump, so a slow pipe slows the sender: backpressure);
/// * [`control`](Machine::control) for [`Control::Skip`] and [`Control::Cancel`].
///
/// Guarantees: output goes only to `io.out`; exactly one final event (`Finished`, `Cancelled` or
/// `Failed`) is emitted when the phase leaves `Running`, and nothing after; memory is bounded by
/// the protocol's block size plus a small constant; calls with any chunking of the same input
/// give the same result.
pub trait Machine: Send {
    fn protocol(&self) -> Protocol;
    fn input(&mut self, io: &mut Io, data: &[u8]);
    fn tick(&mut self, io: &mut Io);
    fn pump(&mut self, io: &mut Io);
    fn control(&mut self, io: &mut Io, c: Control);
    fn deadline(&self) -> Option<Instant>;
    fn phase(&self) -> Phase;
    /// Bytes that arrived after the protocol ended and belong to the terminal.
    fn take_rest(&mut self) -> Vec<u8>;
    /// True while the machine can produce more output if the pipe has room (a sender with data to send).
    fn wants_pump(&self) -> bool;
    /// True once after the machine restarted its output from an earlier position (ZMODEM ZRPOS):
    /// what the driver still holds queued for the pipe is stale and is dropped; the output of
    /// the call that reported this is kept.
    fn take_purge(&mut self) -> bool {
        false
    }
}

/// Build the machine for a protocol and role. `start` is the first moment (for timers).
/// ZMODEM and trzsz machines are started by the bytes that came from the remote (the detector's
/// trigger); XMODEM and YMODEM machines start by themselves (the caller says the remote side is ready).
pub fn build_machine(
    protocol: Protocol,
    role: Role,
    props: PipeProps,
    limits: Limits,
    start: Instant,
) -> Box<dyn Machine> {
    match (protocol, role) {
        (Protocol::Zmodem, Role::Receive(s)) => {
            Box::new(zmodem::Receiver::new(props, limits, s, start))
        }
        (Protocol::Zmodem, Role::Send(f)) => Box::new(zmodem::Sender::new(props, limits, f, start)),
        (Protocol::Xmodem(k), Role::Receive(s)) => {
            Box::new(xmodem::Receiver::new(protocol, k, props, limits, s, start))
        }
        (Protocol::Xmodem(k), Role::Send(f)) => {
            Box::new(xmodem::Sender::new(protocol, k, props, limits, f, start))
        }
        (Protocol::Ymodem { .. }, Role::Receive(s)) => Box::new(xmodem::Receiver::new(
            protocol,
            XmodemKind::OneK,
            props,
            limits,
            s,
            start,
        )),
        (Protocol::Ymodem { .. }, Role::Send(f)) => Box::new(xmodem::Sender::new(
            protocol,
            XmodemKind::OneK,
            props,
            limits,
            f,
            start,
        )),
        (Protocol::Trzsz, Role::Receive(s)) => {
            Box::new(trzsz::Receiver::new(props, limits, s, start))
        }
        (Protocol::Trzsz, Role::Send(f)) => Box::new(trzsz::Sender::new(props, limits, f, start)),
    }
}
