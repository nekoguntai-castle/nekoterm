//! Telnet option negotiation (RFC 1143 "Q method") and the options we speak, on top of the
//! byte parser. Sans I/O: replies accumulate in `Core::replies` and the session sends them.
//!
//! Options: BINARY (0), ECHO (1, accepted from the server only), SGA (3), TTYPE (24, RFC 1091),
//! NAWS (31, RFC 1073), NEW-ENVIRON (39, RFC 1572, only user-configured variables).
//! Everything else (LINEMODE, TSPEED, X-DISPLAY, the old ENVIRON 36, ...) is refused with
//! WONT / DONT, once, and never answered again while the state does not change.
//!
//! Hostile peers: the Q method makes loops impossible by construction (a reply is sent only
//! when the state changes). Everything that makes us send bytes is rationed:
//!
//! * a budget of [`NEG_PER_SEC`] negotiation commands *and subnegotiations* per second **per
//!   option**, so a flood on one option cannot starve the others, plus a total budget; excess is
//!   ignored and counted;
//! * identical pending subnegotiation requests are answered once per received chunk (10,000
//!   TTYPE SENDs get one reply), and at most [`MAX_ENV_REQUESTS`] distinct NEW-ENVIRON requests
//!   per chunk;
//! * the reply buffer is capped while a chunk is being processed ([`REPLY_CAP`]), and the
//!   session's control lane caps what waits for the socket.
//!
//! Lost replies: an option we or the peer asked for and that is not answered within
//! [`NEG_TIMEOUT`] falls back to "off" (and we say so with WONT / DONT), so a dropped reply
//! never leaves it half open; [`Negotiated::negotiation_timeouts`] counts these.
//!
//! Write bursts avoid ending in a NUL byte where they can: some servers (busybox telnetd)
//! drop a read that ends in NUL (their CR NUL hack) and then misparse the next one. Within a
//! burst, the commands about BINARY (`IAC <verb> 0`) go first.

use super::login::{Answer, Login, LoginState};
use super::parser::{DO, DONT, Handler, IAC, Parser, SB, SE, Verb, WILL, WONT};
use crate::stream::{CTL_CAP, StateChange};
use bytes::BytesMut;
use std::time::{Duration, Instant};

pub const OPT_BINARY: u8 = 0;
pub const OPT_ECHO: u8 = 1;
pub const OPT_SGA: u8 = 3;
pub const OPT_TTYPE: u8 = 24;
pub const OPT_NAWS: u8 = 31;
pub const OPT_NEW_ENVIRON: u8 = 39;

/// Negotiation commands and subnegotiations accepted per second per option; more are ignored.
pub const NEG_PER_SEC: u32 = 256;
/// The same, over all options together.
pub const NEG_TOTAL_PER_SEC: u32 = 1024;
/// Distinct NEW-ENVIRON SEND requests answered per received chunk.
pub const MAX_ENV_REQUESTS: usize = 4;
/// Reply bytes held while processing a chunk; beyond this further replies are dropped and the
/// session is failed.
pub const REPLY_CAP: usize = CTL_CAP;
/// An option negotiation without an answer for this long falls back to "off".
pub const NEG_TIMEOUT: Duration = Duration::from_secs(10);
/// A LF this soon after a CR that ended an input chunk is the second half of that line break.
const CR_LF_WINDOW: Duration = Duration::from_millis(100);

/// One side of one option (RFC 1143).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Q {
    #[default]
    No,
    Yes,
    WantNoEmpty,
    WantNoOpposite,
    WantYesEmpty,
    #[cfg_attr(not(test), allow(dead_code))]
    WantYesOpposite,
}

/// What to send after a Q transition: our "enable" (DO / WILL), "disable" (DONT / WONT), or nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    None,
    Enable,
    Disable,
}

impl Q {
    /// The peer asked to enable (WILL for his side, DO for ours).
    pub fn recv_enable(&mut self, allow: bool) -> Reply {
        match *self {
            Q::No => {
                if allow {
                    *self = Q::Yes;
                    Reply::Enable
                } else {
                    Reply::Disable
                }
            }
            Q::Yes => Reply::None,
            Q::WantNoEmpty => {
                *self = Q::No;
                Reply::None
            }
            Q::WantNoOpposite => {
                *self = Q::Yes;
                Reply::None
            }
            Q::WantYesEmpty => {
                *self = Q::Yes;
                Reply::None
            }
            Q::WantYesOpposite => {
                *self = Q::WantNoEmpty;
                Reply::Disable
            }
        }
    }

    /// The peer asked to disable (WONT / DONT).
    pub fn recv_disable(&mut self) -> Reply {
        match *self {
            Q::No => Reply::None,
            Q::Yes => {
                *self = Q::No;
                Reply::Disable
            }
            Q::WantNoEmpty => {
                *self = Q::No;
                Reply::None
            }
            Q::WantNoOpposite => {
                *self = Q::WantYesEmpty;
                Reply::Enable
            }
            Q::WantYesEmpty | Q::WantYesOpposite => {
                *self = Q::No;
                Reply::None
            }
        }
    }

    /// We want it on.
    pub fn want_enable(&mut self) -> Reply {
        match *self {
            Q::No => {
                *self = Q::WantYesEmpty;
                Reply::Enable
            }
            Q::WantNoEmpty => {
                *self = Q::WantNoOpposite;
                Reply::None
            }
            Q::WantYesOpposite => {
                *self = Q::WantYesEmpty;
                Reply::None
            }
            _ => Reply::None,
        }
    }

    /// We want it off. The client never withdraws an offer today; kept so the table is the
    /// complete RFC 1143 one (tests walk it).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn want_disable(&mut self) -> Reply {
        match *self {
            Q::Yes => {
                *self = Q::WantNoEmpty;
                Reply::Disable
            }
            Q::WantNoOpposite => {
                *self = Q::WantNoEmpty;
                Reply::None
            }
            Q::WantYesEmpty => {
                *self = Q::WantYesOpposite;
                Reply::None
            }
            _ => Reply::None,
        }
    }

    pub fn is_yes(self) -> bool {
        self == Q::Yes
    }

    /// An answer from the peer is awaited.
    pub fn is_pending(self) -> bool {
        !matches!(self, Q::No | Q::Yes)
    }
}

/// How BINARY (RFC 856) is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BinaryPolicy {
    /// Never agree to it.
    Refuse,
    /// Agree when the server asks (default).
    #[default]
    Accept,
    /// Ask for it in both directions at connect time.
    Request,
}

