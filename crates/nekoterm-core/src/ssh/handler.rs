//! The russh client handler: host key verification, server-opened channels (default deny),
//! banners, loss detection.

use super::agent_forward::AgentForward;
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
///
/// While a question is open ([`Deadline::asking`]) the clock is stopped: [`Deadline::run`] does
/// not fail then, however long the user takes, and the time the question was open is added to
/// the deadline when it closes. (Before rc.5's fix the time was only added after the answer, so a
/// question still open when the deadline passed ended the connection with "Timed out".)
#[derive(Clone)]
pub(crate) struct Deadline(Arc<watch::Sender<Clock>>);

#[derive(Clone, Copy)]
struct Clock {
    at: Instant,
    /// Questions open now.
    asking: usize,
}

/// Restarts the clock when the question it stands for closes (answered, cancelled or dropped).
pub(crate) struct Asking {
    deadline: Deadline,
    since: Instant,
}

impl Drop for Asking {
    fn drop(&mut self) {
        let open = self.since.elapsed();
        self.deadline.0.send_modify(|c| {
            c.asking = c.asking.saturating_sub(1);
            c.at += open;
        });
    }
}

impl Deadline {
    pub fn new(after: Duration) -> Deadline {
        let (tx, _) = watch::channel(Clock {
            at: Instant::now() + after,
            asking: 0,
        });
        Deadline(Arc::new(tx))
    }
    fn clock(&self) -> Clock {
        *self.0.borrow()
    }
    /// Run `fut`, a question to the user: the clock stands still until it returns.
    pub async fn asking<T>(&self, fut: impl std::future::Future<Output = T>) -> T {
        let _restart = self.hold();
        fut.await
    }
    /// Stop the clock until the returned value is dropped.
    pub fn hold(&self) -> Asking {
        self.0.send_modify(|c| c.asking += 1);
        Asking {
            deadline: self.clone(),
            since: Instant::now(),
        }
    }
    /// What is left of the time.
    pub fn remaining(&self) -> Duration {
        self.clock().at.saturating_duration_since(Instant::now())
    }
    /// Run `fut`, failing with a timeout error when the deadline passes (never while a question
    /// is open).
    pub async fn run<T>(
        &self,
        stage: &'static str,
        fut: impl std::future::Future<Output = T>,
    ) -> Result<T, SshError> {
        tokio::pin!(fut);
        let mut changes = self.0.subscribe();
        loop {
            let now = *changes.borrow_and_update();
            if now.asking > 0 {
                tokio::select! {
                    r = &mut fut => return Ok(r),
                    _ = changes.changed() => {}
                }
                continue;
            }
            tokio::select! {
                r = &mut fut => return Ok(r),
                _ = changes.changed() => {}
                () = tokio::time::sleep_until(tokio::time::Instant::from_std(now.at)) => {
                    let c = self.clock();
                    if c.asking == 0 && c.at <= now.at {
                        return Err(SshError::Timeout { stage });
                    }
                }
            }
        }
    }
}
/// Shared between a connection and its handler: set once when the transport dies.
pub(crate) struct LossSignal(
    watch::Sender<Option<SshError>>,
    /// The server ended the connection with a disconnect message (not a transport error).
    Arc<std::sync::atomic::AtomicBool>,
);

