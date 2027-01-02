//! UI-free Remote Desktop engine supporting VNC (RFB 3.3/3.7/3.8) and RDP (MS-RDPBCGR).
//!
//! Sessions run asynchronously on Tokio and write decoded pixels into a shared, strictly bounded
//! [`Framebuffer`], notifying callers via [`RemoteDesktopEvent`] and accepting input via
//! [`RemoteDesktopCommand`].

pub mod framebuffer;
pub(crate) mod liveness;

/// Ask the system to keep checking an idle connection: after 30 s of silence, a probe every 5 s,
/// six of them (about a minute in all), where the system lets that be set. A dead link then fails the read with a
/// timeout even when the protocol offers no question to ask (`liveness`). Best effort.
pub(crate) fn enable_tcp_keepalive(tcp: &tokio::net::TcpStream) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(std::time::Duration::from_secs(30))
        .with_interval(std::time::Duration::from_secs(5));
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "windows"
    ))]
    let ka = ka.with_retries(6);
    let _ = socket2::SockRef::from(tcp).set_tcp_keepalive(&ka);
}

/// The VNC bookmark's TLS check box, as its label reads in the editor and in the refusal text that
/// points at it. The stored key stays `tls_accept_self_signed`.
pub const VNC_TLS_LABEL: &str = "Require TLS, accept self-signed certificates";
pub mod rdp;
pub mod vnc;

pub use framebuffer::{
    DirtyRect, Framebuffer, MAX_FB_BYTES, MAX_FB_HEIGHT, MAX_FB_PIXELS, MAX_FB_WIDTH, PixelFormat,
    ZlibDecoder, validate_dimensions,
};

use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

/// Maximum clipboard payload accepted from or sent to a remote desktop server (1 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
/// Maximum desktop name length retained from a server.
pub const MAX_DESKTOP_NAME_LEN: usize = 256;

/// Remote desktop protocol selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RemoteDesktopProtocol {
    Vnc,
    Rdp,
}

impl RemoteDesktopProtocol {
    pub fn default_port(self) -> u16 {
        match self {
            RemoteDesktopProtocol::Vnc => 5900,
            RemoteDesktopProtocol::Rdp => 3389,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RemoteDesktopProtocol::Vnc => "VNC",
            RemoteDesktopProtocol::Rdp => "RDP",
        }
    }
}

/// RDP security protocol negotiation mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RdpSecurityMode {
    /// Offer CredSSP/NLA and TLS; accept whichever the server selects (never plaintext RDP).
    #[default]
    Auto,
    /// Require CredSSP/NLA (`PROTOCOL_HYBRID`); fail if the server cannot negotiate NLA.
    NlaOnly,
    /// Offer TLS only (`PROTOCOL_SSL`); fail if the server requires CredSSP/NLA.
    TlsOnly,
}

/// RDP clipboard redirection (`CLIPRDR`) mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RdpClipboardMode {
    /// Do not request the `cliprdr` virtual channel.
    #[default]
    Off,
    /// Open `cliprdr`, buffer incoming text, and transfer only on explicit user action.
    Manual,
    /// Open `cliprdr` and allow bidirectional clipboard synchronization.
    Bidirectional,
}

/// VNC encoding quality preset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VncQuality {
    Lossless,
    #[default]
    High,
    Medium,
    Low,
}

impl VncQuality {
    /// Parse a stored preset name leniently; empty or unknown values count as `High`.
    pub fn parse_lenient(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "lossless" => Self::Lossless,
            "high" => Self::High,
            "medium" => Self::Medium,
            "low" => Self::Low,
            _ => Self::High,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lossless => "lossless",
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }

    /// Stored bookmark form: empty string for the default (`High`) so bookmarks stay compact.
    pub fn as_stored_str(self) -> &'static str {
        match self {
            Self::High => "",
            other => other.as_str(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Lossless => "Lossless",
            Self::High => "High",
            Self::Medium => "Medium",
            Self::Low => "Low",
        }
    }
}

/// Uncompressed PCM audio format negotiated for RDP audio output (`rdpsnd`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
}

/// UI-free audio playback sink supplied by the app (`nekoterm-core` stays free of audio crates).
pub trait AudioSink: Send + Sync {
    fn open(&self, format: PcmFormat) -> Result<(), String>;
    /// Enqueue PCM bytes without blocking; returns the number of bytes accepted.
    fn push(&self, pcm: &[u8]) -> usize;
    fn close(&self);
}

/// Summary of an X.509 certificate presented during RDP or VNC (VeNCrypt) TLS negotiation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateInfo {
    pub host: String,
    pub port: u16,
    /// Raw SHA-256 digest of the leaf certificate DER bytes.
    pub sha256: [u8; 32],
    /// Formatted `SHA256:<base64-no-pad>` fingerprint.
    pub fingerprint: String,
    pub der_len: usize,
}