/// How a typed CR is sent when the connection is not in binary mode (RFC 854: CR must be
/// followed by LF or NUL).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TxCr {
    /// CR NUL (default; "character at a time" clients). A CR directly followed by LF stays CR LF.
    #[default]
    CrNul,
    /// CR LF.
    CrLf,
    /// CR alone (not RFC conformant; some embedded servers want it).
    Raw,
}

/// Longest environment name / value we send, in bytes.
pub const MAX_ENV_LEN: usize = 256;

/// Check a configured environment variable. Names are printable ASCII without `=` or spaces.
pub fn valid_env(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| (0x21..0x7f).contains(&b) && b != b'=')
        && value.len() <= MAX_ENV_LEN
        && value.bytes().all(|b| b >= 0x20 && b != 0x7f)
}

/// The engine configuration after validation.
pub(crate) struct Config {
    pub term: Vec<u8>,
    pub binary: BinaryPolicy,
    pub tx_cr: TxCr,
    pub env: Vec<(String, String)>,
}

/// What the session shows to its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated {
    /// The server echoes what we type (WILL ECHO accepted): do not echo locally, and passwords are not shown.
    pub remote_echo: bool,
    pub binary_rx: bool,
    pub binary_tx: bool,
    pub naws: bool,
    pub ttype: bool,
    pub sga: bool,
    /// Negotiation commands ignored because the peer exceeded [`NEG_PER_SEC`].
    pub negotiation_dropped: u64,
    /// Options that were asked for and never answered within [`NEG_TIMEOUT`], and so fell back to off.
    pub negotiation_timeouts: u64,
}

impl Negotiated {
    /// Same options in the same state (the counters are not compared).
    pub fn same_options(&self, o: &Negotiated) -> bool {
        (
            self.remote_echo,
            self.binary_rx,
            self.binary_tx,
            self.naws,
            self.ttype,
            self.sga,
        ) == (
            o.remote_echo,
            o.binary_rx,
            o.binary_tx,
            o.naws,
            o.ttype,
            o.sga,
        )
    }
}

/// One option being waited for: (our side?, option, since when).
type Pending = (bool, u8, Instant);

pub(crate) struct Core {
    cfg: Config,
    us: [Q; 256],
    him: [Q; 256],
    pending: Vec<Pending>,
    size: (u16, u16),
    /// Bytes to send on the control lane (negotiation, subnegotiation).
    pub(crate) replies: Vec<u8>,
    /// The reply cap was hit: the peer asks for more than the connection can carry.
    pub(crate) overflow: bool,
    /// Commands that end in a NUL byte (about BINARY), held back to go first in the burst.
    nul_cmds: Vec<u8>,
    win_start: Instant,
    per_opt: [u16; 256],
    total: u32,
    dropped: u64,
    timeouts: u64,
    now: Instant,
    ttype_req: bool,
    environ_reqs: Vec<Vec<u8>>,
    /// The time a CR ended the last input chunk (see [`Core::encode_tx`]).
    cr_ended: Option<Instant>,
    pub(crate) login: Option<Login>,
    /// Login answers waiting to be queued for sending.
    pub(crate) answers: Vec<Answer>,
}

fn sb_frame(out: &mut Vec<u8>, opt: u8, payload: &[u8]) {
    out.extend_from_slice(&[IAC, SB, opt]);
    for &b in payload {
        out.push(b);
        if b == IAC {
            out.push(IAC);
        }
    }
    out.extend_from_slice(&[IAC, SE]);
}

impl Core {
    pub(crate) fn new(cfg: Config, size: (u16, u16), login: Option<Login>) -> Core {
        let now = Instant::now();
        Core {
            cfg,
            us: [Q::No; 256],
            him: [Q::No; 256],
            pending: Vec::new(),
            size: (size.0.max(1), size.1.max(1)),
            replies: Vec::new(),
            overflow: false,
            nul_cmds: Vec::new(),
            win_start: now,
            per_opt: [0; 256],
            total: 0,
            dropped: 0,
            timeouts: 0,
            now,
            ttype_req: false,
            environ_reqs: Vec::new(),
            cr_ended: None,
            login,
            answers: Vec::new(),
        }
    }

    fn allow_us(&self, opt: u8) -> bool {
        match opt {
            OPT_TTYPE | OPT_NAWS | OPT_SGA => true,
            OPT_BINARY => self.cfg.binary != BinaryPolicy::Refuse,
            OPT_NEW_ENVIRON => !self.cfg.env.is_empty(),
            _ => false,
        }
    }

    fn allow_him(&self, opt: u8) -> bool {
        match opt {
            OPT_ECHO | OPT_SGA => true,
            OPT_BINARY => self.cfg.binary != BinaryPolicy::Refuse,
            _ => false,
        }
    }

    /// Append bytes to the reply buffer unless that would pass the cap.
    fn emit(&mut self, bytes: &[u8]) -> bool {
        if self.replies.len() + self.nul_cmds.len() + bytes.len() > REPLY_CAP {
            self.overflow = true;
            return false;
        }
        self.replies.extend_from_slice(bytes);
        true
    }

    fn send_cmd(&mut self, verb: u8, opt: u8) {
        if opt != 0 {
            self.emit(&[IAC, verb, opt]);
        } else if self.replies.len() + self.nul_cmds.len() + 3 > REPLY_CAP {
            self.overflow = true;
        } else {
            // Held back until the end of the burst (see `finish_burst`).
            self.nul_cmds.extend_from_slice(&[IAC, verb, opt]);
        }
    }

    fn send_frame(&mut self, opt: u8, payload: &[u8]) {
        let mut f = Vec::with_capacity(payload.len() + 8);
        sb_frame(&mut f, opt, payload);
        self.emit(&f);
    }

    /// End of a burst of replies: commands that end in a NUL byte (`IAC <verb> BINARY`) go
    /// first, so the burst does not end in one unless it consists of nothing else. Commands
    /// about different options may be sent in any order; those about BINARY keep theirs.
    fn finish_burst(&mut self) {
        if self.nul_cmds.is_empty() {
            return;
        }
        if self.replies.is_empty() {
            std::mem::swap(&mut self.replies, &mut self.nul_cmds);
        } else {
            let mut v = std::mem::take(&mut self.nul_cmds);
            v.extend_from_slice(&self.replies);
            self.replies = v;
        }
    }

    fn send_us(&mut self, r: Reply, opt: u8) {
        match r {
            Reply::None => {}
            Reply::Enable => self.send_cmd(WILL, opt),
            Reply::Disable => self.send_cmd(WONT, opt),
        }
    }

