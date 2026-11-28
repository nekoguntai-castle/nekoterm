//! The russh client handler: host key verification, server-opened channels (default deny),
//! banners, loss detection.

use super::error::SshError;
use super::forward::ForwardRegistry;
use super::known_hosts::{self, HostKeyStatus};
use super::options::StrictHostKeyChecking;
use super::prompter::{
    ChangedHostKey, Hop, MAX_INSTRUCTION_LINES, Progress, Prompter, UnknownHost, Untrusted,
};
use super::session_trust::SessionBasis;
use super::x11::X11Forwarder;
use russh::client::{self, DisconnectReason, Msg, Session};
use russh::keys::PublicKeyOrCertificate;
use russh::keys::ssh_key::HashAlg;
use russh::{Channel, ChannelOpenFailure};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// A deadline that does not run while the user is answering a prompt.
#[derive(Clone)]
pub(crate) struct Deadline(Arc<Mutex<Instant>>);

impl Deadline {
    pub fn new(after: Duration) -> Deadline {
        Deadline(Arc::new(Mutex::new(Instant::now() + after)))
    }
    pub fn at(&self) -> Instant {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub fn extend(&self, by: Duration) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += by;
    }
    /// Run `fut`, failing with a timeout error when the deadline passes.
    pub async fn run<T>(
        &self,
        stage: &'static str,
        fut: impl std::future::Future<Output = T>,
    ) -> Result<T, SshError> {
        tokio::pin!(fut);
        loop {
            let at = self.at();
            tokio::select! {
                r = &mut fut => return Ok(r),
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(at)) => {
                    if self.at() <= at {
                        return Err(SshError::Timeout { stage });
                    }
                }
            }
        }
    }
}

/// Shared between a connection and its handler: set once when the transport dies.
pub(crate) struct LossSignal(watch::Sender<Option<SshError>>);

impl LossSignal {
    pub fn new() -> (Arc<LossSignal>, watch::Receiver<Option<SshError>>) {
        let (tx, rx) = watch::channel(None);
        (Arc::new(LossSignal(tx)), rx)
    }
    pub fn set(&self, e: SshError) {
        self.0.send_if_modified(|cur| {
            if cur.is_none() {
                *cur = Some(e);
                true
            } else {
                false
            }
        });
    }
}

pub(crate) enum HandlerError {
    Russh(russh::Error),
    Ssh(SshError),
}

impl std::fmt::Debug for HandlerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HandlerError::Russh(e) => write!(f, "{e:?}"),
            HandlerError::Ssh(e) => write!(f, "{e:?}"),
        }
    }
}

impl From<russh::Error> for HandlerError {
    fn from(e: russh::Error) -> Self {
        HandlerError::Russh(e)
    }
}

impl From<HandlerError> for SshError {
    fn from(e: HandlerError) -> Self {
        match e {
            HandlerError::Russh(e) => e.into(),
            HandlerError::Ssh(e) => e,
        }
    }
}

/// At most this many banner bytes and banner messages per hop are shown; the rest is dropped.
const MAX_BANNER_BYTES: usize = 8 * 1024;
const MAX_BANNERS: usize = 4;
const MAX_BANNER_LINES: usize = 40;

pub(crate) struct ClientHandler {
    pub prompter: Arc<dyn Prompter>,
    /// Which hop this handler serves (named in every question and banner).
    pub hop: Hop,
    /// The name and port the host key is looked up under (`HostKeyAlias`, else host and port).
    pub key_host: String,
    pub key_port: u16,
    pub known_hosts: PathBuf,
    pub policy: StrictHostKeyChecking,
    pub hash_known_hosts: bool,
    pub deadline: Deadline,
    pub loss: Arc<LossSignal>,
    /// Only the final hop owns forwards.
    pub forwards: Option<Arc<ForwardRegistry>>,
    /// Only the final hop owns X11 forwarding.
    pub x11: Option<Arc<X11Forwarder>>,
    pub banner_bytes: usize,
    pub banners: usize,
    /// The fingerprint of the host key this hop's server presented (set before the key is
    /// judged; the connection only goes on when the key was accepted).
    pub seen_key: Arc<Mutex<Option<String>>>,
    /// Private connection: accepted keys stay in memory (see `session_trust`).
    pub session_trust: Option<Arc<super::SessionHostKeys>>,
}

impl ClientHandler {
    async fn prompt<T>(&self, fut: impl std::future::Future<Output = T>) -> T {
        let t0 = Instant::now();
        let r = fut.await;
        self.deadline.extend(t0.elapsed());
        r
    }

    /// This key was accepted earlier by this private connection under the same circumstances
    /// (`basis`): never true without `session_trust`. A key accepted as new does not pass as a
    /// changed one, and a changed-key acceptance holds only while the recorded keys are the
    /// same ones that were on record then.
    fn trusted_for_session(&self, fingerprint: &str, basis: &SessionBasis) -> bool {
        self.session_trust
            .as_ref()
            .is_some_and(|t| t.is_trusted(&self.key_host, self.key_port, fingerprint, basis))
    }