/// Callback invoked during TLS handshake to verify or approve a server certificate.
pub type CertVerifyCallback = Arc<dyn Fn(&CertificateInfo) -> Result<(), String> + Send + Sync>;

/// What [`CertPins::pin_if_absent`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinOutcome {
    /// Nothing was pinned for the host and port; this fingerprint is now.
    Pinned,
    /// Something was already pinned (a record that cannot be read back is an `Err`, not this);
    /// nothing was written. The caller compares.
    Existing(String),
}

/// How the certificate of a connection that is going ahead relates to the pin store: reported
/// once per RDP session start, before `Connected`, so the UI can say what was pinned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinStatus {
    /// Nothing was pinned for the host and port: this fingerprint is now.
    FirstUse(String),
    /// The server showed the pinned certificate (this fingerprint).
    Matched(String),
}

/// Where RDP leaf-certificate fingerprints are remembered (trust on first use). The fingerprint is
/// the `SHA256:<base64-no-pad>` text of [`CertificateInfo::fingerprint`]. Hosts compare
/// case-insensitively. Every `Err` means "cannot tell": the caller refuses the connection, it never
/// treats that as "nothing pinned".
pub trait CertPins: Send + Sync {
    /// The fingerprint pinned for `host:port` (`Ok(None)`: really nothing). Called inside the TLS
    /// handshake, so it must not block: answer from a snapshot taken before the connection started.
    fn pinned(&self, host: &str, port: u16) -> Result<Option<String>, String>;
    /// Pin `fingerprint` for `host:port` only if nothing is pinned for it, in one atomic step
    /// (compare and set). Never replaces a record. May block: the engine calls it off the
    /// async workers, after the handshake succeeded and before any credential is sent.
    fn pin_if_absent(&self, host: &str, port: u16, fingerprint: &str)
    -> Result<PinOutcome, String>;
}

/// Connection parameters for a VNC or RDP session.
#[derive(Clone)]
pub struct RemoteDesktopConfig {
    pub protocol: RemoteDesktopProtocol,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub domain: Option<String>,
    pub password: Option<Zeroizing<String>>,
    pub width: u16,
    pub height: u16,
    pub view_only: bool,
    pub connect_timeout: Duration,
    pub tls_accept_self_signed: bool,
    pub cert_verifier: Option<CertVerifyCallback>,
    /// Trust-on-first-use pins for the accepted self-signed certificate (RDP). Required when
    /// `tls_accept_self_signed` is set: without it the connection is refused (never "accept any
    /// certificate"). A `cert_verifier` callback, when set, replaces all of this: the callback
    /// alone decides and nothing is pinned.
    pub cert_pins: Option<Arc<dyn CertPins>>,
    pub security_mode: RdpSecurityMode,
    pub clipboard_mode: RdpClipboardMode,
    /// Negotiate the RDP Graphics Pipeline Extension (`MS-RDPEGFX`). Resolved by the app.
    pub gfx: bool,
    /// Audio playback sink for RDP sound (`rdpsnd`). `None` keeps audio redirection off.
    pub audio: Option<Arc<dyn AudioSink>>,
    /// Also share images over `cliprdr` when clipboard redirection is enabled.
    pub clipboard_images: bool,
    /// VNC encoding quality preset.
    pub vnc_quality: VncQuality,
}

impl Default for RemoteDesktopConfig {
    fn default() -> Self {
        Self {
            protocol: RemoteDesktopProtocol::Vnc,
            host: String::new(),
            port: 5900,
            username: None,
            domain: None,
            password: None,
            width: 1280,
            height: 720,
            view_only: false,
            connect_timeout: Duration::from_secs(15),
            tls_accept_self_signed: false,
            cert_verifier: None,
            cert_pins: None,
            security_mode: RdpSecurityMode::Auto,
            clipboard_mode: RdpClipboardMode::Off,
            gfx: false,
            audio: None,
            clipboard_images: false,
            vnc_quality: VncQuality::High,
        }
    }
}

impl fmt::Debug for RemoteDesktopConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteDesktopConfig")
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("domain", &self.domain)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("width", &self.width)
            .field("height", &self.height)
            .field("view_only", &self.view_only)
            .field("connect_timeout", &self.connect_timeout)
            .field("tls_accept_self_signed", &self.tls_accept_self_signed)
            .field("cert_verifier", &self.cert_verifier.is_some())
            .field("cert_pins", &self.cert_pins.is_some())
            .field("security_mode", &self.security_mode)
            .field("clipboard_mode", &self.clipboard_mode)
            .field("gfx", &self.gfx)
            .field("audio", &self.audio.is_some())
            .field("clipboard_images", &self.clipboard_images)
            .field("vnc_quality", &self.vnc_quality)
            .finish()
    }
}