    fn send_him(&mut self, r: Reply, opt: u8) {
        match r {
            Reply::None => {}
            Reply::Enable => self.send_cmd(DO, opt),
            Reply::Disable => self.send_cmd(DONT, opt),
        }
    }

    /// Keep the list of unanswered negotiations in step with the option's state.
    fn sync_pending(&mut self, ours: bool, opt: u8) {
        let q = if ours {
            self.us[opt as usize]
        } else {
            self.him[opt as usize]
        };
        self.pending.retain(|&(o, p, _)| !(o == ours && p == opt));
        if q.is_pending() {
            self.pending.push((ours, opt, self.now));
        }
    }

    fn want_us(&mut self, opt: u8) {
        let r = self.us[opt as usize].want_enable();
        self.send_us(r, opt);
        self.sync_pending(true, opt);
    }

    fn want_him(&mut self, opt: u8) {
        let r = self.him[opt as usize].want_enable();
        self.send_him(r, opt);
        self.sync_pending(false, opt);
    }

    /// The offers a client makes at connect time. BINARY goes first and NEW-ENVIRON / SGA
    /// last, so the burst never ends in option 0.
    pub(crate) fn start_at(&mut self, now: Instant) {
        self.now = now;
        self.win_start = now;
        self.start();
    }

    pub(crate) fn start(&mut self) {
        if self.cfg.binary == BinaryPolicy::Request {
            self.want_us(OPT_BINARY);
            self.want_him(OPT_BINARY);
        }
        self.want_us(OPT_NAWS);
        self.want_us(OPT_TTYPE);
        if !self.cfg.env.is_empty() {
            self.want_us(OPT_NEW_ENVIRON);
        }
        self.want_us(OPT_SGA);
        self.want_him(OPT_SGA);
        self.finish_burst();
    }

    /// Charge one negotiation or subnegotiation about `opt` to the budgets.
    fn budget_ok(&mut self, opt: u8) -> bool {
        if self.now.duration_since(self.win_start) >= Duration::from_secs(1) {
            self.win_start = self.now;
            self.per_opt = [0; 256];
            self.total = 0;
        }
        let c = &mut self.per_opt[opt as usize];
        if u32::from(*c) >= NEG_PER_SEC || self.total >= NEG_TOTAL_PER_SEC {
            self.dropped += 1;
            return false;
        }
        *c += 1;
        self.total += 1;
        true
    }

    fn send_naws(&mut self) {
        let (c, r) = self.size;
        let p = [(c >> 8) as u8, c as u8, (r >> 8) as u8, r as u8];
        self.send_frame(OPT_NAWS, &p);
    }

    /// The window changed; tells the server when NAWS is on.
    pub(crate) fn set_size(&mut self, cols: u16, rows: u16) {
        let size = (cols.max(1), rows.max(1));
        if size != self.size {
            self.size = size;
            if self.us[OPT_NAWS as usize].is_yes() {
                self.send_naws();
            }
        }
    }

    pub(crate) fn negotiated(&self) -> Negotiated {
        Negotiated {
            remote_echo: self.him[OPT_ECHO as usize].is_yes(),
            binary_rx: self.him[OPT_BINARY as usize].is_yes(),
            binary_tx: self.us[OPT_BINARY as usize].is_yes(),
            naws: self.us[OPT_NAWS as usize].is_yes(),
            ttype: self.us[OPT_TTYPE as usize].is_yes(),
            sga: self.him[OPT_SGA as usize].is_yes() || self.us[OPT_SGA as usize].is_yes(),
            negotiation_dropped: self.dropped,
            negotiation_timeouts: self.timeouts,
        }
    }

    pub(crate) fn login_state(&self) -> Option<LoginState> {
        self.login.as_ref().map(|l| l.state)
    }

    /// How long until something needs attention without any input arriving: an unanswered
    /// negotiation timing out.
    pub(crate) fn next_deadline(&self, now: Instant) -> Option<Duration> {
        self.pending
            .iter()
            .map(|&(_, _, since)| (since + NEG_TIMEOUT).saturating_duration_since(now))
            .min()
    }

    /// Unanswered negotiations past their time fall back to off.
    fn expire(&mut self) {
        let now = self.now;
        let due: Vec<Pending> = self
            .pending
            .iter()
            .copied()
            .filter(|&(_, _, since)| now.duration_since(since) >= NEG_TIMEOUT)
            .collect();
        for (ours, opt, _) in due {
            let i = opt as usize;
            self.timeouts += 1;
            if ours {
                // We asked to enable and heard nothing (or asked to disable): off. Tell the
                // peer when it may think the option is on.
                let wanted_on = matches!(self.us[i], Q::WantYesEmpty | Q::WantYesOpposite);
                self.us[i] = Q::No;
                if wanted_on {
                    self.send_cmd(WONT, opt);
                }
            } else {
                let wanted_on = matches!(self.him[i], Q::WantYesEmpty | Q::WantYesOpposite);
                self.him[i] = Q::No;
                if wanted_on {
                    self.send_cmd(DONT, opt);
                }
            }
            self.sync_pending(ours, opt);
        }
    }

    fn do_negotiate(&mut self, verb: Verb, opt: u8) {
        if !self.budget_ok(opt) {
            return;
        }
        let i = opt as usize;
        match verb {
            Verb::Will => {
                let allow = self.allow_him(opt);
                let r = self.him[i].recv_enable(allow);
                self.send_him(r, opt);
                self.sync_pending(false, opt);
            }
            Verb::Wont => {
                let r = self.him[i].recv_disable();
                self.send_him(r, opt);
                self.sync_pending(false, opt);
            }
            Verb::Do => {
                let was = self.us[i];
                let allow = self.allow_us(opt);
                let r = self.us[i].recv_enable(allow);
                self.send_us(r, opt);
                self.sync_pending(true, opt);
                if opt == OPT_NAWS && !was.is_yes() && self.us[i].is_yes() {
                    self.send_naws();
                }
            }
            Verb::Dont => {
                let r = self.us[i].recv_disable();
                self.send_us(r, opt);
                self.sync_pending(true, opt);
            }
        }
    }

