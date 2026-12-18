//! A small hostile SSH server (russh's server side) for tests that need a peer which misbehaves:
//! keyboard-interactive prompts that impersonate NekoTerm, banner floods, channels opened
//! toward the client that were never requested. Needs no docker.
#![allow(dead_code)]

use russh::keys::PrivateKey;
use russh::server::{self, Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

/// Throwaway host key, generated for these tests only.
const HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdugAAAJgV8A77FfAO
+wAAAAtzc2gtZWQyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdug
AAAEDOHu5L0+UWR0iDjQOFuLJSa7JndXqvoaVF8WZjpQMDYyGlG845tG/y08Ki0GWEx3cl
LXtCwHqkuZ5NcKdY0V26AAAAEWhvc3RpbGUtdGVzdC1vbmx5AQIDBA==
-----END OPENSSH PRIVATE KEY-----
";

/// name, instructions, prompts `(text, echo)`
pub type KbdRound = (String, String, Vec<(String, bool)>);

/// One SFTP request as the hostile server saw it: packet type, request id, and what follows the id.
pub struct SftpReq {
    pub ty: u8,
    pub id: u32,
    pub body: Vec<u8>,
}

/// Decides what the hostile SFTP server sends back: raw frames (length prefix included, see
/// [`sftp_frames`]), possibly none (a server that stops answering), several (unsolicited or
/// duplicate replies) or broken ones.
pub type SftpHandler = Arc<dyn Fn(&SftpReq) -> Vec<Vec<u8>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct Behavior {
    /// Serve the `sftp` subsystem with this handler (the version exchange is automatic).
    pub sftp: Option<SftpHandler>,
    /// Extensions announced in the VERSION reply: `(name, data)`.
    pub sftp_extensions: Vec<(String, String)>,
    pub banner: Option<String>,
    /// A keyboard-interactive round: name, instructions, prompts `(text, echo)`.
    pub kbd: Option<KbdRound>,
    /// Answer an `x11-req` with failure instead of success.
    pub deny_x11: bool,
    /// Wait this long (ms) before answering an `x11-req`.
    pub x11_reply_delay_ms: u64,
    /// Wait this long (ms) before answering a `tcpip-forward` request.
    pub tcpip_forward_delay_ms: u64,
}

/// What the server asks of the client after login.
#[derive(Clone, Debug)]
pub enum Probe {
    X11,
    Agent,
    Session,
    DirectTcpip,
    ForwardedTcpip { address: String, port: u32 },
}

#[derive(Default)]
struct Shared {
    handle: Mutex<Option<server::Handle>>,
    /// Channels the client accepted (kept open on purpose).
    held: Mutex<Vec<Channel<Msg>>>,
    forwards: Mutex<Vec<(String, u32)>>,
    cancels: Mutex<Vec<(String, u32)>>,
    answers: Mutex<Vec<Vec<String>>>,
    /// `(protocol, cookie, screen)` of every `x11-req` the client made.
    x11_requests: Mutex<Vec<(String, String, u32)>>,
}

pub struct Hostile {
    pub port: u16,
    shared: Arc<Shared>,
    _task: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
struct Srv {
    behavior: Behavior,
    shared: Arc<Shared>,
    /// Bytes received on the SFTP channel, not yet a whole frame.
    sftp_buf: Vec<u8>,
}

impl server::Server for Srv {
    type Handler = Srv;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Srv {
        self.clone()
    }
}

impl server::Handler for Srv {
    type Error = russh::Error;

    async fn authentication_banner(&mut self) -> Result<Option<String>, Self::Error> {
        Ok(self.behavior.banner.clone())
    }

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        if self.behavior.kbd.is_some() {
            Ok(Auth::Reject {
                proceed_with_methods: Some(MethodSet::from(&[MethodKind::KeyboardInteractive][..])),
                partial_success: false,
            })
        } else {
            Ok(Auth::Accept)
        }
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _user: &str,
        _submethods: &str,
        response: Option<server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        match response {
            None => {
                let (name, instr, prompts) = self.behavior.kbd.clone().unwrap_or_default();
                Ok(Auth::Partial {
                    name: Cow::Owned(name),
                    instructions: Cow::Owned(instr),
                    prompts: Cow::Owned(
                        prompts
                            .into_iter()
                            .map(|(t, e)| (Cow::Owned(t), e))
                            .collect(),
                    ),
                })
            }
            Some(r) => {
                let answers: Vec<String> =
                    r.map(|b| String::from_utf8_lossy(&b).to_string()).collect();
                self.shared.answers.lock().unwrap().push(answers);
                Ok(Auth::Accept)
            }
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp" && self.behavior.sftp.is_some() {
            session.channel_success(channel)?;
        } else {
            session.channel_failure(channel)?;
        }
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(handler) = self.behavior.sftp.clone() else {
            return Ok(());
        };
        self.sftp_buf.extend_from_slice(data);
        loop {
            if self.sftp_buf.len() < 4 {
                return Ok(());
            }
            let n = u32::from_be_bytes([
                self.sftp_buf[0],
                self.sftp_buf[1],
                self.sftp_buf[2],
                self.sftp_buf[3],
            ]) as usize;
            if self.sftp_buf.len() < 4 + n {
                return Ok(());
            }
            let frame: Vec<u8> = self.sftp_buf.drain(..4 + n).skip(4).collect();
            let Some(&ty) = frame.first() else { continue };
            let replies = if ty == 1 {
                let mut body = vec![2u8, 0, 0, 0, 3];
                for (k, v) in &self.behavior.sftp_extensions {
                    body.extend_from_slice(&(k.len() as u32).to_be_bytes());
                    body.extend_from_slice(k.as_bytes());
                    body.extend_from_slice(&(v.len() as u32).to_be_bytes());
                    body.extend_from_slice(v.as_bytes());
                }
                let mut f = (body.len() as u32).to_be_bytes().to_vec();
                f.extend_from_slice(&body);
                vec![f]
            } else if frame.len() >= 5 {
                let id = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]);
                handler(&SftpReq {
                    ty,
                    id,
                    body: frame[5..].to_vec(),
                })
            } else {
                Vec::new()
            };
            for r in replies {
                session.data(channel, r)?;
            }
        }
    }

    async fn auth_succeeded(&mut self, session: &mut Session) -> Result<(), Self::Error> {
        *self.shared.handle.lock().unwrap() = Some(session.handle());
        Ok(())
    }

    async fn x11_request(
        &mut self,
        channel: ChannelId,
        _single_connection: bool,
        x11_auth_protocol: &str,
        x11_auth_cookie: &str,
        x11_screen_number: u32,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.shared.x11_requests.lock().unwrap().push((
            x11_auth_protocol.to_string(),
            x11_auth_cookie.to_string(),
            x11_screen_number,
        ));
        if self.behavior.x11_reply_delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(
                self.behavior.x11_reply_delay_ms,
            ))
            .await;
        }
        if self.behavior.deny_x11 {
            session.channel_failure(channel)?;
        } else {
            session.channel_success(channel)?;
        }
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.shared
            .forwards
            .lock()
            .unwrap()
            .push((address.to_string(), *port));
        if self.behavior.tcpip_forward_delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(
                self.behavior.tcpip_forward_delay_ms,
            ))
            .await;
        }
        Ok(true)
    }

    async fn cancel_tcpip_forward(
        &mut self,
        address: &str,
        port: u32,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.shared
            .cancels
            .lock()
            .unwrap()
            .push((address.to_string(), port));
        Ok(true)
    }
}