impl RemoteDesktopConfig {
    pub fn validate(&self) -> Result<(), RemoteDesktopError> {
        let h = self.host.trim();
        if h.is_empty() || h.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(RemoteDesktopError::InvalidConfig(
                "host must be non-empty and free of spaces or control characters".into(),
            ));
        }
        if self.port == 0 {
            return Err(RemoteDesktopError::InvalidConfig(
                "port must be between 1 and 65535".into(),
            ));
        }
        validate_dimensions(self.width, self.height)?;
        Ok(())
    }
}

/// Errors produced by remote desktop sessions. Never contain secret material.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteDesktopError {
    InvalidConfig(String),
    InvalidDimensions {
        width: u16,
        height: u16,
    },
    RectOutOfBounds {
        x: u16,
        y: u16,
        width: u16,
        height: u16,
        fb_width: u16,
        fb_height: u16,
    },
    Connect(String),
    TimedOut,
    AuthRequired,
    AuthFailed(String),
    TlsRejected(String),
    /// The system did not accept the server's certificate. Nothing was sent. `fingerprint` is the
    /// certificate's (`SHA256:...`), `why` the TLS library's text (untrusted).
    CertRejected {
        fingerprint: String,
        fault: CertFault,
        why: String,
    },
    /// The certificate differs from the one pinned for this host and port; nothing was sent.
    CertChanged {
        old: String,
        new: String,
    },
    /// The pin store cannot be used for this host and port: a pin that cannot be read (a damaged
    /// record or list, two different records, an unreadable store) or a first pin that cannot be
    /// saved (a full list). Nothing was sent. The text is NekoTerm's.
    PinUnreadable(String),
    NegotiationFailed(String),
    Protocol(String),
    Io(String),
    /// The link is gone: the server stayed silent past the limit, or the system's keep-alive gave up.
    ConnectionLost(String),
}

impl fmt::Display for RemoteDesktopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RemoteDesktopError::InvalidConfig(m) => write!(f, "invalid configuration: {m}"),
            RemoteDesktopError::InvalidDimensions { width, height } => write!(
                f,
                "invalid remote desktop dimensions {width}x{height} (limit {MAX_FB_WIDTH}x{MAX_FB_HEIGHT}, {MAX_FB_PIXELS} pixels)"
            ),
            RemoteDesktopError::RectOutOfBounds {
                x,
                y,
                width,
                height,
                fb_width,
                fb_height,
            } => write!(
                f,
                "update rectangle ({x},{y} {width}x{height}) exceeds framebuffer ({fb_width}x{fb_height})"
            ),
            RemoteDesktopError::Connect(m) => write!(f, "connection failed: {m}"),
            RemoteDesktopError::TimedOut => write!(f, "connection timed out"),
            RemoteDesktopError::AuthRequired => write!(f, "password required"),
            RemoteDesktopError::AuthFailed(m) => write!(f, "authentication failed: {m}"),
            RemoteDesktopError::TlsRejected(m) => write!(f, "TLS certificate rejected: {m}"),
            RemoteDesktopError::CertRejected { why, .. } => {
                write!(f, "TLS certificate rejected: {why}")
            }
            RemoteDesktopError::CertChanged { old, new } => {
                write!(f, "TLS certificate changed (pinned {old}, presented {new})")
            }
            RemoteDesktopError::PinUnreadable(m) => {
                write!(f, "the pinned certificate cannot be read: {m}")
            }
            RemoteDesktopError::NegotiationFailed(m) => write!(f, "{m}"),
            RemoteDesktopError::Protocol(m) => write!(f, "protocol error: {m}"),
            RemoteDesktopError::Io(m) => write!(f, "I/O error: {m}"),
            RemoteDesktopError::ConnectionLost(m) => write!(f, "connection lost: {m}"),
        }
    }
}

impl std::error::Error for RemoteDesktopError {}

/// Structured cause of a remote desktop session disconnect.
/// Why the system refused a server certificate, from the type of the TLS error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertFault {
    /// Its issuer is not trusted (a self-made certificate): the one case the user may trust.
    NotTrusted,
    /// Expired, or not valid yet.
    Expired,
    /// Made for another name than the one connected to.
    WrongName,
    Revoked,
    /// Anything else (a bad signature, a broken chain).
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    /// Local user requested disconnect or dropped the command channel.
    ClientRequested,
    /// Server cleanly closed or deactivated the session.
    ServerClosed(String),
    /// Server requested authentication and no password was provided.
    AuthRequired,
    /// Server rejected the supplied credentials.
    AuthFailed(String),
    /// Connection or handshake timed out.
    TimedOut,
    /// Connection failed (e.g. refused, host unreachable).
    Connect(String),
    /// TLS certificate was rejected.
    TlsRejected(String),
    /// The system did not accept the server's certificate (see `RemoteDesktopError::CertRejected`).
    CertRejected {
        fingerprint: String,
        fault: CertFault,
        why: String,
    },
    /// The certificate differs from the pinned one (fingerprints as `SHA256:...`); the connection
    /// was dropped before any credential was sent.
    CertChanged { old: String, new: String },
    /// The stored pin for this host and port cannot be read; nothing was sent.
    PinUnreadable(String),
    /// Protocol or security negotiation failed.
    NegotiationFailed(String),
    /// Protocol or framing error.
    Protocol(String),
    /// Underlying I/O error.
    Io(String),
    /// An established connection went silent: no byte from the server for a minute, although it
    /// was asked a question meanwhile (`liveness`). The text says so, in NekoTerm's own words.
    ConnectionLost(String),
    /// Configuration or other error.
    Other(String),
}