impl LossSignal {
    pub fn new() -> (Arc<LossSignal>, watch::Receiver<Option<SshError>>) {
        let (tx, rx) = watch::channel(None);
        (Arc::new(LossSignal(tx, Arc::default())), rx)
    }
    /// Shared with the login, which must not take a server's disconnect for a dead link.
    pub fn server_ended_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.1.clone()
    }
    /// The server sent a disconnect message.
    pub fn set_server_ended(&self, e: SshError) {
        self.1.store(true, std::sync::atomic::Ordering::SeqCst);
        self.set(e);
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

/// Host keys added to `known_hosts` by this process without asking the user (`accept-new` and
/// `no` accept a key on first sight). A later connection finds such a key in the file and reads
/// it as `Known`, but nobody ever vetted it: it must not count as proof that the server is the
/// one a queued transfer was started against. One record is shared by the whole process
/// ([`AutoAddedKeys::process`]); tests use their own.
#[derive(Default)]
pub(crate) struct AutoAddedKeys(Mutex<std::collections::HashSet<(String, u16, String)>>);

impl AutoAddedKeys {
    pub fn process() -> Arc<AutoAddedKeys> {
        static P: std::sync::OnceLock<Arc<AutoAddedKeys>> = std::sync::OnceLock::new();
        P.get_or_init(Default::default).clone()
    }

    fn entry(host: &str, port: u16, fingerprint: &str) -> (String, u16, String) {
        (host.to_ascii_lowercase(), port, fingerprint.to_string())
    }

    pub fn record(&self, host: &str, port: u16, fingerprint: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(Self::entry(host, port, fingerprint));
    }

    pub fn contains(&self, host: &str, port: u16, fingerprint: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&Self::entry(host, port, fingerprint))
    }
}

/// What to do about a host key that is not in `known_hosts`, decided by the policy alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnknownKeyAction {
    /// `yes`: refuse.
    Refuse,
    /// Ask the user.
    Ask,
    /// `accept-new` / `no`: add the key without asking (the user is told afterwards).
    AutoAdd,
}

/// The policy's answer for an unknown key. `other_literal_type`: the host already has a key of
/// another type recorded under its own name, so a new type may be a downgrade or another server;
/// `accept-new` then asks like `ask`. `no` is OpenSSH's StrictHostKeyChecking=no and adds
/// silently. Pure.
pub(crate) fn unknown_key_action(
    policy: StrictHostKeyChecking,
    other_literal_type: bool,
) -> UnknownKeyAction {
    match policy {
        StrictHostKeyChecking::Yes => UnknownKeyAction::Refuse,
        StrictHostKeyChecking::Ask => UnknownKeyAction::Ask,
        StrictHostKeyChecking::AcceptNew if other_literal_type => UnknownKeyAction::Ask,
        StrictHostKeyChecking::AcceptNew | StrictHostKeyChecking::No => UnknownKeyAction::AutoAdd,
    }
}

/// What the note about an automatically added host key says.
pub(crate) struct AutoAddNote<'a> {
    pub policy: StrictHostKeyChecking,
    pub host: &'a str,
    pub port: u16,
    pub fingerprint: &'a str,
    pub outcome: AddOutcome,
    pub known_hosts: &'a std::path::Path,
}

/// What became of an automatically added key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AddOutcome {
    /// Written to `known_hosts`.
    Recorded,
    /// A private connection: kept in memory, `known_hosts` is not written.
    SessionOnly,
    /// Writing `known_hosts` failed (the reason): the connection goes on, the key is asked or added again next time.
    NotRecorded(String),
}

