//! The editor's model for telnet and serial bookmarks and for logging overrides: plain text,
//! bools and enums (no gpui), converted to and from the store's types. The editor's `FormModel`
//! holds one of these and reuses its own `host`, `port`, `username`, `term` and `env` for telnet.

use nekoterm_store::model::{
    LogKind, LogOverrides, SerialEol, SerialFlow, SerialParity, SerialSession, TelnetBinary,
    TelnetEnter, TelnetLogin, TelnetSession,
};
use nekoterm_store::util::has_control_chars;

/// `None` = leave it to the driver / the global setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Tri {
    #[default]
    Default,
    On,
    Off,
}

impl Tri {
    pub fn from_opt(o: Option<bool>) -> Tri {
        match o {
            None => Tri::Default,
            Some(true) => Tri::On,
            Some(false) => Tri::Off,
        }
    }
    pub fn to_opt(self) -> Option<bool> {
        match self {
            Tri::Default => None,
            Tri::On => Some(true),
            Tri::Off => Some(false),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StreamForm {
    // Telnet (host, port, user name, terminal type and environment live in the main form)
    pub binary: TelnetBinary,
    pub enter: TelnetEnter,
    pub lf_to_crlf: bool,
    pub login: bool,
    pub need_echo: bool,
    pub connect_timeout: String,
    pub keepalive: String,
    // Serial
    pub serial_port: String,
    pub baud: String,
    pub data_bits: u8,
    pub parity: SerialParity,
    pub stop_bits: u8,
    pub flow: SerialFlow,
    pub rx_eol: SerialEol,
    pub tx_eol: SerialEol,
    pub local_echo: bool,
    pub dtr: Tri,
    pub rts: Tri,
    pub reconnect: bool,
    pub same_device: bool,
    // Logging (every kind)
    pub log_mode: Option<LogKind>,
    pub log_timestamps: Tri,
    pub log_input: Tri,
}

impl Default for StreamForm {
    fn default() -> Self {
        StreamForm {
            binary: TelnetBinary::Accept,
            enter: TelnetEnter::CrNul,
            lf_to_crlf: false,
            login: false,
            need_echo: true,
            connect_timeout: String::new(),
            keepalive: String::new(),
            serial_port: String::new(),
            baud: "115200".into(),
            data_bits: 8,
            parity: SerialParity::None,
            stop_bits: 1,
            flow: SerialFlow::None,
            rx_eol: SerialEol::Keep,
            tx_eol: SerialEol::Keep,
            local_echo: false,
            dtr: Tri::Default,
            rts: Tri::Default,
            reconnect: false,
            same_device: true,
            log_mode: None,
            log_timestamps: Tri::Default,
            log_input: Tri::Default,
        }
    }
}

impl StreamForm {
    pub fn load_telnet(&mut self, t: &TelnetSession) {
        self.binary = t.binary;
        self.enter = t.enter;
        self.lf_to_crlf = t.lf_to_crlf;
        self.login = t.login.is_some();
        self.need_echo = t.login.as_ref().is_none_or(|l| l.require_remote_echo);
        self.connect_timeout = t
            .connect_timeout_secs
            .map(|v| v.to_string())
            .unwrap_or_default();
        self.keepalive = t.keepalive_secs.map(|v| v.to_string()).unwrap_or_default();
    }

    pub fn load_serial(&mut self, s: &SerialSession) {
        self.serial_port = s.port.clone();
        self.baud = s.baud.to_string();
        self.data_bits = s.data_bits;
        self.parity = s.parity;
        self.stop_bits = s.stop_bits;
        self.flow = s.flow;
        self.rx_eol = s.rx_eol;
        self.tx_eol = s.tx_eol;
        self.local_echo = s.local_echo;
        self.dtr = Tri::from_opt(s.dtr);
        self.rts = Tri::from_opt(s.rts);
        self.reconnect = s.reconnect;
        self.same_device = s.same_device_only;
    }

    pub fn load_log(&mut self, l: Option<&LogOverrides>) {
        self.log_mode = l.and_then(|l| l.mode);
        self.log_timestamps = Tri::from_opt(l.and_then(|l| l.timestamps));
        self.log_input = Tri::from_opt(l.and_then(|l| l.log_input));
    }

    /// Write telnet fields into `t`, keeping what the form does not own.
    pub fn apply_telnet(
        &self,
        t: &mut TelnetSession,
        host: &str,
        port: &str,
        term: &str,
        user: &str,
        env: std::collections::BTreeMap<String, String>,
    ) {
        t.host = host.trim().to_string();
        t.port = port.trim().parse().unwrap_or(23);
        t.term = if term.trim().is_empty() {
            "xterm-256color".into()
        } else {
            term.trim().to_string()
        };
        t.binary = self.binary;
        t.enter = self.enter;
        t.lf_to_crlf = self.lf_to_crlf;
        t.connect_timeout_secs = self.connect_timeout.trim().parse().ok();
        t.keepalive_secs = self.keepalive.trim().parse().ok();
        t.env = env;
        t.login = if self.login {
            let mut l = t.login.take().unwrap_or(TelnetLogin {
                username: String::new(),
                require_remote_echo: true,
                extra: Default::default(),
            });
            l.username = user.trim().to_string();
            l.require_remote_echo = self.need_echo;
            Some(l)
        } else {
            None
        };
    }

    pub fn apply_serial(&self, s: &mut SerialSession) {
        s.port = self.serial_port.trim().to_string();
        s.baud = self.baud.trim().parse().unwrap_or(115_200);
        s.data_bits = self.data_bits;
        s.parity = self.parity;
        s.stop_bits = self.stop_bits;
        s.flow = self.flow;
        s.rx_eol = self.rx_eol;
        s.tx_eol = self.tx_eol;
        s.local_echo = self.local_echo;
        s.dtr = self.dtr.to_opt();
        s.rts = self.rts.to_opt();
        s.reconnect = self.reconnect;
        s.same_device_only = self.same_device;
    }

    /// The overrides for the bookmark, keeping unknown fields; `None` when nothing is overridden.
    pub fn log_overrides(&self, old: Option<LogOverrides>) -> Option<LogOverrides> {
        let mut l = old.unwrap_or_default();
        l.mode = self.log_mode;
        l.timestamps = self.log_timestamps.to_opt();
        l.log_input = self.log_input.to_opt();
        (!l.is_empty() || !l.extra.is_empty()).then_some(l)
    }

    pub fn get_text(&self, id: &str) -> Option<String> {
        match id {
            "t_connect_timeout" => Some(self.connect_timeout.clone()),
            "t_keepalive" => Some(self.keepalive.clone()),
            "s_port" => Some(self.serial_port.clone()),
            "s_baud" => Some(self.baud.clone()),
            _ => None,
        }
    }

    pub fn set_text(&mut self, id: &str, v: &str) -> bool {
        match id {
            "t_connect_timeout" => self.connect_timeout = v.to_string(),
            "t_keepalive" => self.keepalive = v.to_string(),
            "s_port" => self.serial_port = v.to_string(),
            "s_baud" => self.baud = v.to_string(),
            _ => return false,
        }
        true
    }

    pub const TEXT_IDS: [&'static str; 4] =
        ["t_connect_timeout", "t_keepalive", "s_port", "s_baud"];
}

/// What is wrong with the telnet part of a form: `(field id, message)`.
pub fn telnet_problems(
    host: &str,
    port: &str,
    term: &str,
    user: &str,
    env: &[(String, String)],
    st: &StreamForm,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let h = host.trim();
    if h.is_empty() {
        out.push(("host".into(), "A host is required.".into()));
    } else if has_control_chars(h) || h.chars().any(char::is_whitespace) {
        out.push((
            "host".into(),
            "This is not a valid host name or address (no spaces or control characters).".into(),
        ));
    }
    if !port
        .trim()
        .parse::<u32>()
        .is_ok_and(|p| (1..=65_535).contains(&p))
    {
        out.push(("port".into(), "Port must be 1 to 65535.".into()));
    }
    let t = term.trim();
    if !t.is_empty() && (t.len() > 40 || !t.bytes().all(|b| (0x21..0x7f).contains(&b))) {
        out.push((
            "term".into(),
            "The terminal type is printable ASCII without spaces, at most 40 characters.".into(),
        ));
    }
    if has_control_chars(user) {
        out.push((
            "user".into(),
            "The login name must be one line of plain text (no control characters).".into(),
        ));
    } else if st.login && user.trim().is_empty() {
        out.push((
            "user".into(),
            "Name the user to log in as, or turn off automatic login.".into(),
        ));
    }
    for (i, (k, v)) in env.iter().enumerate() {
        if v.len() > 256 || has_control_chars(v) {
            out.push((
                format!("env.{i}.v"),
                "The value must be one line of plain text, at most 256 bytes.".into(),
            ));
        }
        let name = k.trim();
        let id = format!("env.{i}.k");
        if name.is_empty() {
            // The shared form already asks for a name.
        } else if name.len() > 64 {
            out.push((id, "The name is at most 64 characters.".into()));
        } else if name.contains('=') {
            out.push((
                id,
                "A variable name cannot contain \"=\" (the value goes in the next field).".into(),
            ));
        } else if name.chars().any(char::is_whitespace) {
            out.push((id, "A variable name cannot contain spaces.".into()));
        } else if !name.bytes().all(|b| (0x21..0x7f).contains(&b)) {
            out.push((
                id,
                "A variable name is printable ASCII characters only.".into(),
            ));
        }
    }
    let ct = st.connect_timeout.trim();
    if !ct.is_empty() && !ct.parse::<u32>().is_ok_and(|n| (1..=600).contains(&n)) {
        out.push((
            "t_connect_timeout".into(),
            "Connect timeout must be 1 to 600 seconds, or empty for the default.".into(),
        ));
    }
    let ka = st.keepalive.trim();
    if !ka.is_empty() && !ka.parse::<u32>().is_ok_and(|n| n <= 86_400) {
        out.push((
            "t_keepalive".into(),
            "Keepalive interval must be 0 to 86400 seconds (0 = off), or empty for the default."
                .into(),
        ));
    }
    out
}

/// What is wrong with the serial part: `(field id, message)`.
pub fn serial_problems(f: &StreamForm) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let p = f.serial_port.trim();
    if p.is_empty() {
        out.push((
            "s_port".into(),
            "A port is required (for example /dev/ttyUSB0 or COM3).".into(),
        ));
    } else if has_control_chars(p) {
        out.push((
            "s_port".into(),
            "The port name must not contain control characters.".into(),
        ));
    }
    if !f
        .baud
        .trim()
        .parse::<u32>()
        .is_ok_and(|b| (1..=100_000_000).contains(&b))
    {
        out.push((
            "s_baud".into(),
            "The baud rate must be a number from 1 to 100000000.".into(),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telnet_round_trips_through_the_form() {
        let t = TelnetSession {
            host: "r".into(),
            port: 2323,
            term: "vt220".into(),
            binary: TelnetBinary::Request,
            enter: TelnetEnter::Raw,
            lf_to_crlf: true,
            login: Some(TelnetLogin {
                username: "admin".into(),
                require_remote_echo: false,
                extra: [("x".to_string(), serde_json::json!(1))]
                    .into_iter()
                    .collect(),
            }),
            connect_timeout_secs: Some(45),
            keepalive_secs: Some(0),
            ..Default::default()
        };
        let mut f = StreamForm::default();
        f.load_telnet(&t);
        assert!(f.login && !f.need_echo);
        assert_eq!(f.connect_timeout, "45");
        assert_eq!(f.keepalive, "0");
        let mut back = t.clone();
        f.apply_telnet(
            &mut back,
            " r ",
            "2323",
            "vt220",
            "admin",
            Default::default(),
        );
        assert_eq!(
            back, t,
            "unknown login fields and Some(0) keepalive survive"
        );
        f.login = false;
        f.connect_timeout.clear();
        f.keepalive.clear();
        f.apply_telnet(&mut back, "r", "2323", "vt220", "", Default::default());
        assert!(back.login.is_none());
        assert_eq!(back.connect_timeout_secs, None);
        assert_eq!(back.keepalive_secs, None);
    }

    #[test]
    fn serial_round_trips_through_the_form() {
        let s = SerialSession {
            port: "COM4".into(),
            baud: 9600,
            data_bits: 7,
            parity: SerialParity::Odd,
            stop_bits: 2,
            flow: SerialFlow::XonXoff,
            rx_eol: SerialEol::AnyToCrLf,
            tx_eol: SerialEol::CrToLf,
            local_echo: true,
            dtr: Some(true),
            rts: Some(false),
            reconnect: true,
            same_device_only: false,
            ..Default::default()
        };
        let mut f = StreamForm::default();
        f.load_serial(&s);
        let mut back = SerialSession::default();
        f.apply_serial(&mut back);
        assert_eq!(back, s);
    }

    #[test]
    fn log_overrides_are_none_unless_something_is_set() {
        let mut f = StreamForm::default();
        assert!(f.log_overrides(None).is_none());
        f.log_mode = Some(LogKind::Raw);
        f.log_input = Tri::On;
        let l = f.log_overrides(None).expect("overrides");
        assert_eq!(
            (l.mode, l.timestamps, l.log_input),
            (Some(LogKind::Raw), None, Some(true))
        );
        let mut g = StreamForm::default();
        g.load_log(Some(&l));
        assert_eq!((g.log_mode, g.log_input), (Some(LogKind::Raw), Tri::On));
    }

    #[test]
    fn typed_in_text_is_checked() {
        let mk = |login: bool, ct: &str, ka: &str| StreamForm {
            login,
            connect_timeout: ct.into(),
            keepalive: ka.into(),
            ..Default::default()
        };
        assert!(telnet_problems("h", "23", "", "", &[], &mk(false, "", "")).is_empty());
        assert!(telnet_problems("h", "23", "", "", &[], &mk(false, "1", "0")).is_empty());
        assert!(telnet_problems("h", "23", "", "", &[], &mk(false, "600", "86400")).is_empty());
        for (ct, ka, bad_id) in [
            ("0", "", "t_connect_timeout"),
            ("601", "", "t_connect_timeout"),
            ("abc", "", "t_connect_timeout"),
            ("", "86401", "t_keepalive"),
            ("", "-1", "t_keepalive"),
            ("", "abc", "t_keepalive"),
        ] {
            let errs = telnet_problems("h", "23", "", "", &[], &mk(false, ct, ka));
            assert!(
                errs.iter().any(|(id, _)| id == bad_id),
                "{ct:?} {ka:?} -> {errs:?}"
            );
        }
        for (h, p, t, u, login) in [
            ("", "23", "", "", false),
            ("a b", "23", "", "", false),
            ("h", "0", "", "", false),
            ("h", "23", "a b", "", false),
            ("h", "23", "", "a\nb", false),
            ("h", "23", "", "", true),
        ] {
            assert!(
                !telnet_problems(h, p, t, u, &[], &mk(login, "", "")).is_empty(),
                "{h:?} {p:?} {t:?} {u:?}"
            );
        }
        assert!(
            !telnet_problems(
                "h",
                "23",
                "",
                "",
                &[("A".into(), "x\ny".into())],
                &mk(false, "", "")
            )
            .is_empty()
        );
        let mut f = StreamForm {
            serial_port: "/dev/ttyUSB0".into(),
            ..Default::default()
        };
        assert!(serial_problems(&f).is_empty());
        f.serial_port = "x\u{1b}y".into();
        assert!(!serial_problems(&f).is_empty());
        f.serial_port = "p".into();
        f.baud = "fast".into();
        assert!(!serial_problems(&f).is_empty());
    }

    #[test]
    fn tri_cycles() {
        assert_eq!(Tri::from_opt(Some(false)).to_opt(), Some(false));
    }
}