impl fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DisconnectReason::ClientRequested => write!(f, "Disconnected"),
            DisconnectReason::ServerClosed(m) => {
                if m.is_empty() {
                    write!(f, "Server closed the connection")
                } else {
                    write!(f, "{m}")
                }
            }
            DisconnectReason::AuthRequired => write!(f, "password required"),
            DisconnectReason::AuthFailed(m) => write!(f, "authentication failed: {m}"),
            DisconnectReason::TimedOut => write!(f, "connection timed out"),
            DisconnectReason::Connect(m) => write!(f, "connection failed: {m}"),
            DisconnectReason::TlsRejected(m) => write!(f, "TLS certificate rejected: {m}"),
            DisconnectReason::CertRejected { why, .. } => {
                write!(f, "TLS certificate rejected: {why}")
            }
            DisconnectReason::CertChanged { old, new } => {
                write!(f, "TLS certificate changed (pinned {old}, presented {new})")
            }
            DisconnectReason::PinUnreadable(m) => {
                write!(f, "the pinned certificate cannot be read: {m}")
            }
            DisconnectReason::NegotiationFailed(m) => write!(f, "{m}"),
            DisconnectReason::Protocol(m) => write!(f, "protocol error: {m}"),
            DisconnectReason::Io(m) => write!(f, "I/O error: {m}"),
            DisconnectReason::ConnectionLost(m) => write!(f, "{m}"),
            DisconnectReason::Other(m) => write!(f, "{m}"),
        }
    }
}

impl From<&RemoteDesktopError> for DisconnectReason {
    fn from(err: &RemoteDesktopError) -> Self {
        match err {
            RemoteDesktopError::AuthRequired => DisconnectReason::AuthRequired,
            RemoteDesktopError::AuthFailed(m) => DisconnectReason::AuthFailed(m.clone()),
            RemoteDesktopError::TimedOut => DisconnectReason::TimedOut,
            RemoteDesktopError::Connect(m) => DisconnectReason::Connect(m.clone()),
            RemoteDesktopError::TlsRejected(m) => DisconnectReason::TlsRejected(m.clone()),
            RemoteDesktopError::CertRejected {
                fingerprint,
                fault,
                why,
            } => DisconnectReason::CertRejected {
                fingerprint: fingerprint.clone(),
                fault: *fault,
                why: why.clone(),
            },
            RemoteDesktopError::CertChanged { old, new } => DisconnectReason::CertChanged {
                old: old.clone(),
                new: new.clone(),
            },
            RemoteDesktopError::PinUnreadable(m) => DisconnectReason::PinUnreadable(m.clone()),
            RemoteDesktopError::NegotiationFailed(m) => {
                DisconnectReason::NegotiationFailed(m.clone())
            }
            RemoteDesktopError::Protocol(m) => DisconnectReason::Protocol(m.clone()),
            RemoteDesktopError::Io(m) => DisconnectReason::Io(m.clone()),
            RemoteDesktopError::ConnectionLost(m) => DisconnectReason::ConnectionLost(m.clone()),
            RemoteDesktopError::InvalidConfig(_)
            | RemoteDesktopError::InvalidDimensions { .. }
            | RemoteDesktopError::RectOutOfBounds { .. } => {
                DisconnectReason::Other(err.to_string())
            }
        }
    }
}

/// The security a session really ended up with (not what was asked for).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NegotiatedSecurity {
    /// CredSSP / NLA: the user is authenticated before the session starts, and the password does
    /// not travel in the Client Info PDU.
    Nla,
    /// Plain TLS (Enhanced RDP Security without CredSSP): the password goes in the Client Info PDU.
    Tls,
    /// VNC: VeNCrypt, the whole session inside TLS with a checked certificate.
    VeNCrypt,
    /// VNC: the classic VNC password; nothing is encrypted and the check is a weak DES challenge.
    VncPassword,
    /// VNC: no login and no encryption.
    VncNone,
}

impl NegotiatedSecurity {
    /// The short name shown to the user.
    pub fn label(self) -> &'static str {
        match self {
            NegotiatedSecurity::Nla => "NLA",
            NegotiatedSecurity::Tls => "TLS only",
            NegotiatedSecurity::VeNCrypt => "VeNCrypt (TLS)",
            NegotiatedSecurity::VncPassword => "VNC password, not encrypted",
            NegotiatedSecurity::VncNone => "No login, not encrypted",
        }
    }
}