    /// Note a subnegotiation request. Replies are produced once per chunk by [`flush_sb`](Self::flush_sb).
    fn do_sb(&mut self, opt: u8, data: &[u8], truncated: bool) {
        if truncated || !self.budget_ok(opt) {
            return;
        }
        match opt {
            OPT_TTYPE if self.us[OPT_TTYPE as usize].is_yes() && data.first() == Some(&1) => {
                self.ttype_req = true;
            }
            OPT_NEW_ENVIRON
                if self.us[OPT_NEW_ENVIRON as usize].is_yes() && data.first() == Some(&1) =>
            {
                let req = &data[1..];
                if self.environ_reqs.len() < MAX_ENV_REQUESTS
                    && !self.environ_reqs.iter().any(|r| r == req)
                {
                    self.environ_reqs.push(req.to_vec());
                }
            }
            _ => {}
        }
    }

    /// Answer the subnegotiation requests of the chunk just processed: one reply per kind of
    /// request, and only for options that are still on.
    fn flush_sb(&mut self) {
        if std::mem::take(&mut self.ttype_req) && self.us[OPT_TTYPE as usize].is_yes() {
            let mut p = vec![0u8];
            p.extend_from_slice(&self.cfg.term);
            self.send_frame(OPT_TTYPE, &p);
        }
        for req in std::mem::take(&mut self.environ_reqs) {
            if self.us[OPT_NEW_ENVIRON as usize].is_yes() {
                let p = self.environ_reply(&req);
                self.send_frame(OPT_NEW_ENVIRON, &p);
            }
        }
    }

    /// RFC 1572 `IS` reply for a `SEND` request: only configured variables, only requested names.
    fn environ_reply(&self, request: &[u8]) -> Vec<u8> {
        // Request: a list of (VAR | USERVAR) name; empty list means "everything you are willing to send".
        let mut wanted: Vec<Vec<u8>> = Vec::new();
        let mut all = request.is_empty();
        let mut cur: Option<Vec<u8>> = None;
        let mut esc = false;
        for &b in request {
            if esc {
                if let Some(c) = cur.as_mut() {
                    c.push(b);
                }
                esc = false;
                continue;
            }
            match b {
                2 => esc = true,
                0 | 3 => {
                    if let Some(c) = cur.take() {
                        if c.is_empty() {
                            all = true
                        } else {
                            wanted.push(c)
                        }
                    }
                    cur = Some(Vec::new());
                }
                _ => {
                    if let Some(c) = cur.as_mut() {
                        c.push(b);
                    }
                }
            }
        }
        if let Some(c) = cur.take() {
            if c.is_empty() {
                all = true
            } else {
                wanted.push(c)
            }
        }
        let mut out = vec![0u8]; // IS
        let put = |out: &mut Vec<u8>, bytes: &[u8]| {
            for &b in bytes {
                if b <= 3 {
                    out.push(2);
                }
                out.push(b);
            }
        };
        for (name, value) in &self.cfg.env {
            if !all && !wanted.iter().any(|w| w == name.as_bytes()) {
                continue;
            }
            let well_known = matches!(
                name.as_str(),
                "USER" | "JOB" | "ACCT" | "PRINTER" | "SYSTEMTYPE" | "DISPLAY"
            );
            out.push(if well_known { 0 } else { 3 });
            put(&mut out, name.as_bytes());
            out.push(1);
            put(&mut out, value.as_bytes());
        }
        out
    }

    /// Login automation, once per chunk and with the chunk's negotiation applied.
    fn resolve_login(&mut self) {
        let echo = self.him[OPT_ECHO as usize].is_yes();
        let now = self.now;
        if let Some(l) = self.login.as_mut()
            && let Some(a) = l.resolve(echo, now)
        {
            self.answers.push(a);
        }
    }

    /// Encode user input for the wire: IAC doubling and CR handling.
    ///
    /// A CR that ends a chunk is sent as the configured line break at once (an Enter key must
    /// not wait), and if the very next chunk, within a short time, starts with the LF of a
    /// CR LF pair that was split by chunking, that LF is dropped: the server gets one line
    /// break, not `CR NUL LF` (two).
    pub(crate) fn encode_tx(&mut self, input: &[u8], out: &mut Vec<u8>) {
        out.reserve(input.len() + 8);
        let binary = self.us[OPT_BINARY as usize].is_yes();
        let now = Instant::now();
        let mut i = 0;
        if let Some(t) = self.cr_ended.take()
            && !binary
            && self.cfg.tx_cr != TxCr::Raw
            && input.first() == Some(&b'\n')
            && now.duration_since(t) < CR_LF_WINDOW
        {
            i = 1;
        }
        while i < input.len() {
            let b = input[i];
            i += 1;
            match b {
                IAC => out.extend_from_slice(&[IAC, IAC]),
                b'\r' if !binary => match self.cfg.tx_cr {
                    TxCr::Raw => out.push(b'\r'),
                    TxCr::CrNul | TxCr::CrLf => {
                        if input.get(i) == Some(&b'\n') {
                            i += 1;
                            out.extend_from_slice(b"\r\n");
                        } else {
                            if self.cfg.tx_cr == TxCr::CrLf {
                                out.extend_from_slice(b"\r\n");
                            } else {
                                out.extend_from_slice(b"\r\0");
                            }
                            if i == input.len() {
                                self.cr_ended = Some(now);
                            }
                        }
                    }
                },
                _ => out.push(b),
            }
        }
    }
}

struct Rx<'a> {
    core: &'a mut Core,
    out: &'a mut BytesMut,
}

impl Handler for Rx<'_> {
    fn data(&mut self, run: &[u8]) {
        self.out.extend_from_slice(run);
        let now = self.core.now;
        if let Some(l) = self.core.login.as_mut() {
            l.feed_text(run, now);
        }
    }
    fn command(&mut self, _cmd: u8) {}
    fn negotiate(&mut self, verb: Verb, option: u8) {
        self.core.do_negotiate(verb, option);
    }
    fn subnegotiation(&mut self, option: u8, data: &[u8], truncated: bool) {
        self.core.do_sb(option, data, truncated);
    }
    fn sb_aborted(&mut self, _option: u8) {}
    fn binary_rx(&self) -> bool {
        self.core.him[OPT_BINARY as usize].is_yes()
    }
}

/// Parser plus engine: what the reader thread and the writer share behind one lock.
pub(crate) struct Machine {
    parser: Parser,
    pub(crate) core: Core,
    last_neg: Option<Negotiated>,
    last_login: Option<LoginState>,
}

impl Machine {
    pub(crate) fn new(core: Core, lf_to_crlf: bool) -> Machine {
        Machine {
            parser: Parser::new(lf_to_crlf),
            core,
            last_neg: None,
            last_login: None,
        }
    }