/// The note shown when a key was added without asking: which key, for which host, which
/// ssh_config policy did it, and where it went. Pure; the text is ours (the fingerprint is
/// computed here, the host is the user's own).
pub(crate) fn auto_add_note(n: &AutoAddNote<'_>) -> String {
    let word = match n.policy {
        StrictHostKeyChecking::AcceptNew => "accept-new",
        StrictHostKeyChecking::No => "no",
        StrictHostKeyChecking::Yes => "yes",
        StrictHostKeyChecking::Ask => "ask",
    };
    let place = match &n.outcome {
        AddOutcome::SessionOnly => {
            "trusted for this session only (known_hosts is not written)".to_string()
        }
        AddOutcome::Recorded => format!("added to {}", n.known_hosts.display()),
        AddOutcome::NotRecorded(why) => format!(
            "accepted but could not be recorded in {} ({why})",
            n.known_hosts.display()
        ),
    };
    format!(
        "New host key {} for {}:{} {place}, without asking, because StrictHostKeyChecking {word} is set (ssh_config). Set it to ask to be asked first.",
        n.fingerprint, n.host, n.port
    )
}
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
    /// Only the final hop owns SSH agent forwarding.
    pub agent_forward: Option<Arc<AgentForward>>,
    pub banner_bytes: usize,
    pub banners: usize,
    /// The fingerprint of the host key this hop's server presented (set before the key is
    /// judged; the connection only goes on when the key was accepted).
    pub seen_key: Arc<Mutex<Option<String>>>,
    /// Set when that key was already in `known_hosts` for the host (not accepted just now).
    pub seen_known: Arc<std::sync::atomic::AtomicBool>,
    /// Keys this process added to `known_hosts` without asking (policy `accept-new` or `no`).
    /// A key in this record is not proof that the server is the one the user knew.
    pub auto_added: Arc<AutoAddedKeys>,
    /// Private connection: accepted keys stay in memory (see `session_trust`).
    pub session_trust: Option<Arc<super::SessionHostKeys>>,
    /// What this hop's ProxyCommand said and how it ended (`None`: no ProxyCommand), so a loss
    /// after the login can say the proxy command ended.
    pub proxy: Option<Arc<super::transport::ProxyDiag>>,
}

/// The loss text for a connection that ran through a ProxyCommand: when the command's exit or
/// last words are known, the proxy command ended, not just "early eof". `note` is
/// `ProxyDiag::explain` (None: the command is still running or said nothing).
fn proxy_loss_text(msg: &str, note: Option<&str>) -> String {
    match note {
        Some(n) => format!("the proxy command ended ({msg}); {n}"),
        None => msg.to_string(),
    }
}