/// Events emitted by a running remote desktop session toward the UI.
#[derive(Clone, PartialEq, Eq)]
pub enum RemoteDesktopEvent {
    Connected {
        desktop_name: String,
        width: u16,
        height: u16,
        /// What was negotiated: NLA or TLS for RDP, VeNCrypt, the VNC password or nothing for VNC.
        security: Option<NegotiatedSecurity>,
    },
    FrameUpdated {
        dirty: DirtyRect,
    },
    Resized {
        width: u16,
        height: u16,
    },
    DynamicResizeSupported(bool),
    /// What the session did with one `RemoteDesktopCommand::RequestResize`, or that a layout it
    /// sent got no answer. Every `RequestResize` gets exactly one outcome.
    ResizeOutcome(ResizeOutcome),
    Bell,
    /// A typed character was not sent: it has no scancode (not on the US layout) and the RDP server
    /// takes no Unicode keyboard input. Sent once per session.
    UnicodeInputUnavailable,
    ServerClipboard(String),
    /// The remote clipboard offered an image; fetch on user request with `RequestClipboardImage`.
    ServerClipboardImageOffered,
    /// The remote clipboard no longer offers an image (replaced by non-image or local clipboard).
    ServerClipboardImageCleared,
    /// Re-encoded PNG bytes received from the remote clipboard on user request.
    ServerClipboardImage(Arc<[u8]>),
    /// A user-requested remote clipboard image fetch failed (refused, invalid, or exceeded limit).
    ServerClipboardImageFailed,
    /// Terminal event: the RDP graphics pipeline sent an unsupported codec id (e.g. AVC) and the
    /// session ended; no separate `Disconnected` event follows.
    GraphicsUnsupported {
        codec: u16,
    },
    /// Cumulative counts of files read from and written to the shared folder in this session.
    FolderActivity {
        read: u64,
        written: u64,
    },
    /// Folder sharing ended for this session (user stopped it or channel closed).
    FolderSharingStopped,
    /// What the pin store said about the server's certificate (RDP with a pin store only), sent
    /// once after the TLS handshake and before `Connected`.
    CertPin(PinStatus),
    Disconnected(DisconnectReason),
}

impl fmt::Debug for RemoteDesktopEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connected {
                desktop_name,
                width,
                height,
                security,
            } => f
                .debug_struct("Connected")
                .field("desktop_name", desktop_name)
                .field("width", width)
                .field("height", height)
                .field("security", security)
                .finish(),
            Self::FrameUpdated { dirty } => f
                .debug_struct("FrameUpdated")
                .field("dirty", dirty)
                .finish(),
            Self::Resized { width, height } => f
                .debug_struct("Resized")
                .field("width", width)
                .field("height", height)
                .finish(),
            Self::DynamicResizeSupported(v) => {
                f.debug_tuple("DynamicResizeSupported").field(v).finish()
            }
            Self::ResizeOutcome(o) => f.debug_tuple("ResizeOutcome").field(o).finish(),
            Self::Bell => f.write_str("Bell"),
            Self::UnicodeInputUnavailable => f.write_str("UnicodeInputUnavailable"),
            Self::ServerClipboard(s) => write!(f, "ServerClipboard([REDACTED {} bytes])", s.len()),
            Self::ServerClipboardImageOffered => f.write_str("ServerClipboardImageOffered"),
            Self::ServerClipboardImageCleared => f.write_str("ServerClipboardImageCleared"),
            Self::ServerClipboardImage(b) => {
                write!(f, "ServerClipboardImage([REDACTED {} bytes])", b.len())
            }
            Self::ServerClipboardImageFailed => f.write_str("ServerClipboardImageFailed"),
            Self::GraphicsUnsupported { codec } => f
                .debug_struct("GraphicsUnsupported")
                .field("codec", codec)
                .finish(),
            Self::FolderActivity { read, written } => f
                .debug_struct("FolderActivity")
                .field("read", read)
                .field("written", written)
                .finish(),
            Self::FolderSharingStopped => f.write_str("FolderSharingStopped"),
            Self::CertPin(s) => f.debug_tuple("CertPin").field(s).finish(),
            Self::Disconnected(r) => f.debug_tuple("Disconnected").field(r).finish(),
        }
    }
}

/// What became of a desktop resize the UI asked for (`RemoteDesktopCommand::RequestResize`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResizeOutcome {
    /// The `id` of the `RequestResize` this answers. The UI applies an outcome only to the request
    /// with this id, so an outcome for an earlier request of the same size cannot end a newer one.
    pub id: u64,
    /// The size the UI asked for, as given in `RequestResize`.
    pub asked: (u16, u16),
    pub result: ResizeResult,
}