    /// Private connection: remember an accepted key in memory instead of writing `known_hosts`.
    /// False when this connection is not private (the caller records the key in the file).
    fn trust_for_session(&self, fingerprint: &str, basis: SessionBasis) -> bool {
        match &self.session_trust {
            Some(t) => {
                t.trust(&self.key_host, self.key_port, fingerprint, basis);
                true
            }
            None => false,
        }
    }

    async fn verify(&self, key: &russh::keys::ssh_key::PublicKey) -> Result<bool, SshError> {
        let (host, port) = (self.hop.host.clone(), self.hop.port);
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        *self
            .seen_key
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fingerprint.clone());
        let key_type = key.algorithm().as_str().to_string();
        let checked =
            known_hosts::check_full(&self.known_hosts, &self.key_host, self.key_port, key)
                .map_err(|e| {
                    SshError::Io(format!("cannot read {}: {e}", self.known_hosts.display()))
                })?;
        for w in checked.warnings {
            self.prompter.progress(Progress::Warning(w));
        }
        let session_only = self.session_trust.is_some();
        match checked.status {
            HostKeyStatus::Known => Ok(true),
            HostKeyStatus::Revoked => Err(SshError::HostKeyRevoked { host, port }),
            HostKeyStatus::Unknown { other_types } => {
                let rejected = || SshError::HostKeyRejected {
                    host: host.clone(),
                    port,
                    fingerprint: fingerprint.clone(),
                };
                // The policy comes first: a session-trusted key never overrides `yes`.
                if self.policy == StrictHostKeyChecking::Yes {
                    return Err(rejected());
                }
                // A private connection that already trusted this key as new does not ask again.
                if self.trusted_for_session(&fingerprint, &SessionBasis::Unknown) {
                    return Ok(true);
                }
                let accept = match self.policy {
                    StrictHostKeyChecking::Yes => return Err(rejected()),
                    StrictHostKeyChecking::AcceptNew | StrictHostKeyChecking::No => true,
                    StrictHostKeyChecking::Ask => {
                        let info = UnknownHost {
                            hop: self.hop.clone(),
                            key_type,
                            fingerprint: fingerprint.clone(),
                            other_known_types: other_types
                                .iter()
                                .map(|k| format!("{} {}", k.key_type, k.fingerprint))
                                .collect(),
                            session_only,
                        };
                        self.prompt(self.prompter.confirm_unknown_host(info)).await
                    }
                };
                if !accept {
                    return Err(rejected());
                }
                if self.trust_for_session(&fingerprint, SessionBasis::Unknown) {
                    return Ok(true);
                }
                // A failure to record the key (read-only file, ...) must not
                // block a connection the user just approved; it will be asked again next time.
                if let Err(e) = known_hosts::append(
                    &self.known_hosts,
                    &self.key_host,
                    self.key_port,
                    key,
                    self.hash_known_hosts,
                ) {
                    self.prompter.progress(Progress::Warning(format!(
                        "could not record the host key in {}: {e}",
                        self.known_hosts.display()
                    )));
                }
                Ok(true)
            }
            HostKeyStatus::Changed { known } => {
                let refused = || SshError::HostKeyChanged {
                    host: host.clone(),
                    port,
                    fingerprint: fingerprint.clone(),
                };
                let may_ask = matches!(
                    self.policy,
                    StrictHostKeyChecking::Ask | StrictHostKeyChecking::No
                );
                if !may_ask {
                    return Err(refused());
                }
                // Accepted earlier in this session only for the very same recorded keys.
                let basis = SessionBasis::changed(known.iter().map(|k| k.fingerprint.as_str()));
                if self.trusted_for_session(&fingerprint, &basis) {
                    return Ok(true);
                }
                let info = ChangedHostKey {
                    hop: self.hop.clone(),
                    key_type,
                    new_fingerprint: fingerprint.clone(),
                    pattern_lines: known
                        .iter()
                        .filter(|k| !k.literal)
                        .map(|k| k.line)
                        .collect(),
                    known: known
                        .into_iter()
                        .map(|k| (k.line, k.key_type, k.fingerprint))
                        .collect(),
                    known_hosts_path: self.known_hosts.clone(),
                    session_only,
                };
                if !self
                    .prompt(self.prompter.confirm_changed_host_key(info))
                    .await
                {
                    return Err(refused());
                }
                if self.trust_for_session(&fingerprint, basis) {
                    return Ok(true);
                }
                if let Err(e) = known_hosts::replace(
                    &self.known_hosts,
                    &self.key_host,
                    self.key_port,
                    key,
                    self.hash_known_hosts,
                ) {
                    self.prompter.progress(Progress::Warning(format!(
                        "could not update {}: {e}",
                        self.known_hosts.display()
                    )));
                }
                Ok(true)
            }
        }
    }

    /// Server-initiated channels are refused unless we asked for them: X11 channels are
    /// accepted only for a session that requested forwarding (see `x11`); we never request agent
    /// forwarding or reverse sessions, and a server that opens them anyway must not get a channel
    /// (or a table entry) out of us.
    async fn deny(&self, reply: russh::client::ChannelOpenHandle) -> Result<(), HandlerError> {
        reply
            .reject(ChannelOpenFailure::AdministrativelyProhibited)
            .await;
        Ok(())
    }
}

