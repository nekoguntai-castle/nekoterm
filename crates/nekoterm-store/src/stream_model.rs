//! Telnet and serial bookmarks, and the session-logging settings.
//!
//! The fields are the ones `nekoterm_core::telnet::TelnetOptions` and
//! `nekoterm_core::serial::SerialOptions` accept, no more. Every field has a serde default so a
//! document that lacks one still loads; a value of the wrong type makes the bookmark
//! [`crate::model::Session::Unknown`] (kept byte for byte) instead of failing the whole list.
//!
//! The password of a telnet login is a secret (slot `password`) bound to its destination, like an SSH
//! password: see `binding.rs`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::Extra;
use crate::util::has_control_chars;

fn t() -> bool {
    true
}
fn is_true(b: &bool) -> bool {
    *b
}
fn is_false(b: &bool) -> bool {
    !*b
}
fn default_telnet_port() -> u16 {
    23
}
fn default_term() -> String {
    "xterm-256color".into()
}
fn default_baud() -> u32 {
    115_200
}
fn default_data_bits() -> u8 {
    8
}
fn default_stop_bits() -> u8 {
    1
}

/// How BINARY (RFC 856) is negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelnetBinary {
    Refuse,
    #[default]
    Accept,
    Request,
}

/// What Enter sends outside binary mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelnetEnter {
    /// CR NUL (the RFC 854 default).
    #[default]
    CrNul,
    CrLf,
    /// CR alone.
    Raw,
}

/// Prompt-driven login. The user name is stored here; the password is the bookmark's saved password.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelnetLogin {
    #[serde(default)]
    pub username: String,
    /// Send the password only once the server took over echo (default; a server that never does is refused).
    #[serde(default = "t", skip_serializing_if = "is_true")]
    pub require_remote_echo: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelnetSession {
    pub host: String,
    #[serde(default = "default_telnet_port")]
    pub port: u16,
    /// Terminal type answered to TTYPE (printable ASCII).
    #[serde(default = "default_term")]
    pub term: String,
    #[serde(default)]
    pub binary: TelnetBinary,
    #[serde(default)]
    pub enter: TelnetEnter,
    /// A bare LF from the server becomes CR LF.
    #[serde(default, skip_serializing_if = "is_false")]
    pub lf_to_crlf: bool,
    /// Offered through NEW-ENVIRON; only these are ever sent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<TelnetLogin>,
    /// TCP connect timeout in seconds (1..=600; `None` = 15 s default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_secs: Option<u32>,
    /// TCP keepalive idle time in seconds (0..=86_400; `None` = 60 s default, `Some(0)` = disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepalive_secs: Option<u32>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for TelnetSession {
    fn default() -> Self {
        TelnetSession {
            host: String::new(),
            port: 23,
            term: default_term(),
            binary: TelnetBinary::Accept,
            enter: TelnetEnter::CrNul,
            lf_to_crlf: false,
            env: BTreeMap::new(),
            login: None,
            connect_timeout_secs: None,
            keepalive_secs: None,
            extra: Extra::new(),
        }
    }
}

impl TelnetSession {
    /// Login user name, empty when there is no login automation.
    pub fn login_user(&self) -> &str {
        self.login.as_ref().map_or("", |l| l.username.as_str())
    }