    /// Process received bytes: application data is appended to `out`, replies to `core.replies`.
    pub(crate) fn feed(&mut self, input: &[u8], out: &mut BytesMut, now: Instant) {
        self.core.now = now;
        let mut rx = Rx {
            core: &mut self.core,
            out,
        };
        self.parser.feed(input, &mut rx);
        self.core.flush_sb();
        self.core.resolve_login();
        self.core.expire();
        self.core.finish_burst();
    }

    /// Time passed with no input: expire unanswered negotiations and the login time limit.
    pub(crate) fn tick(&mut self, now: Instant) {
        self.core.now = now;
        self.core.expire();
        if let Some(l) = self.core.login.as_mut() {
            l.tick(now);
        }
        self.core.resolve_login();
        self.core.finish_burst();
    }

    /// State changes since the last call: negotiated options (not the counters) and login automation.
    pub(crate) fn changes(&mut self) -> Vec<StateChange> {
        let mut v = Vec::new();
        let n = self.core.negotiated();
        if self.last_neg.is_none_or(|l| !l.same_options(&n)) {
            v.push(StateChange::Negotiated(n));
        }
        self.last_neg = Some(n);
        let l = self.core.login_state();
        if l != self.last_login {
            if let Some(s) = l {
                v.push(StateChange::Login(s));
            }
            self.last_login = l;
        }
        v
    }
}