impl ClientHandler {
    async fn prompt<T>(&self, fut: impl std::future::Future<Output = T>) -> T {
        self.deadline.asking(fut).await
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
            HostKeyStatus::Known => {
                // A key this very process added without asking proves nothing about the
                // server: it was accepted on first sight, not known before.
                if !self
                    .auto_added
                    .contains(&self.key_host, self.key_port, &fingerprint)
                {
                    self.seen_known
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(true)
            }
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
                // accept-new adds a host's first key without asking. A host that already has a
                // key of another type recorded under its own name (not a wildcard or negated
                // pattern line) is not new: a different type may be a downgrade or a different
                // server, so the user is asked, with the recorded types shown, as under `ask`.
                // (Where nobody can be asked the prompter refuses and the connection fails: the
                // strict choice.) `no` is OpenSSH's StrictHostKeyChecking=no and adds it silently.
                let action = unknown_key_action(self.policy, other_types.iter().any(|k| k.literal));
                let accept = match action {
                    UnknownKeyAction::Refuse => return Err(rejected()),
                    UnknownKeyAction::AutoAdd => true,
                    UnknownKeyAction::Ask => {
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
                let auto = action == UnknownKeyAction::AutoAdd;
                // Added on a policy's say-so, not an answer: say so (after the key was handled,
                // so the note carries the real outcome), naming the policy that did it.
                let note = |outcome: AddOutcome| {
                    if auto {
                        self.prompter.progress(Progress::HostKeyAdded(auto_add_note(
                            &AutoAddNote {
                                policy: self.policy,
                                host: &self.key_host,
                                port: self.key_port,
                                fingerprint: &fingerprint,
                                outcome,
                                known_hosts: &self.known_hosts,
                            },
                        )));
                    }
                };
                if self.trust_for_session(&fingerprint, SessionBasis::Unknown) {
                    note(AddOutcome::SessionOnly);
                    return Ok(true);
                }
                if auto {
                    self.auto_added
                        .record(&self.key_host, self.key_port, &fingerprint);
                }
                // A failure to record the key (read-only file, ...) must not
                // block a connection the user just approved; it will be asked again next time.
                match known_hosts::append(
                    &self.known_hosts,
                    &self.key_host,
                    self.key_port,
                    key,
                    self.hash_known_hosts,
                ) {
                    Ok(()) => note(AddOutcome::Recorded),
                    Err(e) => {
                        self.prompter.progress(Progress::Warning(format!(
                            "could not record the host key in {}: {e}",
                            self.known_hosts.display()
                        )));
                        note(AddOutcome::NotRecorded(e.to_string()));
                    }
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
    /// accepted only for a session that requested forwarding (see `x11`); agent forwarding channels
    /// are accepted only when explicitly enabled on the final hop (see `agent_forward`); we never
    /// request reverse sessions, and a server that opens them anyway must not get a channel (or a
    /// table entry) out of us.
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
        channel: Channel<Msg>,
        reply: russh::client::ChannelOpenHandle,
        _s: &mut Session,
    ) -> Result<(), Self::Error> {
        if self
            .agent_forward
            .as_ref()
            .is_some_and(|a| a.incoming(channel))
        {
            reply.accept().await;
            Ok(())
        } else {
            self.deny(reply).await
        }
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
                    .set_server_ended(SshError::ConnectionLost(if info.message.is_empty() {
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
                let msg = match &self.proxy {
                    // The pipes of a dead proxy close almost together; `explain` gives the child a
                    // moment to be reaped and to say its last words.
                    Some(d) => proxy_loss_text(&msg, d.explain().await.as_deref()),
                    None => msg,
                };
                self.loss.set(SshError::ConnectionLost(msg));
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::prompter::{KbdIntRequest, PassphraseRequest, PasswordRequest, Secret};

    const AUTO_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";

    fn handler_for(
        known_hosts: PathBuf,
        policy: StrictHostKeyChecking,
        auto_added: Arc<AutoAddedKeys>,
    ) -> ClientHandler {
        let (loss, _rx) = LossSignal::new();
        ClientHandler {
            prompter: Arc::new(super::super::prompter::DenyPrompter),
            hop: Hop {
                host: "h.example".into(),
                port: 22,
                user: "u".into(),
                index: 0,
                total: 1,
            },
            key_host: "h.example".into(),
            key_port: 22,
            known_hosts,
            policy,
            hash_known_hosts: false,
            deadline: Deadline::new(Duration::from_secs(30)),
            loss,
            forwards: None,
            x11: None,
            agent_forward: None,
            banner_bytes: 0,
            banners: 0,
            seen_key: Arc::new(Mutex::new(None)),
            seen_known: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            auto_added,
            session_trust: None,
            proxy: None,
        }
    }

    fn verify_once(h: &ClientHandler, key: &russh::keys::ssh_key::PublicKey) -> bool {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        assert!(rt.block_on(h.verify(key)).expect("accepted"));
        h.seen_known.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Records every host-key question; answers with `answer`.
    struct HostKeyAsker {
        answer: bool,
        unknown_asked: Mutex<Vec<UnknownHost>>,
    }

    impl Prompter for HostKeyAsker {
        fn password(
            &self,
            _: PasswordRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }
        fn key_passphrase(
            &self,
            _: PassphraseRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }
        fn keyboard_interactive(
            &self,
            _: KbdIntRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Vec<Secret>>> {
            Box::pin(async { None })
        }
        fn confirm_unknown_host(
            &self,
            info: UnknownHost,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            self.unknown_asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(info);
            let a = self.answer;
            Box::pin(async move { a })
        }
        fn confirm_changed_host_key(
            &self,
            _: ChangedHostKey,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
    }

    fn other_type_key() -> russh::keys::ssh_key::PublicKey {
        use russh::keys::ssh_key::{Algorithm, EcdsaCurve, PrivateKey};
        PrivateKey::random(
            &mut rand::rng(),
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
        )
        .expect("ecdsa key")
        .public_key()
        .clone()
    }

    /// A host that already has an ed25519 key recorded offers an ECDSA key: that is a possible
    /// downgrade, so accept-new and no ask (showing the recorded types) instead of adding it.
    #[test]
    fn a_new_key_type_for_a_host_with_another_recorded_type_is_asked_not_added() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let recorded = russh::keys::ssh_key::PublicKey::from_openssh(AUTO_KEY).expect("key");
        let offered = other_type_key();
        {
            let policy = StrictHostKeyChecking::AcceptNew;
            let dir = tempfile::tempdir().expect("tmp");
            let path = dir.path().join("known_hosts");
            known_hosts::append(&path, "h.example", 22, &recorded, false).expect("append");
            let asker = Arc::new(HostKeyAsker {
                answer: false,
                unknown_asked: Mutex::new(Vec::new()),
            });
            let mut h = handler_for(path.clone(), policy, Arc::new(AutoAddedKeys::default()));
            h.prompter = asker.clone();
            let r = rt.block_on(h.verify(&offered));
            assert!(
                matches!(r, Err(SshError::HostKeyRejected { .. })),
                "{policy:?}: declined, so refused: {r:?}"
            );
            let asked = asker
                .unknown_asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(asked.len(), 1, "{policy:?}: the user is asked");
            assert_eq!(asked[0].other_known_types.len(), 1);
            assert!(asked[0].other_known_types[0].starts_with("ssh-ed25519 "));
            drop(asked);
            let text = std::fs::read_to_string(&path).expect("read");
            assert_eq!(text.lines().count(), 1, "{policy:?}: nothing was added");
        }
    }

    /// Remembers the warnings the handler raises; refuses every question.
    #[derive(Default)]
    struct WarningRecorder {
        warnings: Mutex<Vec<String>>,
    }

    impl Prompter for WarningRecorder {
        fn password(
            &self,
            _: PasswordRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }
        fn key_passphrase(
            &self,
            _: PassphraseRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }
        fn keyboard_interactive(
            &self,
            _: KbdIntRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Vec<Secret>>> {
            Box::pin(async { None })
        }
        fn confirm_unknown_host(
            &self,
            _: UnknownHost,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn confirm_changed_host_key(
            &self,
            _: ChangedHostKey,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn progress(&self, p: Progress) {
            if let Progress::Warning(w) | Progress::HostKeyAdded(w) = p {
                self.warnings
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(w);
            }
        }
    }

    /// `accept-new` and `no` add a first key without a question: the user is told, naming the
    /// ssh_config policy that did it (audit 4, F2).
    #[test]
    fn auto_added_host_key_is_reported() {
        let key = russh::keys::ssh_key::PublicKey::from_openssh(AUTO_KEY).expect("key");
        let fp = key.fingerprint(HashAlg::Sha256).to_string();
        for (policy, word) in [
            (StrictHostKeyChecking::AcceptNew, "accept-new"),
            (StrictHostKeyChecking::No, "no"),
        ] {
            let dir = tempfile::tempdir().expect("tmp");
            let rec = Arc::new(WarningRecorder::default());
            let mut h = handler_for(
                dir.path().join("known_hosts"),
                policy,
                Arc::new(AutoAddedKeys::default()),
            );
            h.prompter = rec.clone();
            verify_once(&h, &key);
            let w = rec
                .warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            assert_eq!(w.len(), 1, "{policy:?}: one note: {w:?}");
            assert!(
                w[0].contains(&format!("StrictHostKeyChecking {word}")),
                "{}",
                w[0]
            );
            assert!(w[0].contains(&fp) && w[0].contains("h.example"), "{}", w[0]);
        }
        // A key the user was asked about is not an automatic addition: no note.
        let dir = tempfile::tempdir().expect("tmp");
        let rec = Arc::new(WarningRecorder::default());
        let mut h = handler_for(
            dir.path().join("known_hosts"),
            StrictHostKeyChecking::Ask,
            Arc::new(AutoAddedKeys::default()),
        );
        h.prompter = rec.clone();
        let _ = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(h.verify(&key));
        assert!(
            rec.warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    /// A private connection (the editor's test) keeps an automatically accepted key in memory:
    /// `known_hosts` is not written, and the note says so.
    #[test]
    fn auto_added_key_of_a_private_connection_is_not_written() {
        let key = russh::keys::ssh_key::PublicKey::from_openssh(AUTO_KEY).expect("key");
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("known_hosts");
        let rec = Arc::new(WarningRecorder::default());
        let mut h = handler_for(
            path.clone(),
            StrictHostKeyChecking::AcceptNew,
            Arc::new(AutoAddedKeys::default()),
        );
        h.prompter = rec.clone();
        h.session_trust = Some(Arc::new(super::super::SessionHostKeys::new()));
        verify_once(&h, &key);
        assert!(!path.exists(), "known_hosts must not be written");
        let w = rec
            .warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("this session only"), "{}", w[0]);
    }

    /// The policy table for an unknown key, whole.
    #[test]
    fn unknown_key_action_follows_the_policy() {
        use StrictHostKeyChecking as S;
        use UnknownKeyAction as A;
        for other in [false, true] {
            assert_eq!(unknown_key_action(S::Yes, other), A::Refuse);
            assert_eq!(unknown_key_action(S::Ask, other), A::Ask);
            assert_eq!(unknown_key_action(S::No, other), A::AutoAdd);
        }
        assert_eq!(unknown_key_action(S::AcceptNew, false), A::AutoAdd);
        assert_eq!(unknown_key_action(S::AcceptNew, true), A::Ask);
    }

    #[test]
    fn the_auto_add_note_names_the_policy_the_key_and_where_it_went() {
        let path = std::path::Path::new("kh");
        let n = |policy, session_only| {
            auto_add_note(&AutoAddNote {
                policy,
                host: "h.example",
                port: 2222,
                fingerprint: "SHA256:abc",
                outcome: if session_only {
                    AddOutcome::SessionOnly
                } else {
                    AddOutcome::Recorded
                },
                known_hosts: path,
            })
        };
        let a = n(StrictHostKeyChecking::AcceptNew, false);
        assert!(a.contains("StrictHostKeyChecking accept-new") && a.contains("added to kh"));
        assert!(
            a.contains("h.example:2222") && a.contains("SHA256:abc"),
            "{a}"
        );
        let b = n(StrictHostKeyChecking::No, true);
        assert!(b.contains("StrictHostKeyChecking no") && b.contains("this session only"));
        assert!(!b.contains("added to"), "{b}");

        let c = auto_add_note(&AutoAddNote {
            policy: StrictHostKeyChecking::AcceptNew,
            host: "h.example",
            port: 22,
            fingerprint: "SHA256:abc",
            outcome: AddOutcome::NotRecorded("read-only".into()),
            known_hosts: path,
        });
        assert!(c.contains("could not be recorded in kh (read-only)"), "{c}");
        assert!(!c.contains("added to"), "{c}");
    }

    /// The note carries the real outcome: when known_hosts cannot be written it says so, and the
    /// connection still goes on (audit 4 review).
    #[test]
    fn the_auto_add_note_reports_a_known_hosts_that_could_not_be_written() {
        let key = russh::keys::ssh_key::PublicKey::from_openssh(AUTO_KEY).expect("key");
        let dir = tempfile::tempdir().expect("tmp");
        // A read-only, empty file: it reads as "no keys" and appending to it fails.
        let path = dir.path().join("known_hosts");
        std::fs::write(&path, "").expect("write");
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).expect("readonly");
        let rec = Arc::new(WarningRecorder::default());
        let mut h = handler_for(
            path.clone(),
            StrictHostKeyChecking::AcceptNew,
            Arc::new(AutoAddedKeys::default()),
        );
        h.prompter = rec.clone();
        verify_once(&h, &key);
        if std::fs::read_to_string(&path).is_ok_and(|s| !s.is_empty()) {
            // The test runs as a user who can write read-only files (root): nothing to show.
            return;
        }
        let w = rec
            .warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            w.iter().any(|l| l.contains("could not be recorded")),
            "{w:?}"
        );
        assert!(!w.iter().any(|l| l.contains("added to")), "{w:?}");
    }

    /// OpenSSH `StrictHostKeyChecking=no` adds a new key type silently; so does this.
    #[test]
    fn no_adds_a_new_key_type_for_a_known_host_without_asking() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let recorded = russh::keys::ssh_key::PublicKey::from_openssh(AUTO_KEY).expect("key");
        let offered = other_type_key();
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("known_hosts");
        known_hosts::append(&path, "h.example", 22, &recorded, false).expect("append");
        let asker = Arc::new(HostKeyAsker {
            answer: false,
            unknown_asked: Mutex::new(Vec::new()),
        });
        let mut h = handler_for(
            path.clone(),
            StrictHostKeyChecking::No,
            Arc::new(AutoAddedKeys::default()),
        );
        h.prompter = asker.clone();
        assert!(
            rt.block_on(h.verify(&offered))
                .expect("added without asking")
        );
        assert!(
            asker
                .unknown_asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        assert_eq!(
            std::fs::read_to_string(&path)
                .expect("read")
                .lines()
                .count(),
            2
        );
    }

    /// Only entries that name the host count as "another recorded type": a wildcard line is
    /// not this host's recorded key.
    #[test]
    fn a_wildcard_line_of_another_type_does_not_make_accept_new_ask() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let recorded = russh::keys::ssh_key::PublicKey::from_openssh(AUTO_KEY).expect("key");
        let offered = other_type_key();
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("known_hosts");
        known_hosts::append(&path, "*.example", 22, &recorded, false).expect("append");
        let asker = Arc::new(HostKeyAsker {
            answer: false,
            unknown_asked: Mutex::new(Vec::new()),
        });
        let mut h = handler_for(
            path.clone(),
            StrictHostKeyChecking::AcceptNew,
            Arc::new(AutoAddedKeys::default()),
        );
        h.prompter = asker.clone();
        assert!(
            rt.block_on(h.verify(&offered))
                .expect("added without asking")
        );
        assert!(
            asker
                .unknown_asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    /// A hashed entry and a `[host]:port` entry name the host too: another type recorded that way
    /// makes accept-new ask.
    #[test]
    fn hashed_and_port_entries_of_another_type_make_accept_new_ask() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let recorded = russh::keys::ssh_key::PublicKey::from_openssh(AUTO_KEY).expect("key");
        let offered = other_type_key();
        for (hashed, port) in [(true, 22u16), (false, 2222), (true, 2222)] {
            let dir = tempfile::tempdir().expect("tmp");
            let path = dir.path().join("known_hosts");
            known_hosts::append(&path, "h.example", port, &recorded, hashed).expect("append");
            let asker = Arc::new(HostKeyAsker {
                answer: false,
                unknown_asked: Mutex::new(Vec::new()),
            });
            let mut h = handler_for(
                path,
                StrictHostKeyChecking::AcceptNew,
                Arc::new(AutoAddedKeys::default()),
            );
            h.key_port = port;
            h.prompter = asker.clone();
            let r = rt.block_on(h.verify(&offered));
            assert!(
                matches!(r, Err(SshError::HostKeyRejected { .. })),
                "hashed={hashed} port={port}: asked and declined: {r:?}"
            );
            assert_eq!(
                asker
                    .unknown_asked
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len(),
                1,
                "hashed={hashed} port={port}"
            );
        }
    }

    #[test]
    fn a_new_key_type_is_added_when_the_user_says_yes_and_a_first_key_still_is_not_asked() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let recorded = russh::keys::ssh_key::PublicKey::from_openssh(AUTO_KEY).expect("key");
        let offered = other_type_key();
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("known_hosts");
        known_hosts::append(&path, "h.example", 22, &recorded, false).expect("append");
        let asker = Arc::new(HostKeyAsker {
            answer: true,
            unknown_asked: Mutex::new(Vec::new()),
        });
        let mut h = handler_for(
            path.clone(),
            StrictHostKeyChecking::AcceptNew,
            Arc::new(AutoAddedKeys::default()),
        );
        h.prompter = asker.clone();
        assert!(rt.block_on(h.verify(&offered)).expect("accepted"));
        assert_eq!(
            std::fs::read_to_string(&path)
                .expect("read")
                .lines()
                .count(),
            2
        );

        // A host with no recorded key at all is still added without a question.
        let fresh = dir.path().join("fresh_known_hosts");
        let asker2 = Arc::new(HostKeyAsker {
            answer: false,
            unknown_asked: Mutex::new(Vec::new()),
        });
        let mut h2 = handler_for(
            fresh,
            StrictHostKeyChecking::AcceptNew,
            Arc::new(AutoAddedKeys::default()),
        );
        h2.prompter = asker2.clone();
        assert!(rt.block_on(h2.verify(&offered)).expect("accepted"));
        assert!(
            asker2
                .unknown_asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn a_key_added_without_asking_does_not_count_as_known_on_the_next_connect() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("known_hosts");
        let key = russh::keys::ssh_key::PublicKey::from_openssh(AUTO_KEY).expect("key");
        let auto = Arc::new(AutoAddedKeys::default());
        for policy in [StrictHostKeyChecking::AcceptNew, StrictHostKeyChecking::No] {
            let _ = std::fs::remove_file(&path);
            let auto = Arc::new(AutoAddedKeys::default());
            let first = handler_for(path.clone(), policy, auto.clone());
            assert!(!verify_once(&first, &key), "new on first sight");
            // The next connect finds the key in the file, but this process wrote it.
            let again = handler_for(path.clone(), policy, auto.clone());
            assert!(
                !verify_once(&again, &key),
                "{policy:?}: a key this run auto-added is not proof of the server"
            );
        }
        // A key that was in the file before this run still counts.
        let _ = std::fs::remove_file(&path);
        known_hosts::append(&path, "h.example", 22, &key, false).expect("append");
        let known = handler_for(path.clone(), StrictHostKeyChecking::AcceptNew, auto);
        assert!(verify_once(&known, &key));
    }

    /// rc.5 on-screen check: a host-key question answered after the connect timeout had passed
    /// ended in "Timed out". The deadline must not run out while the user is being asked, even
    /// when the question is still open at the moment it would have passed.
    #[test]
    fn the_deadline_does_not_run_out_while_the_user_is_asked() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let d = Deadline::new(Duration::from_millis(100));
            let asked = d.clone();
            let r = d
                .run("SSH handshake", async move {
                    // The question stays open three times as long as the whole time limit.
                    asked
                        .asking(tokio::time::sleep(Duration::from_millis(300)))
                        .await;
                    7
                })
                .await;
            assert!(matches!(r, Ok(7)), "timed out while asking: {r:?}");
        });
    }

    #[test]
    fn the_deadline_still_runs_when_nobody_is_asked() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let d = Deadline::new(Duration::from_millis(50));
            let r = d
                .run("SSH handshake", tokio::time::sleep(Duration::from_secs(5)))
                .await;
            assert!(matches!(r, Err(SshError::Timeout { .. })));
            // Time spent after a question was answered counts again.
            let d = Deadline::new(Duration::from_millis(100));
            let asked = d.clone();
            let r = d
                .run("SSH handshake", async move {
                    asked
                        .asking(tokio::time::sleep(Duration::from_millis(30)))
                        .await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                })
                .await;
            assert!(matches!(r, Err(SshError::Timeout { .. })));
        });
    }

    #[test]
    fn a_loss_through_a_proxy_command_says_the_proxy_command_ended() {
        assert_eq!(
            proxy_loss_text("early eof", Some("ProxyCommand exited with status 1")),
            "the proxy command ended (early eof); ProxyCommand exited with status 1"
        );
        // A command that is still running and said nothing gets no claim.
        assert_eq!(proxy_loss_text("early eof", None), "early eof");
    }
}