/// See [`ResizeOutcome`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeResult {
    /// A monitor layout for `size` (after alignment and area scaling) was sent to the server.
    Sent { size: (u16, u16) },
    /// Not sent: after alignment the desktop is already at `size`.
    AlreadyAtSize { size: (u16, u16) },
    /// Not sent: a layout for the same aligned `size` is already waiting for the server.
    InFlight { size: (u16, u16) },
    /// Not sent: the server has no Display Control channel.
    Unsupported,
    /// Not sent: the session is view-only.
    ViewOnly,
    /// Not sent: a newer request replaced this one while the server was reactivating.
    Superseded,
    /// Not sent: `RemoteDesktopCommand::CancelResize` dropped it.
    Cancelled,
    /// The layout for `size` was sent but the server did not resize within
    /// `rdp::display_control::RESIZE_ANSWER_WAIT`; the session no longer waits for it.
    NoAnswer { size: (u16, u16) },
}

/// Commands sent from the UI to a running remote desktop session.
#[derive(Clone, PartialEq, Eq)]
pub enum RemoteDesktopCommand {
    Pointer {
        x: u16,
        y: u16,
        buttons: u8,
    },
    Key {
        keysym: u32,
        scancode: u16,
        down: bool,
    },
    SendCtrlAltDel,
    ClientClipboard(String),
    /// Send local PNG image bytes to the remote clipboard.
    ClientClipboardImage(Arc<[u8]>),
    /// Fetch the remote clipboard image currently offered by the server.
    RequestClipboardImage,
    SetClipboardEnabled(bool),
    /// Mute or unmute remote audio playback for this session.
    SetAudioMuted(bool),
    /// Stop folder sharing for the remainder of this session.
    StopFolderSharing,
    /// Change the VNC encoding quality preset mid-session.
    SetVncQuality(VncQuality),
    RequestResize {
        width: u16,
        height: u16,
        /// Chosen by the UI, echoed in the request's `ResizeOutcome`.
        id: u64,
    },
    /// Drop a resize queued during a reactivation and stop waiting for one in flight (sent when
    /// Auto-resize is turned off or view-only on).
    CancelResize,
    SetViewOnly(bool),
    Disconnect,
}

impl fmt::Debug for RemoteDesktopCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pointer { x, y, buttons } => f
                .debug_struct("Pointer")
                .field("x", x)
                .field("y", y)
                .field("buttons", buttons)
                .finish(),
            Self::Key {
                keysym,
                scancode,
                down,
            } => f
                .debug_struct("Key")
                .field("keysym", keysym)
                .field("scancode", scancode)
                .field("down", down)
                .finish(),
            Self::SendCtrlAltDel => f.write_str("SendCtrlAltDel"),
            Self::ClientClipboard(s) => write!(f, "ClientClipboard([REDACTED {} bytes])", s.len()),
            Self::ClientClipboardImage(b) => {
                write!(f, "ClientClipboardImage([REDACTED {} bytes])", b.len())
            }
            Self::RequestClipboardImage => f.write_str("RequestClipboardImage"),
            Self::SetClipboardEnabled(v) => f.debug_tuple("SetClipboardEnabled").field(v).finish(),
            Self::SetAudioMuted(v) => f.debug_tuple("SetAudioMuted").field(v).finish(),
            Self::StopFolderSharing => f.write_str("StopFolderSharing"),
            Self::SetVncQuality(q) => f.debug_tuple("SetVncQuality").field(q).finish(),
            Self::RequestResize { width, height, id } => f
                .debug_struct("RequestResize")
                .field("width", width)
                .field("height", height)
                .field("id", id)
                .finish(),
            Self::CancelResize => f.write_str("CancelResize"),
            Self::SetViewOnly(v) => f.debug_tuple("SetViewOnly").field(v).finish(),
            Self::Disconnect => f.write_str("Disconnect"),
        }
    }
}

/// Sanitize untrusted server text (desktop name, reason string) into single-line plain text.
pub fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut count = 0usize;
    let mut pending_space = false;
    for c in raw.chars() {
        if is_bidi_or_hidden(c) {
            continue;
        }
        if c == '\n' || c == '\r' || c == '\t' || c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if c.is_control() {
            continue;
        }
        if pending_space {
            if count >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(c);
        count += 1;
    }
    out
}

/// Sanitize untrusted server clipboard text while keeping normal line breaks and tabs.
pub fn sanitize_clipboard(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_CLIPBOARD_BYTES));
    for c in raw.chars() {
        if is_bidi_or_hidden(c) {
            continue;
        }
        if c.is_control() && !matches!(c, '\n' | '\r' | '\t') {
            continue;
        }
        if out.len() + c.len_utf8() > MAX_CLIPBOARD_BYTES {
            break;
        }
        out.push(c);
    }
    out
}

fn is_bidi_or_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();
static RUNTIME_INIT: Mutex<()> = Mutex::new(());

fn runtime_handle() -> Result<Handle, RemoteDesktopError> {
    if let Ok(h) = Handle::try_current() {
        return Ok(h);
    }
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt.handle().clone());
    }
    let _g = RUNTIME_INIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt.handle().clone());
    }
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    let rt = Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(16)
        .thread_keep_alive(Duration::from_secs(10))
        .thread_name("nekoterm-rdp")
        .enable_all()
        .build()
        .map_err(|e| RemoteDesktopError::Io(format!("could not start runtime: {e}")))?;
    let _ = RUNTIME.set(rt);
    RUNTIME
        .get()
        .map(|r| r.handle().clone())
        .ok_or_else(|| RemoteDesktopError::Io("runtime missing after init".into()))
}