impl Hostile {
    pub async fn start(behavior: Behavior) -> Hostile {
        let key = PrivateKey::from_openssh(HOST_KEY).expect("test host key");
        let config = Arc::new(server::Config {
            keys: vec![key],
            auth_rejection_time: std::time::Duration::from_millis(0),
            auth_rejection_time_initial: Some(std::time::Duration::from_millis(0)),
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind hostile");
        let port = listener.local_addr().expect("addr").port();
        let shared = Arc::new(Shared::default());
        let mut srv = Srv {
            behavior,
            shared: shared.clone(),
            sftp_buf: Vec::new(),
        };
        let task = tokio::spawn(async move {
            let _ = srv.run_on_socket(config, &listener).await;
        });
        Hostile {
            port,
            shared,
            _task: task,
        }
    }

    /// Wait until a client has logged in.
    pub async fn wait_logged_in(&self) {
        for _ in 0..200 {
            if self.shared.handle.lock().unwrap().is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("no client logged in to the hostile server");
    }

    /// Open a channel toward the client. `Ok` means the client accepted it.
    pub async fn probe(&self, p: &Probe) -> Result<(), String> {
        self.wait_logged_in().await;
        let h = self.shared.handle.lock().unwrap().clone().expect("handle");
        let r = match p {
            Probe::X11 => h.channel_open_x11("203.0.113.9", 6000).await,
            Probe::Agent => h.channel_open_agent().await,
            Probe::Session => h.channel_open_session().await,
            Probe::DirectTcpip => {
                h.channel_open_direct_tcpip("127.0.0.1", 22, "203.0.113.9", 1)
                    .await
            }
            Probe::ForwardedTcpip { address, port } => {
                h.channel_open_forwarded_tcpip(address.clone(), *port, "203.0.113.9", 1234)
                    .await
            }
        };
        match r {
            Ok(ch) => {
                self.shared.held.lock().unwrap().push(ch);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// `(protocol, cookie, screen)` of every `x11-req` the client sent.
    pub fn x11_requests(&self) -> Vec<(String, String, u32)> {
        self.shared.x11_requests.lock().unwrap().clone()
    }

    /// Open an X11 channel toward the client and hand it to the caller (not kept). `Err` is the
    /// client's refusal.
    pub async fn open_x11_channel(&self) -> Result<Channel<Msg>, String> {
        self.wait_logged_in().await;
        let h = self.shared.handle.lock().unwrap().clone().expect("handle");
        h.channel_open_x11("203.0.113.9", 6000)
            .await
            .map_err(|e| e.to_string())
    }

    /// `(address, port)` of every `tcpip-forward` request the client made.
    pub fn forward_requests(&self) -> Vec<(String, u32)> {
        self.shared.forwards.lock().unwrap().clone()
    }

    /// (address, port) of every cancel-tcpip-forward request the client made.
    pub fn cancel_requests(&self) -> Vec<(String, u32)> {
        self.shared.cancels.lock().unwrap().clone()
    }

    /// Answers the client gave to keyboard-interactive rounds.
    pub fn kbd_answers(&self) -> Vec<Vec<String>> {
        self.shared.answers.lock().unwrap().clone()
    }

    /// Drop the connection from the server side.
    pub async fn disconnect(&self) {
        let h = self.shared.handle.lock().unwrap().clone().expect("handle");
        let _ = h
            .disconnect(russh::Disconnect::ByApplication, "bye".into(), "en".into())
            .await;
    }

    pub fn accepted_channels(&self) -> usize {
        self.shared.held.lock().unwrap().len()
    }

    /// Write on every channel the client accepted (to send data into the forward).
    pub async fn write_all_held(&self, data: &[u8]) {
        let chans: Vec<_> = {
            let g = self.shared.held.lock().unwrap();
            g.iter().map(|c| c.id()).collect()
        };
        let h = self.shared.handle.lock().unwrap().clone().expect("handle");
        for id in chans {
            let _ = h.data(id, data.to_vec()).await;
        }
    }
}

/// Builders for raw SFTP v3 frames (length prefix included), for [`Behavior::sftp`] handlers.
pub mod sftp_frames {
    pub fn frame(ty: u8, id: u32, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(9 + body.len());
        v.extend_from_slice(&((5 + body.len()) as u32).to_be_bytes());
        v.push(ty);
        v.extend_from_slice(&id.to_be_bytes());
        v.extend_from_slice(body);
        v
    }
    pub fn string(b: &[u8]) -> Vec<u8> {
        let mut v = (b.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(b);
        v
    }
    pub fn status(id: u32, code: u32, msg: &str) -> Vec<u8> {
        let mut b = code.to_be_bytes().to_vec();
        b.extend(string(msg.as_bytes()));
        b.extend(string(b"en"));
        frame(101, id, &b)
    }
    pub fn handle(id: u32, h: &[u8]) -> Vec<u8> {
        frame(102, id, &string(h))
    }
    pub fn data(id: u32, d: &[u8]) -> Vec<u8> {
        frame(103, id, &string(d))
    }
    /// Attributes with size and permissions (and mtime).
    pub fn attrs_bytes(size: Option<u64>, perm: Option<u32>, mtime: Option<u32>) -> Vec<u8> {
        let mut flags = 0u32;
        let mut b = Vec::new();
        if let Some(s) = size {
            flags |= 1;
            b.extend_from_slice(&s.to_be_bytes());
        }
        if let Some(p) = perm {
            flags |= 4;
            b.extend_from_slice(&p.to_be_bytes());
        }
        if let Some(m) = mtime {
            flags |= 8;
            b.extend_from_slice(&m.to_be_bytes());
            b.extend_from_slice(&m.to_be_bytes());
        }
        let mut v = flags.to_be_bytes().to_vec();
        v.extend(b);
        v
    }
    pub fn attrs(id: u32, size: Option<u64>, perm: Option<u32>) -> Vec<u8> {
        frame(105, id, &attrs_bytes(size, perm, None))
    }
    /// A NAME reply: `(name, size, permissions)` entries.
    pub fn names(id: u32, entries: &[(&[u8], Option<u64>, Option<u32>)]) -> Vec<u8> {
        let mut b = (entries.len() as u32).to_be_bytes().to_vec();
        for (n, size, perm) in entries {
            b.extend(string(n));
            b.extend(string(n));
            b.extend(attrs_bytes(*size, *perm, None));
        }
        frame(104, id, &b)
    }
    pub const DIR: u32 = 0o040_755;
    pub const FILE: u32 = 0o100_644;
    pub const LINK: u32 = 0o120_777;
}