// Silence unused-import warnings for constants only some builds use.
const _: [u8; 2] = [DONT, WONT];

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(binary: BinaryPolicy, env: Vec<(String, String)>) -> Machine {
        let core = Core::new(
            Config {
                term: b"xterm-256color".to_vec(),
                binary,
                tx_cr: TxCr::CrNul,
                env,
            },
            (80, 24),
            None,
        );
        Machine::new(core, false)
    }

    fn feed(m: &mut Machine, bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
        feed_at(m, bytes, Instant::now())
    }

    fn feed_at(m: &mut Machine, bytes: &[u8], now: Instant) -> (Vec<u8>, Vec<u8>) {
        let mut out = BytesMut::new();
        m.feed(bytes, &mut out, now);
        (out.to_vec(), std::mem::take(&mut m.core.replies))
    }

    #[test]
    fn q_method_never_loops() {
        // Exhaustive: from every state, every event twice in a row never produces a reply
        // on the second repetition unless the first changed the state.
        let states = [
            Q::No,
            Q::Yes,
            Q::WantNoEmpty,
            Q::WantNoOpposite,
            Q::WantYesEmpty,
            Q::WantYesOpposite,
        ];
        for s in states {
            for allow in [true, false] {
                let mut q = s;
                q.recv_enable(allow);
                let after = q;
                let mut again = after;
                let r = again.recv_enable(allow);
                if again == after {
                    assert!(r == Reply::None || after == Q::No, "{s:?} {allow}");
                }
            }
        }
        // WILL x answered, then the same WILL x again: silence.
        let mut q = Q::No;
        assert_eq!(q.recv_enable(true), Reply::Enable);
        assert_eq!(q.recv_enable(true), Reply::None);
        // Our WILL crossed with his DO: no reply, no loop.
        let mut q = Q::No;
        assert_eq!(q.want_enable(), Reply::Enable);
        assert_eq!(q.recv_enable(true), Reply::None);
        assert!(q.is_yes());
        // Refused option: DONT to WILL, and a second WILL gets the same single answer, no state change.
        let mut q = Q::No;
        assert_eq!(q.recv_enable(false), Reply::Disable);
        assert_eq!(q, Q::No);
    }

    #[test]
    fn q_method_withdrawing_an_offer() {
        let mut q = Q::Yes;
        assert_eq!(q.want_disable(), Reply::Disable);
        assert_eq!(q, Q::WantNoEmpty);
        assert_eq!(q.want_disable(), Reply::None);
        assert_eq!(q.recv_disable(), Reply::None, "peer agrees");
        assert_eq!(q, Q::No);
        // Asked to enable while a disable is in flight, then he refuses the disable: we enable again.
        let mut q = Q::Yes;
        q.want_disable();
        assert_eq!(q.want_enable(), Reply::None);
        assert_eq!(q, Q::WantNoOpposite);
        assert_eq!(q.recv_disable(), Reply::Enable);
        assert_eq!(q, Q::WantYesEmpty);
        // Enable in flight, disable wanted, peer accepts the enable: we then disable.
        let mut q = Q::No;
        q.want_enable();
        assert_eq!(q.want_disable(), Reply::None);
        assert_eq!(q, Q::WantYesOpposite);
        assert_eq!(q.recv_enable(true), Reply::Disable);
        assert_eq!(q, Q::WantNoEmpty);
        let mut q = Q::WantYesOpposite;
        assert_eq!(q.want_enable(), Reply::None);
        assert_eq!(q, Q::WantYesEmpty);
    }

    #[test]
    fn startup_offers_and_naws_after_do() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        m.core.start();
        let r = std::mem::take(&mut m.core.replies);
        assert_eq!(
            r,
            [
                IAC, WILL, OPT_NAWS, IAC, WILL, OPT_TTYPE, IAC, WILL, OPT_SGA, IAC, DO, OPT_SGA
            ]
        );
        let (_, r) = feed(&mut m, &[IAC, DO, OPT_NAWS]);
        assert_eq!(
            r,
            [IAC, SB, OPT_NAWS, 0, 80, 0, 24, IAC, SE],
            "WILL was already sent, so only the size follows"
        );
        // Server agrees on SGA both ways: no further replies.
        let (_, r) = feed(&mut m, &[IAC, DO, OPT_SGA, IAC, WILL, OPT_SGA]);
        assert!(r.is_empty());
        assert!(m.core.negotiated().naws && m.core.negotiated().sga);
    }

    #[test]
    fn the_connect_burst_never_ends_with_a_nul_byte() {
        // busybox telnetd drops a read that ends in NUL (its CR NUL hack): the BINARY offers
        // must not come last.
        for binary in [
            BinaryPolicy::Refuse,
            BinaryPolicy::Accept,
            BinaryPolicy::Request,
        ] {
            for env in [vec![], vec![("USER".to_string(), "bob".to_string())]] {
                let mut m = machine(binary, env);
                m.core.start();
                let r = std::mem::take(&mut m.core.replies);
                assert_ne!(r.last(), Some(&0), "{binary:?}: {r:02x?}");
                if binary == BinaryPolicy::Request {
                    assert_eq!(
                        &r[..6],
                        [IAC, WILL, OPT_BINARY, IAC, DO, OPT_BINARY],
                        "BINARY first"
                    );
                }
            }
        }
    }

    #[test]
    fn a_reply_burst_that_would_end_in_binary_is_reordered() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        // DO NAWS then DO BINARY in one chunk: the BINARY answer would be last.
        let (_, r) = feed(
            &mut m,
            &[IAC, DO, OPT_BINARY, IAC, DO, OPT_TTYPE, IAC, WILL, OPT_SGA],
        );
        assert_ne!(r.last(), Some(&0));
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let (_, r) = feed(&mut m, &[IAC, DO, OPT_TTYPE, IAC, DO, OPT_BINARY]);
        assert_eq!(
            r,
            [IAC, WILL, OPT_BINARY, IAC, WILL, OPT_TTYPE],
            "same commands, BINARY moved first"
        );
        // A lone BINARY answer cannot be reordered.
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let (_, r) = feed(&mut m, &[IAC, DO, OPT_BINARY]);
        assert_eq!(r, [IAC, WILL, OPT_BINARY]);
    }

    #[test]
    fn naws_escapes_255_and_follows_resize() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        m.core.start();
        feed(&mut m, &[IAC, DO, OPT_NAWS]);
        m.core.set_size(255, 255);
        let r = std::mem::take(&mut m.core.replies);
        assert_eq!(r, [IAC, SB, OPT_NAWS, 0, 255, 255, 0, 255, 255, IAC, SE]);
        m.core.set_size(255, 255);
        assert!(m.core.replies.is_empty(), "unchanged size sends nothing");
        m.core.set_size(0, 0);
        assert_eq!(
            std::mem::take(&mut m.core.replies),
            [IAC, SB, OPT_NAWS, 0, 1, 0, 1, IAC, SE]
        );
        // 256 columns: high byte 1, low byte 0; 65535: both 255 doubled.
        m.core.set_size(256, 511);
        assert_eq!(
            std::mem::take(&mut m.core.replies),
            [IAC, SB, OPT_NAWS, 1, 0, 1, 255, 255, IAC, SE]
        );
    }

    #[test]
    fn unknown_and_refused_options_get_one_refusal_each() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let (_, r) = feed(
            &mut m,
            &[IAC, DO, 34, IAC, DO, 32, IAC, WILL, 34, IAC, WILL, 200],
        );
        assert_eq!(
            r,
            [IAC, WONT, 34, IAC, WONT, 32, IAC, DONT, 34, IAC, DONT, 200]
        );
        // Repeating the same requests is answered the same way, once per request (stateless refusals are not loops:
        // the peer must send again), but WONT/DONT in reply to WONT/DONT is silent.
        let (_, r) = feed(&mut m, &[IAC, DONT, 34, IAC, WONT, 34]);
        assert!(r.is_empty());
    }

    #[test]
    fn ttype_replies_only_when_enabled() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let (_, r) = feed(&mut m, &[IAC, SB, OPT_TTYPE, 1, IAC, SE]);
        assert!(r.is_empty(), "not negotiated yet");
        feed(&mut m, &[IAC, DO, OPT_TTYPE]);
        let (_, r) = feed(&mut m, &[IAC, SB, OPT_TTYPE, 1, IAC, SE]);
        let mut want = vec![IAC, SB, OPT_TTYPE, 0];
        want.extend_from_slice(b"xterm-256color");
        want.extend_from_slice(&[IAC, SE]);
        assert_eq!(r, want);
    }

    #[test]
    fn new_environ_sends_only_configured_variables() {
        let env = vec![
            ("USER".to_string(), "bob".to_string()),
            ("LANG".to_string(), "C\u{1}".to_string()),
        ];
        let mut m = machine(BinaryPolicy::Accept, env);
        // Not enabled yet: nothing.
        let (_, r) = feed(&mut m, &[IAC, SB, OPT_NEW_ENVIRON, 1, IAC, SE]);
        assert!(r.is_empty());
        feed(&mut m, &[IAC, DO, OPT_NEW_ENVIRON]);
        // SEND with an empty list: everything configured, and nothing from the process environment.
        let (_, r) = feed(&mut m, &[IAC, SB, OPT_NEW_ENVIRON, 1, IAC, SE]);
        let mut want = vec![IAC, SB, OPT_NEW_ENVIRON, 0, 0];
        want.extend_from_slice(b"USER");
        want.push(1);
        want.extend_from_slice(b"bob");
        want.push(3);
        want.extend_from_slice(b"LANG");
        want.push(1);
        want.extend_from_slice(&[b'C', 2, 1]); // value byte 1 is ESC-escaped
        want.extend_from_slice(&[IAC, SE]);
        assert_eq!(r, want);
        // SEND asking for PATH and USER: only USER comes back.
        let mut req = vec![IAC, SB, OPT_NEW_ENVIRON, 1, 0];
        req.extend_from_slice(b"PATH");
        req.push(0);
        req.extend_from_slice(b"USER");
        req.extend_from_slice(&[IAC, SE]);
        let (_, r) = feed(&mut m, &req);
        let mut want = vec![IAC, SB, OPT_NEW_ENVIRON, 0, 0];
        want.extend_from_slice(b"USER");
        want.push(1);
        want.extend_from_slice(b"bob");
        want.extend_from_slice(&[IAC, SE]);
        assert_eq!(r, want);
    }

    #[test]
    fn new_environ_refused_without_variables() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let (_, r) = feed(&mut m, &[IAC, DO, OPT_NEW_ENVIRON]);
        assert_eq!(r, [IAC, WONT, OPT_NEW_ENVIRON]);
    }

    #[test]
    fn binary_policies() {
        let mut m = machine(BinaryPolicy::Refuse, vec![]);
        let (_, r) = feed(&mut m, &[IAC, DO, OPT_BINARY, IAC, WILL, OPT_BINARY]);
        assert_eq!(r, [IAC, WONT, OPT_BINARY, IAC, DONT, OPT_BINARY]);
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let (_, r) = feed(&mut m, &[IAC, DO, OPT_BINARY, IAC, WILL, OPT_BINARY]);
        assert_eq!(r, [IAC, WILL, OPT_BINARY, IAC, DO, OPT_BINARY]);
        let n = m.core.negotiated();
        assert!(n.binary_rx && n.binary_tx);
        let mut m = machine(BinaryPolicy::Request, vec![]);
        m.core.start();
        let r = std::mem::take(&mut m.core.replies);
        assert!(
            r.windows(3).any(|w| w == [IAC, WILL, OPT_BINARY])
                && r.windows(3).any(|w| w == [IAC, DO, OPT_BINARY])
        );
        // Server answers: no further reply.
        let (_, r) = feed(&mut m, &[IAC, DO, OPT_BINARY, IAC, WILL, OPT_BINARY]);
        assert!(r.is_empty());
    }

    #[test]
    fn binary_rx_takes_effect_inside_the_same_chunk() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let (d, _) = feed(&mut m, &[IAC, WILL, OPT_BINARY, b'a', b'\r', 0, b'b']);
        assert_eq!(d, b"a\r\0b");
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let (d, _) = feed(&mut m, &[b'a', b'\r', 0, b'b']);
        assert_eq!(d, b"a\rb");
    }

    #[test]
    fn echo_is_accepted_from_the_server_only() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let (_, r) = feed(&mut m, &[IAC, WILL, OPT_ECHO, IAC, DO, OPT_ECHO]);
        assert_eq!(r, [IAC, DO, OPT_ECHO, IAC, WONT, OPT_ECHO]);
        assert!(m.core.negotiated().remote_echo);
    }

    #[test]
    fn a_negotiation_flood_is_rate_limited_and_counted() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let mut flood = Vec::new();
        for i in 0..100_000u32 {
            flood.extend_from_slice(&[IAC, if i % 2 == 0 { WILL } else { WONT }, 1]);
        }
        let (_, r) = feed(&mut m, &flood);
        // At most NEG_PER_SEC commands were acted on, each answered at most once.
        assert!(r.len() <= NEG_PER_SEC as usize * 3, "replies: {}", r.len());
        assert!(m.core.negotiated().negotiation_dropped >= 100_000 - u64::from(NEG_PER_SEC));
    }

    #[test]
    fn a_flood_on_one_option_does_not_starve_the_others() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let now = Instant::now();
        let mut flood = Vec::new();
        for i in 0..10_000u32 {
            flood.extend_from_slice(&[IAC, if i % 2 == 0 { WILL } else { WONT }, OPT_ECHO]);
        }
        feed_at(&mut m, &flood, now);
        // Same second: a negotiation about another option is still answered.
        let (_, r) = feed_at(&mut m, &[IAC, DO, OPT_NAWS], now);
        assert!(!r.is_empty(), "NAWS must be answered while ECHO is flooded");
        assert!(m.core.negotiated().naws);
    }

    #[test]
    fn ten_thousand_ttype_sends_get_one_reply_per_chunk() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        feed(&mut m, &[IAC, DO, OPT_TTYPE]);
        let mut flood = Vec::new();
        for _ in 0..10_000 {
            flood.extend_from_slice(&[IAC, SB, OPT_TTYPE, 1, IAC, SE]);
        }
        let (_, r) = feed(&mut m, &flood);
        assert!(r.len() < 64, "replies: {} bytes", r.len());
        assert!(
            r.starts_with(&[IAC, SB, OPT_TTYPE, 0]),
            "and it is an answer"
        );
        assert!(
            m.core.negotiated().negotiation_dropped > 9_000,
            "the rest were charged and dropped"
        );
    }

    #[test]
    fn many_environ_sends_with_many_variables_stay_bounded_inside_one_chunk() {
        let env: Vec<(String, String)> = (0..32)
            .map(|i| (format!("VAR{i}"), "v".repeat(MAX_ENV_LEN)))
            .collect();
        let mut m = machine(BinaryPolicy::Accept, env);
        feed(&mut m, &[IAC, DO, OPT_NEW_ENVIRON]);
        let one = {
            let mut m2 = machine(
                BinaryPolicy::Accept,
                (0..32)
                    .map(|i| (format!("VAR{i}"), "v".repeat(MAX_ENV_LEN)))
                    .collect(),
            );
            feed(&mut m2, &[IAC, DO, OPT_NEW_ENVIRON]);
            feed(&mut m2, &[IAC, SB, OPT_NEW_ENVIRON, 1, IAC, SE])
                .1
                .len()
        };
        let mut flood = Vec::new();
        for _ in 0..10_000 {
            flood.extend_from_slice(&[IAC, SB, OPT_NEW_ENVIRON, 1, IAC, SE]);
        }
        let (_, r) = feed(&mut m, &flood);
        assert_eq!(r.len(), one, "identical requests are answered once");
        // Distinct requests: at most MAX_ENV_REQUESTS answers per chunk.
        let mut distinct = Vec::new();
        for i in 0..1000u32 {
            distinct.extend_from_slice(&[IAC, SB, OPT_NEW_ENVIRON, 1, 0]);
            distinct.extend_from_slice(format!("VAR{}", i % 32).as_bytes());
            distinct.push(b'x');
            distinct.extend_from_slice(i.to_string().as_bytes());
            distinct.extend_from_slice(&[IAC, SE]);
        }
        let now = Instant::now() + Duration::from_secs(5);
        let (_, r) = feed_at(&mut m, &distinct, now);
        assert!(r.len() <= MAX_ENV_REQUESTS * 40, "{} bytes", r.len());
        assert!(!m.core.overflow);
    }

    #[test]
    fn the_reply_cap_is_enforced_while_a_chunk_is_processed() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        // Refusals are the biggest reply per input byte (3 in, 3 out); a huge chunk of them
        // cannot grow the reply buffer past the cap even if the budget allowed it.
        let mut core = Core::new(
            Config {
                term: b"x".to_vec(),
                binary: BinaryPolicy::Accept,
                tx_cr: TxCr::CrNul,
                env: vec![],
            },
            (80, 24),
            None,
        );
        for _ in 0..(REPLY_CAP / 3 + 100) {
            core.send_cmd(WONT, 77);
        }
        assert!(core.replies.len() <= REPLY_CAP);
        assert!(core.overflow);
        let _ = &mut m;
    }

    #[test]
    fn a_dropped_reply_does_not_strand_an_option() {
        let mut m = machine(BinaryPolicy::Request, vec![]);
        let t0 = Instant::now();
        m.core.now = t0;
        m.core.start();
        std::mem::take(&mut m.core.replies);
        // The server never answers our WILL / DO BINARY.
        assert!(!m.core.negotiated().binary_tx);
        assert!(m.core.next_deadline(t0).is_some_and(|d| d <= NEG_TIMEOUT));
        m.tick(t0 + NEG_TIMEOUT / 2);
        assert!(m.core.replies.is_empty());
        m.tick(t0 + NEG_TIMEOUT + Duration::from_millis(1));
        let r = std::mem::take(&mut m.core.replies);
        assert!(
            r.windows(3).any(|w| w == [IAC, WONT, OPT_BINARY]),
            "we say we are off: {r:02x?}"
        );
        assert!(r.windows(3).any(|w| w == [IAC, DONT, OPT_BINARY]));
        let n = m.core.negotiated();
        assert!(!n.binary_tx && !n.binary_rx);
        assert!(n.negotiation_timeouts >= 2, "{n:?}");
        // And a late answer from the server is a fresh negotiation, answered normally.
        let (_, r) = feed_at(&mut m, &[IAC, DO, OPT_BINARY], t0 + NEG_TIMEOUT * 2);
        assert_eq!(r, [IAC, WILL, OPT_BINARY]);
        assert!(m.core.negotiated().binary_tx);
        assert!(
            m.core.next_deadline(t0).is_none()
                || m.core.pending.iter().all(|p| p.1 != OPT_BINARY || !p.0)
        );
    }

    #[test]
    fn the_budget_does_not_strand_our_own_request_either() {
        // The server floods DO BINARY so the answer to ours is dropped by the budget: the
        // option must not stay in WantYes forever.
        let mut m = machine(BinaryPolicy::Request, vec![]);
        let t0 = Instant::now();
        m.core.now = t0;
        m.core.start();
        std::mem::take(&mut m.core.replies);
        m.core.per_opt[OPT_BINARY as usize] = NEG_PER_SEC as u16; // budget for BINARY used up
        m.core.win_start = t0;
        let (_, r) = feed_at(&mut m, &[IAC, DO, OPT_BINARY], t0);
        assert!(r.is_empty(), "dropped by the budget");
        m.tick(t0 + NEG_TIMEOUT + Duration::from_millis(1));
        assert!(!m.core.negotiated().binary_tx);
        assert_eq!(m.core.us[OPT_BINARY as usize], Q::No);
    }

    #[test]
    fn state_changes_are_reported_once_each() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let c = m.changes();
        assert_eq!(c.len(), 1, "the initial state");
        assert!(m.changes().is_empty());
        feed(&mut m, &[IAC, WILL, OPT_ECHO]);
        let c = m.changes();
        assert!(
            matches!(c.as_slice(), [StateChange::Negotiated(n)] if n.remote_echo),
            "{c:?}"
        );
        // A refusal that changes no option state, and a flood that only moves counters: nothing.
        feed(&mut m, &[IAC, DO, 34]);
        assert!(m.changes().is_empty());
        feed(&mut m, &[IAC, WONT, OPT_ECHO]);
        let c = m.changes();
        assert!(
            matches!(c.as_slice(), [StateChange::Negotiated(n)] if !n.remote_echo),
            "{c:?}"
        );
    }

    #[test]
    fn tx_encoding() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let enc = |m: &mut Machine, s: &[u8]| {
            let mut o = Vec::new();
            m.core.encode_tx(s, &mut o);
            o
        };
        assert_eq!(enc(&mut m, b"a\r"), b"a\r\0");
        assert_eq!(enc(&mut m, b"a\r\nb"), b"a\r\nb");
        assert_eq!(enc(&mut m, &[0xff, 1]), [0xff, 0xff, 1]);
        let mut m2 = machine(BinaryPolicy::Accept, vec![]);
        feed(&mut m2, &[IAC, DO, OPT_BINARY]);
        assert_eq!(
            enc(&mut m2, b"a\r\xff"),
            [b'a', b'\r', 0xff, 0xff],
            "binary: CR raw, IAC still doubled"
        );
        let mut m3 = machine(BinaryPolicy::Accept, vec![]);
        m3.core.cfg.tx_cr = TxCr::CrLf;
        assert_eq!(enc(&mut m3, b"x\r"), b"x\r\n");
        let mut m4 = machine(BinaryPolicy::Accept, vec![]);
        m4.core.cfg.tx_cr = TxCr::Raw;
        assert_eq!(enc(&mut m4, b"x\r"), b"x\r");
    }

    #[test]
    fn a_cr_lf_pair_split_across_chunks_is_one_line_break() {
        for mode in [TxCr::CrNul, TxCr::CrLf] {
            let mut m = machine(BinaryPolicy::Accept, vec![]);
            m.core.cfg.tx_cr = mode;
            let mut wire = Vec::new();
            m.core.encode_tx(b"ls\r", &mut wire);
            m.core.encode_tx(b"\npwd\r", &mut wire);
            // Exactly two line breaks, and never CR NUL followed by LF.
            assert!(
                !wire.windows(3).any(|w| w == b"\r\0\n"),
                "{mode:?}: {wire:?}"
            );
            let breaks = wire
                .windows(2)
                .filter(|w| *w == b"\r\0" || *w == b"\r\n")
                .count();
            assert_eq!(breaks, 2, "{mode:?}: {wire:?}");
        }
    }

    #[test]
    fn a_later_lf_is_not_swallowed() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let mut wire = Vec::new();
        m.core.encode_tx(b"a\r", &mut wire);
        std::thread::sleep(CR_LF_WINDOW + Duration::from_millis(50));
        m.core.encode_tx(b"\nb", &mut wire);
        assert_eq!(wire, b"a\r\0\nb");
        // And an LF after a CR that did not end the chunk is part of that chunk's pair.
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let mut wire = Vec::new();
        m.core.encode_tx(b"a\r", &mut wire);
        m.core.encode_tx(b"b\n", &mut wire);
        assert_eq!(wire, b"a\r\0b\n");
    }

    #[test]
    fn env_validation() {
        assert!(valid_env("USER", "bob"));
        assert!(!valid_env("", "x"));
        assert!(!valid_env("A B", "x"));
        assert!(!valid_env("A=B", "x"));
        assert!(!valid_env("A", "x\ny"));
        assert!(!valid_env("A", &"x".repeat(MAX_ENV_LEN + 1)));
    }

    #[test]
    fn start_at_updates_now_so_slow_connect_does_not_immediately_expire_offers() {
        let mut m = machine(BinaryPolicy::Accept, vec![]);
        let after_slow_connect = m.core.now + NEG_TIMEOUT + Duration::from_secs(2);
        m.core.start_at(after_slow_connect);
        m.core.replies.clear();
        m.core.now = after_slow_connect + Duration::from_millis(5);
        m.core.expire();
        assert!(
            m.core.replies.is_empty(),
            "startup offers must not expire immediately after a slow connect: {:?}",
            m.core.replies
        );
    }
}