pub(crate) fn send_frame_updated(tx: &mpsc::Sender<RemoteDesktopEvent>, dirty: DirtyRect) {
    if dirty.is_empty() {
        return;
    }
    // Coalesce if channel is full: the shared Framebuffer already holds the newest pixels.
    let _ = tx.try_send(RemoteDesktopEvent::FrameUpdated { dirty });
}

/// Handle to a running VNC or RDP session.
pub struct RemoteDesktopSession {
    protocol: RemoteDesktopProtocol,
    fb: Arc<Mutex<Framebuffer>>,
    cmd_tx: mpsc::Sender<RemoteDesktopCommand>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl RemoteDesktopSession {
    /// Start a VNC or RDP session in a background Tokio task, returning the session handle and
    /// an event receiver.
    pub fn connect(
        config: RemoteDesktopConfig,
    ) -> Result<(Self, mpsc::Receiver<RemoteDesktopEvent>), RemoteDesktopError> {
        config.validate()?;
        let rt = runtime_handle()?;
        let init_w = config.width.clamp(1, MAX_FB_WIDTH);
        let init_h = config.height.clamp(1, MAX_FB_HEIGHT);
        let fb = Arc::new(Mutex::new(Framebuffer::new(init_w, init_h)?));
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        let (ev_tx, ev_rx) = mpsc::channel(256);
        let protocol = config.protocol;
        let fb_task = Arc::clone(&fb);

        let task = rt.spawn(async move {
            let res = match config.protocol {
                RemoteDesktopProtocol::Vnc => {
                    vnc::run_session(config, Arc::clone(&fb_task), cmd_rx, ev_tx.clone()).await
                }
                RemoteDesktopProtocol::Rdp => {
                    rdp::run_session(config, Arc::clone(&fb_task), cmd_rx, ev_tx.clone()).await
                }
            };
            if let Err(err) = res {
                let _ = ev_tx
                    .send(RemoteDesktopEvent::Disconnected(DisconnectReason::from(
                        &err,
                    )))
                    .await;
            }
        });

        Ok((
            Self {
                protocol,
                fb,
                cmd_tx,
                task: Some(task),
            },
            ev_rx,
        ))
    }

    pub fn protocol(&self) -> RemoteDesktopProtocol {
        self.protocol
    }

    /// Snapshot the current framebuffer pixels as `(width, height, bgra_bytes)`.
    pub fn snapshot_bgra(&self) -> (u16, u16, Vec<u8>) {
        let guard = self
            .fb
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.snapshot_bgra()
    }

    pub fn framebuffer(&self) -> &Arc<Mutex<Framebuffer>> {
        &self.fb
    }

    pub fn try_send(&self, cmd: RemoteDesktopCommand) -> bool {
        self.cmd_tx.try_send(cmd).is_ok()
    }

    pub async fn send(&self, cmd: RemoteDesktopCommand) -> bool {
        self.cmd_tx.send(cmd).await.is_ok()
    }

    pub fn disconnect(&self) {
        let _ = self.cmd_tx.try_send(RemoteDesktopCommand::Disconnect);
        if let Some(handle) = &self.task {
            handle.abort();
        }
    }

    #[doc(hidden)]
    pub fn new_loopback_for_test(
        protocol: RemoteDesktopProtocol,
        width: u16,
        height: u16,
    ) -> Result<(Self, mpsc::Receiver<RemoteDesktopCommand>), RemoteDesktopError> {
        let init_w = width.clamp(1, MAX_FB_WIDTH);
        let init_h = height.clamp(1, MAX_FB_HEIGHT);
        let fb = Arc::new(Mutex::new(Framebuffer::new(init_w, init_h)?));
        let (cmd_tx, cmd_rx) = mpsc::channel(256);
        Ok((
            Self {
                protocol,
                fb,
                cmd_tx,
                task: None,
            },
            cmd_rx,
        ))
    }
}

impl Drop for RemoteDesktopSession {
    fn drop(&mut self) {
        let _ = self.cmd_tx.try_send(RemoteDesktopCommand::Disconnect);
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_debug_redacts_password() {
        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "rdp.example".into(),
            port: 3389,
            username: Some("alice".into()),
            domain: Some("CORP".into()),
            password: Some(Zeroizing::new("hunter2-secret".into())),
            ..Default::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("hunter2-secret"), "{dbg}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
    }

    #[test]
    fn sanitize_strips_control_and_bidi_chars() {
        let dirty = "Desk\u{202e}top\n\x1b One\t\x07";
        assert_eq!(sanitize_text(dirty, 80), "Desktop One");
        let ansi = sanitize_text("Host\x1b[31mName\x00", 80);
        assert!(!ansi.contains('\x1b') && !ansi.contains('\x00'), "{ansi}");
        let clip = "hello\u{202e}\nworld\x00\x07\t!";
        assert_eq!(sanitize_clipboard(clip), "hello\nworld\t!");
    }

    #[tokio::test]
    async fn dropping_session_aborts_background_task() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            // Hold socket open without sending anything so handshake blocks.
            let mut buf = [0u8; 16];
            let _ =
                tokio::io::AsyncReadExt::read(&mut tokio::io::BufReader::new(sock), &mut buf).await;
        });