    /// What is wrong with this session, in words.
    pub fn problem(&self) -> Option<String> {
        if self.host.trim().is_empty() {
            return Some("a telnet bookmark needs a host".into());
        }
        if has_control_chars(&self.host) || self.host.chars().any(char::is_whitespace) {
            return Some("the host must not contain spaces or control characters".into());
        }
        if self.port == 0 {
            return Some("the port must be 1 to 65535".into());
        }
        if self.term.is_empty()
            || self.term.len() > 40
            || !self.term.bytes().all(|b| (0x21..0x7f).contains(&b))
        {
            return Some(
                "the terminal type must be 1 to 40 printable ASCII characters without spaces"
                    .into(),
            );
        }
        for (k, v) in &self.env {
            if k.is_empty()
                || k.len() > 64
                || !k.bytes().all(|b| (0x21..0x7f).contains(&b) && b != b'=')
            {
                return Some("an environment variable name must be printable ASCII without '=' or spaces (at most 64 characters)".into());
            }
            if v.len() > 256 || has_control_chars(v) {
                return Some("an environment variable value must be one line of plain text (at most 256 bytes)".into());
            }
        }
        if let Some(l) = &self.login {
            if has_control_chars(&l.username) {
                return Some("the login user name must not contain control characters (it is one line of plain text)".into());
            }
        }
        if let Some(secs) = self.connect_timeout_secs {
            if !(1..=600).contains(&secs) {
                return Some("the connect timeout must be 1 to 600 seconds".into());
            }
        }
        if let Some(secs) = self.keepalive_secs {
            if secs > 86_400 {
                return Some("the keepalive interval must be 0 to 86400 seconds".into());
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialParity {
    #[default]
    None,
    Odd,
    Even,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialFlow {
    #[default]
    None,
    RtsCts,
    XonXoff,
}

/// Line-ending translation (same names as the engine's `Eol`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialEol {
    #[default]
    Keep,
    LfToCrLf,
    CrToCrLf,
    AnyToCrLf,
    CrToLf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SerialSession {
    /// Device name: `/dev/ttyUSB0`, `COM3`.
    pub port: String,
    #[serde(default = "default_baud")]
    pub baud: u32,
    /// 5 to 8.
    #[serde(default = "default_data_bits")]
    pub data_bits: u8,
    #[serde(default)]
    pub parity: SerialParity,
    /// 1 or 2.
    #[serde(default = "default_stop_bits")]
    pub stop_bits: u8,
    #[serde(default)]
    pub flow: SerialFlow,
    /// Translation of received data.
    #[serde(default)]
    pub rx_eol: SerialEol,
    /// Translation of typed data (Enter arrives as CR).
    #[serde(default)]
    pub tx_eol: SerialEol,
    #[serde(default, skip_serializing_if = "is_false")]
    pub local_echo: bool,
    /// Initial DTR / RTS level; `None` leaves the driver default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dtr: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rts: Option<bool>,
    /// Wait for the device to come back after it went away.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reconnect: bool,
    /// With reconnect: refuse a different USB device at the same name.
    #[serde(default = "t", skip_serializing_if = "is_true")]
    pub same_device_only: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for SerialSession {
    fn default() -> Self {
        SerialSession {
            port: String::new(),
            baud: 115_200,
            data_bits: 8,
            parity: SerialParity::None,
            stop_bits: 1,
            flow: SerialFlow::None,
            rx_eol: SerialEol::Keep,
            tx_eol: SerialEol::Keep,
            local_echo: false,
            dtr: None,
            rts: None,
            reconnect: false,
            same_device_only: true,
            extra: Extra::new(),
        }
    }
}

impl SerialSession {
    pub fn problem(&self) -> Option<String> {
        if self.port.trim().is_empty() {
            return Some("a serial bookmark needs a port".into());
        }
        if has_control_chars(&self.port) {
            return Some("the port name must not contain control characters".into());
        }
        if self.baud == 0 || self.baud > 100_000_000 {
            return Some("the baud rate must be between 1 and 100000000".into());
        }
        if !(5..=8).contains(&self.data_bits) {
            return Some("data bits must be 5, 6, 7 or 8".into());
        }
        if !(1..=2).contains(&self.stop_bits) {
            return Some("stop bits must be 1 or 2".into());
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Session logging
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    #[default]
    Off,
    /// Bytes as received, escape sequences included.
    Raw,
    /// What the terminal showed: escape sequences removed, valid UTF-8, no control characters.
    Text,
}

/// Global session-logging settings (machine-local: never exported, never imported).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogSettings {
    /// Whether new sessions log by default (a bookmark can override).
    pub mode: LogKind,
    /// Text logs: a time stamp on each line.
    pub timestamps: bool,
    /// Directory; empty = the default NekoTerm folder.
    pub directory: String,
    /// File name pattern: `{date}` `{time}` `{host}` `{title}` `{kind}`; the extension is `.log` or `.raw`.
    pub pattern: String,
    /// Rotate at this size in MiB; 0 = never.
    pub rotate_mib: u32,
    /// Rotated files to keep (at least 1 while rotation is on; see [`LogSettings::validate`]).
    pub keep: u32,
    /// Also log what is typed. Captures passwords typed at prompts that do not echo.
    pub log_input: bool,
}

pub const DEFAULT_LOG_PATTERN: &str = "{date}_{host}";

impl Default for LogSettings {
    fn default() -> Self {
        LogSettings {
            mode: LogKind::Off,
            timestamps: false,
            directory: String::new(),
            pattern: DEFAULT_LOG_PATTERN.into(),
            rotate_mib: 10,
            keep: 5,
            log_input: false,
        }
    }
}

impl LogSettings {
    pub fn validate(&self) -> std::result::Result<(), String> {
        if has_control_chars(&self.directory) {
            return Err("the log directory must not contain control characters".into());
        }
        if has_control_chars(&self.pattern)
            || self.pattern.contains(['/', '\\'])
            || self.pattern.contains("..")
        {
            return Err("the log file name pattern must be a plain file name".into());
        }
        if self.pattern.trim().is_empty() {
            return Err("the log file name pattern is empty".into());
        }
        if self.keep > 1000 || self.rotate_mib > 100_000 {
            return Err("log rotation settings are out of range".into());
        }
        // With rotation on, the full file becomes `name.1`; keeping none would delete the log at
        // every rotation. "Rotate at 0" is the way to say "never rotate".
        if self.rotate_mib > 0 && self.keep == 0 {
            return Err(
                "rotated files kept must be at least 1 (set \"Rotate at\" to 0 to never rotate)"
                    .into(),
            );
        }
        Ok(())
    }
}

/// Per-bookmark logging overrides. `None` = the global setting. There is no directory or file name
/// here: where files go is a machine decision, so an imported bookmark cannot choose it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<LogKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamps: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_input: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl LogOverrides {
    pub fn is_empty(&self) -> bool {
        self.mode.is_none() && self.timestamps.is_none() && self.log_input.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn telnet_defaults_and_round_trip() {
        let s: TelnetSession = serde_json::from_value(json!({"host": "h"})).unwrap();
        assert_eq!(
            (s.port, s.term.as_str(), s.binary, s.enter),
            (
                23,
                "xterm-256color",
                TelnetBinary::Accept,
                TelnetEnter::CrNul
            )
        );
        assert!(s.problem().is_none());
        let full = TelnetSession {
            host: "r".into(),
            port: 2323,
            binary: TelnetBinary::Request,
            enter: TelnetEnter::CrLf,
            lf_to_crlf: true,
            env: BTreeMap::from([("USER".into(), "x".into())]),
            login: Some(TelnetLogin {
                username: "admin".into(),
                require_remote_echo: false,
                extra: Extra::new(),
            }),
            connect_timeout_secs: Some(30),
            keepalive_secs: Some(0),
            ..Default::default()
        };
        let back: TelnetSession =
            serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
        assert_eq!(full, back);
        // None values are omitted from JSON; Some(0) is preserved.
        let minimal = serde_json::to_value(&s).unwrap();
        assert!(minimal.get("connect_timeout_secs").is_none());
        assert!(minimal.get("keepalive_secs").is_none());
        let full_val = serde_json::to_value(&full).unwrap();
        assert_eq!(full_val.get("connect_timeout_secs"), Some(&json!(30)));
        assert_eq!(full_val.get("keepalive_secs"), Some(&json!(0)));
    }

    #[test]
    fn telnet_problems() {
        let mut s = TelnetSession {
            host: "h".into(),
            ..Default::default()
        };
        s.host = " ".into();
        assert!(s.problem().is_some());
        s.host = "a b".into();
        assert!(s.problem().is_some());
        s.host = "h\n".into();
        assert!(s.problem().is_some());
        s.host = "h".into();
        s.port = 0;
        assert!(s.problem().is_some());
        s.port = 23;
        s.term = "x y".into();
        assert!(s.problem().is_some());
        s.term = "vt100".into();
        s.env.insert("A=B".into(), "1".into());
        assert!(s.problem().is_some());
        s.env.clear();
        s.env.insert("A".into(), "1\r".into());
        assert!(s.problem().is_some());
        s.env.clear();
        s.login = Some(TelnetLogin {
            username: "a\rb".into(),
            require_remote_echo: true,
            extra: Extra::new(),
        });
        assert!(s.problem().is_some());
        s.login = Some(TelnetLogin {
            username: "ab".into(),
            require_remote_echo: true,
            extra: Extra::new(),
        });
        assert!(s.problem().is_none());
        s.connect_timeout_secs = Some(0);
        assert!(s.problem().is_some());
        s.connect_timeout_secs = Some(601);
        assert!(s.problem().is_some());
        s.connect_timeout_secs = Some(1);
        assert!(s.problem().is_none());
        s.connect_timeout_secs = Some(600);
        assert!(s.problem().is_none());
        s.keepalive_secs = Some(86_401);
        assert!(s.problem().is_some());
        s.keepalive_secs = Some(0);
        assert!(s.problem().is_none());
        s.keepalive_secs = Some(86_400);
        assert!(s.problem().is_none());
    }

    #[test]
    fn serial_defaults_and_problems() {
        let s: SerialSession = serde_json::from_value(json!({"port": "/dev/ttyUSB0"})).unwrap();
        assert_eq!(
            (
                s.baud,
                s.data_bits,
                s.stop_bits,
                s.same_device_only,
                s.reconnect
            ),
            (115_200, 8, 1, true, false)
        );
        assert!(s.problem().is_none());
        for mutate in [
            (|s: &mut SerialSession| s.port = "  ".into()) as fn(&mut SerialSession),
            |s| s.port = "a\u{1b}b".into(),
            |s| s.baud = 0,
            |s| s.data_bits = 4,
            |s| s.data_bits = 9,
            |s| s.stop_bits = 3,
        ] {
            let mut x = s.clone();
            mutate(&mut x);
            assert!(x.problem().is_some());
        }
        let full = SerialSession {
            port: "COM3".into(),
            parity: SerialParity::Even,
            flow: SerialFlow::RtsCts,
            rx_eol: SerialEol::LfToCrLf,
            tx_eol: SerialEol::CrToCrLf,
            local_echo: true,
            dtr: Some(false),
            rts: Some(true),
            reconnect: true,
            same_device_only: false,
            ..Default::default()
        };
        let back: SerialSession =
            serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
        assert_eq!(full, back);
    }

    #[test]
    fn log_settings_validate() {
        assert!(LogSettings::default().validate().is_ok());
        for bad in ["../x", "a/b", "a\\b", "", "a\nb"] {
            let s = LogSettings {
                pattern: bad.into(),
                ..Default::default()
            };
            assert!(s.validate().is_err(), "{bad:?}");
        }
        assert!(LogSettings {
            directory: "a\u{0}b".into(),
            ..Default::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn keeping_no_rotated_files_is_refused_while_rotation_is_on() {
        let on = LogSettings {
            rotate_mib: 10,
            keep: 0,
            ..Default::default()
        };
        assert!(on.validate().unwrap_err().contains("at least 1"));
        let never = LogSettings {
            rotate_mib: 0,
            keep: 0,
            ..Default::default()
        };
        assert!(never.validate().is_ok(), "no rotation: keep is not used");
        assert!(LogSettings { keep: 1, ..on }.validate().is_ok());
    }
}