impl client::Handler for ClientHandler {
    type Error = HandlerError;

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.banners >= MAX_BANNERS || self.banner_bytes >= MAX_BANNER_BYTES {
            if self.banners == MAX_BANNERS {
                self.banners += 1;
                self.prompter.progress(Progress::Warning(format!(
                    "further banner text from {} was ignored",
                    self.hop.describe()
                )));
            }
            return Ok(());
        }
        self.banners += 1;
        let take = banner.len().min(MAX_BANNER_BYTES - self.banner_bytes);
        self.banner_bytes += take;
        // Cut on a character boundary.
        let mut end = take;
        while !banner.is_char_boundary(end) {
            end -= 1;
        }
        let text = Untrusted::text(
            &banner[..end],
            MAX_BANNER_LINES.min(MAX_INSTRUCTION_LINES * 4),
        );
        if !text.is_empty() {
            self.prompter.progress(Progress::Banner {
                hop: self.hop.clone(),
                text,
            });
        }
        Ok(())
    }

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => {
                self.verify(key).await.map_err(HandlerError::Ssh)
            }
            PublicKeyOrCertificate::Certificate(_) => Err(HandlerError::Ssh(SshError::Protocol(
                "host certificates are not supported".into(),
            ))),
        }
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<Msg>,
        connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::client::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let owned = self
            .forwards
            .as_ref()
            .is_some_and(|f| f.incoming_remote(connected_address, connected_port, channel));
        if owned {
            reply.accept().await;
            Ok(())
        } else {
            self.deny(reply).await
        }
    }

    async fn server_channel_open_session(
        &mut self,
        _c: Channel<Msg>,
        reply: russh::client::ChannelOpenHandle,
        _s: &mut Session,
    ) -> Result<(), Self::Error> {
        self.deny(reply).await
    }

    async fn server_channel_open_x11(
        &mut self,
        channel: Channel<Msg>,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::client::ChannelOpenHandle,
        _s: &mut Session,
    ) -> Result<(), Self::Error> {
        // Accepted only when a session asked for X11 forwarding, within the channel limit; the
        // first bytes are then checked for the fake cookie (see `x11`). The originator the
        // server names is server-supplied text and is not used.
        if self.x11.as_ref().is_some_and(|x| x.incoming(channel)) {
            reply.accept().await;
            Ok(())
        } else {
            self.deny(reply).await
        }
    }

    async fn server_channel_open_agent_forward(
        &mut self,
        _c: Channel<Msg>,
        reply: russh::client::ChannelOpenHandle,
        _s: &mut Session,
    ) -> Result<(), Self::Error> {
        self.deny(reply).await
    }

    async fn server_channel_open_direct_tcpip(
        &mut self,
        _c: Channel<Msg>,
        _host: &str,
        _port: u32,
        _oaddr: &str,
        _oport: u32,
        reply: russh::client::ChannelOpenHandle,
        _s: &mut Session,
    ) -> Result<(), Self::Error> {
        self.deny(reply).await
    }

    async fn server_channel_open_forwarded_streamlocal(
        &mut self,
        _c: Channel<Msg>,
        _path: &str,
        reply: russh::client::ChannelOpenHandle,
        _s: &mut Session,
    ) -> Result<(), Self::Error> {
        self.deny(reply).await
    }

    async fn server_channel_open_direct_streamlocal(
        &mut self,
        _c: Channel<Msg>,
        _path: &str,
        reply: russh::client::ChannelOpenHandle,
        _s: &mut Session,
    ) -> Result<(), Self::Error> {
        self.deny(reply).await
    }

    async fn disconnected(
        &mut self,
        reason: DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        match reason {
            DisconnectReason::ReceivedDisconnect(info) => {
                self.loss
                    .set(SshError::ConnectionLost(if info.message.is_empty() {
                        format!("server disconnected ({:?})", info.reason_code)
                    } else {
                        format!(
                            "server disconnected: {}",
                            Untrusted::line(&info.message, 200)
                        )
                    }));
                Ok(())
            }
            DisconnectReason::Error(e) => {
                let msg = match &e {
                    HandlerError::Russh(r) => r.to_string(),
                    HandlerError::Ssh(s) => s.to_string(),
                };
                self.loss.set(SshError::ConnectionLost(msg));
                Err(e)
            }
        }
    }
}