        let cfg = RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Vnc,
            host: "127.0.0.1".into(),
            port,
            connect_timeout: Duration::from_secs(60),
            ..Default::default()
        };
        let (session, mut ev_rx) = RemoteDesktopSession::connect(cfg).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(session);

        // Event channel closes promptly because the spawned task was aborted (not waiting 60s).
        let res = tokio::time::timeout(Duration::from_secs(1), ev_rx.recv())
            .await
            .expect("dropping session must abort task promptly");
        assert!(res.is_none());
        let _ = tokio::time::timeout(Duration::from_secs(1), srv).await;
    }

    /// Both protocols turn the system's keep-alive on for their socket, (the intervals themselves cannot be read back).
    #[tokio::test]
    async fn the_socket_is_kept_alive_at_the_system_level() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let sock = socket2::SockRef::from(&tcp);
        assert!(!sock.keepalive().unwrap());
        enable_tcp_keepalive(&tcp);
        assert!(sock.keepalive().unwrap());
    }

    #[test]
    fn a_lost_link_says_so_once() {
        let silent = RemoteDesktopError::ConnectionLost("no data from the server for 60 s".into());
        assert_eq!(
            silent.to_string(),
            "connection lost: no data from the server for 60 s"
        );
    }

    #[test]
    fn vnc_quality_parses_leniently_and_round_trips() {
        for q in [
            VncQuality::Lossless,
            VncQuality::High,
            VncQuality::Medium,
            VncQuality::Low,
        ] {
            assert_eq!(VncQuality::parse_lenient(q.as_str()), q);
            assert_eq!(
                VncQuality::parse_lenient(&format!("  {}  ", q.as_str().to_uppercase())),
                q
            );
            assert!(!q.label().is_empty());
        }
        assert_eq!(VncQuality::default(), VncQuality::High);
        assert_eq!(VncQuality::High.as_stored_str(), "");
        assert_eq!(VncQuality::Lossless.as_stored_str(), "lossless");
        assert_eq!(VncQuality::parse_lenient(""), VncQuality::High);
        assert_eq!(VncQuality::parse_lenient("future_preset"), VncQuality::High);
    }

    #[test]
    fn debug_redacts_clipboard_text_and_bounds_image_bytes() {
        let ev_txt = RemoteDesktopEvent::ServerClipboard("secret-clip-text".into());
        let ev_img =
            RemoteDesktopEvent::ServerClipboardImage(Arc::from([0x89u8, 0x50, 0x4e, 0x47]));
        let cmd_txt = RemoteDesktopCommand::ClientClipboard("local-secret-pw".into());
        let cmd_img = RemoteDesktopCommand::ClientClipboardImage(Arc::from(vec![42u8; 4096]));

        let s_ev_txt = format!("{ev_txt:?}");
        let s_ev_img = format!("{ev_img:?}");
        let s_cmd_txt = format!("{cmd_txt:?}");
        let s_cmd_img = format!("{cmd_img:?}");

        assert!(!s_ev_txt.contains("secret-clip-text"), "{s_ev_txt}");
        assert!(s_ev_txt.contains("REDACTED 16 bytes"), "{s_ev_txt}");
        assert!(!s_ev_img.contains("137"), "{s_ev_img}");
        assert!(s_ev_img.contains("REDACTED 4 bytes"), "{s_ev_img}");
        assert!(!s_cmd_txt.contains("local-secret-pw"), "{s_cmd_txt}");
        assert!(s_cmd_txt.contains("REDACTED 15 bytes"), "{s_cmd_txt}");
        assert!(s_cmd_img.len() < 80, "{s_cmd_img}");
        assert!(s_cmd_img.contains("REDACTED 4096 bytes"), "{s_cmd_img}");
    }

    #[test]
    fn config_defaults_keep_new_features_off() {
        let cfg = RemoteDesktopConfig::default();
        assert!(!cfg.gfx);
        assert!(cfg.audio.is_none());
        assert!(!cfg.clipboard_images);
        assert_eq!(cfg.vnc_quality, VncQuality::High);
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("gfx: false"), "{dbg}");
        assert!(dbg.contains("audio: false"), "{dbg}");
        assert!(dbg.contains("clipboard_images: false"), "{dbg}");
        assert!(dbg.contains("vnc_quality: High"), "{dbg}");
    }
}
