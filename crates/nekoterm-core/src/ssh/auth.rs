//! Authentication: agent, key files (+ certificates), keyboard-interactive, password.

use super::error::SshError;
use super::handler::{ClientHandler, Deadline};
use super::options::{AuthMethod, Endpoint};
use super::prompter::{
    Hop, KbdIntRequest, KbdPrompt, MAX_INSTRUCTION_LINES, MAX_NAME_CHARS, MAX_PROMPT_CHARS,
    MAX_PROMPTS, PassphraseRequest, PasswordRequest, Progress, Prompter, Secret, Untrusted,
};
use super::util::{expand_tilde, home_dir};
use russh::MethodKind;
use russh::client::AuthResult;
use russh::client::{Handle, KeyboardInteractiveAuthResponse};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::{Algorithm, Certificate, PrivateKey, PrivateKeyWithHashAlg, PublicKey};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Same cap OpenSSH users hit with MaxAuthTries 6: leave room for a password.
const MAX_KEY_ATTEMPTS: usize = 5;
const MAX_PASSWORD_ATTEMPTS: u32 = 3;
const MAX_KBD_ROUNDS: usize = 8;
const MAX_PASSPHRASE_ATTEMPTS: u32 = 3;
/// How many times a server may answer "partial success" before the login is given up. A server
/// that always does (two methods that each only move to the other) would otherwise ask for the
/// same password again and again.
const MAX_PARTIAL_ROUNDS: usize = 8;

pub(crate) struct AuthCtx<'a> {
    pub ep: &'a Endpoint,
    pub prompter: &'a dyn Prompter,
    pub net_timeout: Duration,
    /// Which hop is being authenticated (named in every prompt).
    pub hop: Hop,
    /// Legacy mode: SHA-1 RSA signatures (`ssh-rsa`) may be used.
    pub legacy: bool,
    /// The connection's loss signal (`LossSignal`): a wait for the security-key turn ends with it.
    pub loss: tokio::sync::watch::Receiver<Option<SshError>>,
    /// Set by the handler when the server itself ended the connection with a disconnect message:
    /// a decision of the server (too many tries, a ban), never a link that died.
    pub server_ended: Arc<std::sync::atomic::AtomicBool>,
}

/// RSA signature hashes to try for a key, best first. `server` is what
/// `Handle::best_supported_rsa_hash` reported: `Some(Some(h))` the server wants `h`,
/// `Some(None)` it accepts only SHA-1 `ssh-rsa`, `None` it did not say (no `server-sig-algs`).
/// Modern mode never signs with SHA-1: unknown means `rsa-sha2-512`, then `rsa-sha2-256`.
pub(crate) fn rsa_hash_candidates(
    server: Option<Option<russh::keys::HashAlg>>,
    legacy: bool,
) -> Vec<Option<russh::keys::HashAlg>> {
    use russh::keys::HashAlg;
    match server {
        Some(Some(h)) => vec![Some(h)],
        Some(None) if legacy => vec![None],
        Some(None) => Vec::new(),
        None if legacy => vec![Some(HashAlg::Sha512), Some(HashAlg::Sha256), None],
        None => vec![Some(HashAlg::Sha512), Some(HashAlg::Sha256)],
    }
}

struct State {
    remaining: Vec<MethodKind>,
    tried: Vec<String>,
    key_attempts: usize,
    /// An answer the user typed for keyboard-interactive was refused: a later password question
    /// says so (the user otherwise sees the same question again with no word about the first).
    typed_refused: Option<String>,
    /// A typed or saved password, or any keyboard-interactive answer, was sent to the server. A
    /// link that ends after that is not told apart from a server that turned the login down and
    /// closed the socket (a ban list does that), so it never becomes a retried lost connection.
    secret_sent: bool,
}

enum Step {
    Success,
    Failed,
}

impl State {
    /// Record why the remaining keys were not offered once the cap is reached (once).
    fn note_key_cap(&mut self) {
        let note = format!(
            "publickey (key limit of {MAX_KEY_ATTEMPTS} reached; the remaining keys were not tried)"
        );
        if self.key_attempts >= MAX_KEY_ATTEMPTS && !self.tried.contains(&note) {
            self.tried.push(note);
        }
    }
    fn offers(&self, m: MethodKind) -> bool {
        self.remaining.contains(&m)
    }
    fn apply(&mut self, r: AuthResult) -> (Step, bool) {
        match r {
            AuthResult::Success => (Step::Success, false),
            AuthResult::Failure {
                remaining_methods,
                partial_success,
            } => {
                self.remaining = remaining_methods.iter().cloned().collect();
                (Step::Failed, partial_success)
            }
        }
    }
}

fn method_name(m: AuthMethod) -> &'static str {
    match m {
        AuthMethod::Agent => "agent",
        AuthMethod::PublicKey => "publickey",
        AuthMethod::KeyboardInteractive => "keyboard-interactive",
        AuthMethod::Password => "password",
    }
}

async fn net<T>(
    ctx: &AuthCtx<'_>,
    what: &'static str,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, SshError> {
    Deadline::new(ctx.net_timeout).run(what, fut).await
}

pub(crate) async fn authenticate(
    handle: &mut Handle<ClientHandler>,
    ctx: &AuthCtx<'_>,
) -> Result<(), SshError> {
    let mut st = State {
        remaining: Vec::new(),
        tried: Vec::new(),
        key_attempts: 0,
        typed_refused: None,
        secret_sent: false,
    };
    let r = authenticate_methods(handle, ctx, &mut st).await;
    if matches!(r, Err(SshError::AuthFailed { .. })) {
        // A link that dies during the login ends like a refusal (the reply never comes). The
        // reader task has seen the end by then, so the loss signal or the handle says so.
        let lost = ctx.loss.borrow().clone();
        let ended = LoginEnd {
            transport_closed: handle.is_closed(),
            loss: lost,
            server_ended: ctx.server_ended.load(std::sync::atomic::Ordering::SeqCst),
            secret_sent: st.secret_sent,
        };
        return refusal_or_lost(r, ended);
    }
    r
}

/// A refusal that happened because the transport was gone is a lost connection, not a refusal:
/// the user is not told to check the password or key, and auto-reconnect may try again.
fn refusal_or_lost(r: Result<(), SshError>, end: LoginEnd) -> Result<(), SshError> {
    // A server that ended the connection itself with a disconnect message (too many tries, a ban)
    // turned the login down: that stays a refusal, and auto-reconnect must not try the same wrong
    // password again. Only a transport error (reset, early end of file, keepalive) is a lost link.
    if end.server_ended || end.secret_sent {
        return r;
    }
    match (&r, end.loss) {
        (Err(SshError::AuthFailed { .. }), Some(l @ SshError::ConnectionLost(_))) => Err(l),
        (Err(SshError::AuthFailed { .. }), _) if end.transport_closed => Err(
            SshError::ConnectionLost("the connection closed during login".into()),
        ),
        _ => r,
    }
}

/// What is known about how the connection ended when a login came out as a refusal.
struct LoginEnd {
    transport_closed: bool,
    loss: Option<SshError>,
    /// The server sent a disconnect message.
    server_ended: bool,
    /// A password or an interactive answer was sent during this login.
    secret_sent: bool,
}

async fn authenticate_methods(
    handle: &mut Handle<ClientHandler>,
    ctx: &AuthCtx<'_>,
    st: &mut State,
) -> Result<(), SshError> {
    let user = ctx.ep.user.clone();
    match net(
        ctx,
        "authentication",
        handle.authenticate_none(user.clone()),
    )
    .await?
    .map_err(SshError::from)?
    {
        AuthResult::Success => return Ok(()),
        r => {
            st.apply(r);
        }
    }
    let mut attempted: HashSet<AuthMethod> = HashSet::new();
    let mut partial_rounds = 0usize;
    let mut methods = ctx.ep.auth.clone();
    let interactive = ctx.prompter.is_interactive();
    if !interactive {
        // A question nobody can answer stays open: the protocol layer waits for its answer and
        // sends nothing else, and answering it with nothing would be a failed login on the
        // server. So that method goes last (the sort is stable), and the login ends there.
        methods.sort_by_key(|m| *m == AuthMethod::KeyboardInteractive);
    }
    loop {
        let mut progressed = false;
        for &m in &methods {
            if attempted.contains(&m) {
                continue;
            }
            let kind = match m {
                AuthMethod::Agent | AuthMethod::PublicKey => MethodKind::PublicKey,
                AuthMethod::KeyboardInteractive => MethodKind::KeyboardInteractive,
                AuthMethod::Password => MethodKind::Password,
            };
            if !st.offers(kind) {
                continue;
            }
            attempted.insert(m);
            progressed = true;
            ctx.prompter.progress(Progress::Authenticating {
                user: user.clone(),
                method: method_name(m),
            });
            let outcome = match m {
                AuthMethod::Agent => try_agent(handle, ctx, st).await?,
                AuthMethod::PublicKey => try_keys(handle, ctx, st).await?,
                AuthMethod::KeyboardInteractive => try_kbd(handle, ctx, st).await?,
                AuthMethod::Password => try_password(handle, ctx, st).await?,
            };
            match outcome {
                Outcome::Success => return Ok(()),
                Outcome::Nothing => {}
                // Nothing can be sent while the question is open.
                Outcome::LeftOpen => {
                    st.tried.push(method_name(m).to_string());
                    progressed = false;
                    break;
                }
                Outcome::Failed { partial } => {
                    st.tried.push(method_name(m).to_string());
                    if partial {
                        ctx.prompter.progress(Progress::PartialSuccess {
                            hop: ctx.hop.clone(),
                            method: m,
                        });
                        partial_rounds += 1;
                        if partial_rounds >= MAX_PARTIAL_ROUNDS {
                            st.tried.dedup();
                            st.tried.push(format!(
                                "gave up: the server answered partial success {MAX_PARTIAL_ROUNDS} times without accepting the login"
                            ));
                            return Err(SshError::AuthFailed {
                                tried: std::mem::take(&mut st.tried),
                            });
                        }
                        // The server moved to the next stage: earlier methods may be needed again.
                        attempted.clear();
                        attempted.insert(m);
                        // What the server takes now may include a method that stands before
                        // keyboard-interactive, which stays the last one tried.
                        if !interactive {
                            break;
                        }
                    }
                }
            }
        }
        if !progressed {
            break;
        }
    }
    st.tried.dedup();
    Err(SshError::AuthFailed {
        tried: std::mem::take(&mut st.tried),
    })
}

enum Outcome {
    Success,
    /// A question was asked that nobody can answer: it stays open, and the login ends.
    LeftOpen,
    /// Nothing could be attempted (no keys, no agent, ...).
    Nothing,
    Failed {
        partial: bool,
    },
}

// ---------------------------------------------------------------- agent

/// How long connecting to the agent may take. russh's named-pipe connect retries
/// `ERROR_PIPE_BUSY` forever; a stuck agent must not hang the login.
const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time to wait for a physical touch on a FIDO2 hardware security key.
pub(crate) const SECURITY_KEY_TOUCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Bound an agent connect attempt by `limit`. The flag says the failure was "not found"
/// (`io::ErrorKind::NotFound`: no such pipe or socket), judged by `is_not_found` on the typed error.
async fn bounded_kind<T, E: std::fmt::Display>(
    what: String,
    limit: Duration,
    is_not_found: impl Fn(&E) -> bool,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, (SshError, bool)> {
    match tokio::time::timeout(limit, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err((
            SshError::Agent(format!("cannot connect to {what}: {}", agent_text(&e))),
            is_not_found(&e),
        )),
        Err(_) => Err((
            SshError::Agent(format!(
                "cannot connect to {what}: no answer within {} s",
                limit.as_secs()
            )),
            false,
        )),
    }
}

/// [`bounded_kind`] without the "not found" flag.
async fn bounded<T, E: std::fmt::Display>(
    what: String,
    limit: Duration,
    fut: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, SshError> {
    bounded_kind(what, limit, |_| false, fut)
        .await
        .map_err(|(e, _)| e)
}

type DynAgent = AgentClient<Box<dyn russh::keys::agent::client::AgentStream + Send + Unpin>>;

/// Why an agent could not be connected.
#[cfg_attr(not(windows), allow(dead_code))]
enum ConnectFail {
    /// The built-in default pipe does not exist and no Pageant answers: no agent is running.
    Absent,
    Failed(SshError),
}

/// Pageant, if one answers. `connect_pageant` succeeds lazily even when no Pageant runs (the
/// failure only shows on the first request), so ask it for its keys to know it is there.
#[cfg(windows)]
async fn pageant_if_running(limit: Duration) -> Option<DynAgent> {
    let mut c = bounded("Pageant".into(), limit, AgentClient::connect_pageant())
        .await
        .ok()?;
    bounded("Pageant".into(), limit, c.request_identities())
        .await
        .ok()?;
    Some(c.dynamic())
}

async fn connect_agent(choice: crate::platform::AgentChoice) -> Result<DynAgent, ConnectFail> {
    use crate::platform::AgentEndpoint;
    let limit = AGENT_CONNECT_TIMEOUT;
    #[cfg(windows)]
    let explicit = choice.explicit;
    match choice.endpoint {
        #[cfg(unix)]
        AgentEndpoint::UnixSocket(path) => {
            Ok(
                bounded(quoted_path(&path), limit, AgentClient::connect_uds(&path))
                    .await
                    .map_err(ConnectFail::Failed)?
                    .dynamic(),
            )
        }
        #[cfg(windows)]
        AgentEndpoint::NamedPipe(path) => {
            // Pageant is a fallback for the built-in default only: when the user named a pipe and it
            // fails, that is the error (silently asking another agent would hide it).
            let not_found = |e: &russh::keys::Error| matches!(e, russh::keys::Error::IO(io) if io.kind() == std::io::ErrorKind::NotFound);
            match bounded_kind(
                quoted_path(&path),
                limit,
                not_found,
                AgentClient::connect_named_pipe(&path),
            )
            .await
            {
                Ok(c) => Ok(c.dynamic()),
                Err((e, _)) if explicit => Err(ConnectFail::Failed(e)),
                Err((e, nf)) => match pageant_if_running(limit).await {
                    Some(c) => Ok(c),
                    None if nf => Err(ConnectFail::Absent),
                    None => Err(ConnectFail::Failed(e)),
                },
            }
        }
        #[cfg(windows)]
        AgentEndpoint::Pageant => {
            Ok(
                bounded("Pageant".into(), limit, AgentClient::connect_pageant())
                    .await
                    .map_err(ConnectFail::Failed)?
                    .dynamic(),
            )
        }
        #[cfg(not(unix))]
        AgentEndpoint::UnixSocket(path) => Err(ConnectFail::Failed(SshError::Agent(format!(
            "unix sockets are not supported here: {}",
            quoted_path(&path)
        )))),
        #[cfg(not(windows))]
        AgentEndpoint::NamedPipe(path) => Err(ConnectFail::Failed(SshError::Agent(format!(
            "named pipes are not supported here: {}",
            quoted_path(&path)
        )))),
        #[cfg(not(windows))]
        AgentEndpoint::Pageant => Err(ConnectFail::Failed(SshError::Agent(
            "Pageant is only available on Windows".into(),
        ))),
    }
}

fn identity_filter_paths(
    identities_only: bool,
    identity_files: &[PathBuf],
) -> Option<Vec<PublicKey>> {
    if !identities_only {
        return None;
    }
    let mut v = Vec::new();
    for p in identity_files {
        if let Some(k) = super::key_info::extract_public_key_from_path(p) {
            v.push(k);
        }
    }
    Some(v)
}

#[cfg(test)]
fn identity_filter(ep: &Endpoint) -> Option<Vec<PublicKey>> {
    identity_filter_paths(ep.identities_only, &ep.identity_files)
}

/// Hashes to try for a key of this algorithm: just `None` for non-RSA keys.
async fn rsa_hashes(
    handle: &Handle<ClientHandler>,
    alg: Algorithm,
    legacy: bool,
) -> Vec<Option<russh::keys::HashAlg>> {
    if !alg.is_rsa() {
        return vec![None];
    }
    let server = handle.best_supported_rsa_hash().await.ok().flatten();
    rsa_hash_candidates(server, legacy)
}

/// Connect to the agent and list its identities. `Err` is the entry for the "tried" list of the
/// final authentication error: the agent is skipped, not fatal.
async fn agent_identities(
    choice: crate::platform::AgentChoice,
) -> Result<(DynAgent, Vec<AgentIdentity>), String> {
    let endpoint = endpoint_name(&choice.endpoint);
    let mut agent = connect_agent(choice)
        .await
        .map_err(|e| agent_unusable(&endpoint, e))?;
    let ids = tokio::time::timeout(AGENT_CONNECT_TIMEOUT, agent.request_identities())
        .await
        .map_err(|_| format!("agent {endpoint}: timed out listing keys"))?
        .map_err(|e| format!("agent: listing keys failed: {}", agent_text(&e)))?;
    Ok((agent, ids))
}

/// The public keys (and comments) an agent offers, for the key list in Settings. A certificate
/// is listed as its key. `Err` is one line saying why the agent could not be asked.
pub(super) async fn agent_public_keys(
    choice: crate::platform::AgentChoice,
) -> Result<Vec<(PublicKey, String)>, String> {
    let (_agent, ids) = agent_identities(choice).await?;
    Ok(ids
        .into_iter()
        .map(|id| match id {
            AgentIdentity::PublicKey { key, comment } => (key, comment),
            AgentIdentity::Certificate {
                certificate,
                comment,
            } => (
                PublicKey::new(certificate.public_key().clone(), comment.clone()),
                comment,
            ),
        })
        .collect())
}

/// An agent endpoint path from IdentityAgent / SSH_AUTH_SOCK is unvalidated: show it quoted, with
/// control and bidi characters escaped.
fn quoted_path(p: &Path) -> String {
    crate::platform::quote_untrusted(&p.display().to_string(), 120)
}

/// Error text from the agent or the OS, escaped once. The agent is an untrusted peer.
fn agent_text(e: &dyn std::fmt::Display) -> String {
    crate::platform::quote_untrusted(&e.to_string(), 200)
}

/// The endpoint as the user would type it (quoted if it is a path).
fn endpoint_name(e: &crate::platform::AgentEndpoint) -> String {
    use crate::platform::AgentEndpoint;
    match e {
        AgentEndpoint::UnixSocket(p) | AgentEndpoint::NamedPipe(p) => quoted_path(p),
        AgentEndpoint::Pageant => "Pageant".into(),
    }
}

/// The tried-list entry for an agent that could not be connected. An explicit endpoint keeps the
/// full reason. The built-in default that is simply absent (no such pipe, and no Pageant either) is
/// worded plainly, so it does not read as the cause of a failed login on a machine that never ran
/// an agent.
fn agent_unusable(endpoint: &str, e: ConnectFail) -> String {
    match e {
        ConnectFail::Absent => format!("agent: none running ({endpoint}, Pageant)"),
        ConnectFail::Failed(SshError::Agent(m)) => format!("agent: {m}"),
        ConnectFail::Failed(other) => format!("agent: {}", agent_text(&other)),
    }
}

/// Record why the agent was unusable in the list the final error shows.
fn note_unusable_agent(st: &mut State, reason: String) {
    st.tried.push(reason);
}

/// Connect to the agent; on failure note the reason in `st` and return `None`.
async fn agent_or_note(
    choice: crate::platform::AgentChoice,
    st: &mut State,
) -> Option<(DynAgent, Vec<AgentIdentity>)> {
    match agent_identities(choice).await {
        Ok(v) => Some(v),
        Err(reason) => {
            note_unusable_agent(st, reason);
            None
        }
    }
}

fn agent_failed_to_sign(pk: &PublicKey, e: &dyn std::fmt::Display) -> String {
    format!(
        "agent could not sign with {} {}: {}",
        pk.algorithm(),
        pk.fingerprint(russh::keys::HashAlg::Sha256),
        agent_text(e)
    )
}

/// RAII guard that unconditionally emits [`Progress::SecurityKeyDone`] on drop (success, error,
/// timeout, or task cancellation).
struct TouchGuard<'a> {
    prompter: &'a dyn Prompter,
    hop: Hop,
}

impl Drop for TouchGuard<'_> {
    fn drop(&mut self) {
        self.prompter.progress(Progress::SecurityKeyDone {
            hop: self.hop.clone(),
        });
    }
}

type AgentSignError = <DynAgent as russh::Signer>::Error;

#[derive(Debug)]
enum SignerError {
    Agent(AgentSignError),
    TouchTimeout(Duration),
    /// The connection was lost (the server closed it) while this waited for its turn: no touch was
    /// asked for, and the attempt ends with the loss.
    Lost(SshError),
}

impl From<russh::SendError> for SignerError {
    fn from(e: russh::SendError) -> Self {
        SignerError::Agent(e.into())
    }
}

impl std::fmt::Display for SignerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SignerError::Agent(e) => write!(f, "{e}"),
            SignerError::TouchTimeout(limit) => write!(
                f,
                "timed out waiting for security key touch ({} s)",
                limit.as_secs()
            ),
            SignerError::Lost(e) => write!(
                f,
                "the connection was lost while waiting for another connection's security-key touch: {e}"
            ),
        }
    }
}

/// One security-key touch at a time in this process. The agent signs one request at a time, so a
/// second connection asking for a touch while another waits would show its own touch request and
/// run its own timeout while the key is still busy with the first. It waits here instead, saying
/// only that it waits ([`Progress::SecurityKeyQueued`]), and asks (and starts its timeout) when its
/// turn comes. Waiting is cancel-safe: dropping the sign future while it waits leaves the turn to
/// the others; a connection lost while it waits stops waiting ([`NotifyingSigner::loss`]).
static SECURITY_KEY_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Resolves with the connection's loss (a server disconnect or a transport error). Never resolves
/// for a connection that cannot report one any more (its sender is gone).
async fn connection_lost(loss: &mut tokio::sync::watch::Receiver<Option<SshError>>) -> SshError {
    loop {
        if let Some(e) = loss.borrow_and_update().clone() {
            return e;
        }
        if loss.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Wraps an SSH agent signer to emit [`Progress::SecurityKeyTouch`] / [`Progress::SecurityKeyDone`]
/// and pause the connection [`Deadline`] while waiting for physical user presence on FIDO2 keys
/// (and for its turn, [`SECURITY_KEY_TURN`]).
struct NotifyingSigner<'a> {
    agent: &'a mut DynAgent,
    deadline: Deadline,
    prompter: &'a dyn Prompter,
    hop: Hop,
    comment: String,
    touch_timeout: Duration,
    /// Whose turn it is to ask for a touch: [`SECURITY_KEY_TURN`] (tests give their own).
    turn: &'a tokio::sync::Mutex<()>,
    /// The connection's loss signal: waiting for the turn ends when the server closes the
    /// connection meanwhile (LoginGraceTime), and a lost connection never asks for a touch.
    loss: tokio::sync::watch::Receiver<Option<SshError>>,
}

impl russh::Signer for NotifyingSigner<'_> {
    type Error = SignerError;

    async fn auth_sign(
        &mut self,
        key: &AgentIdentity,
        hash_alg: Option<russh::keys::HashAlg>,
        to_sign: Vec<u8>,
    ) -> Result<Vec<u8>, Self::Error> {
        let pk = key.public_key();
        let alg = pk.algorithm();
        if super::key_info::is_security_key_algorithm(&alg) {
            let key_type = match key {
                AgentIdentity::Certificate { certificate, .. } => {
                    certificate.algorithm().to_certificate_type()
                }
                AgentIdentity::PublicKey { .. } => alg.as_str().to_string(),
            };
            let fingerprint = pk.fingerprint(russh::keys::HashAlg::Sha256).to_string();
            let comment = Untrusted::line(&self.comment, MAX_NAME_CHARS);
            let limit = self.touch_timeout;
            let deadline = self.deadline.clone();
            let mut loss = self.loss.clone();
            // The connection's clock stands still while this waits for its turn and for the touch.
            deadline
                .asking(async {
                    // Declared first, dropped last: `Done` is sent before the turn is passed on.
                    let _turn = match self.turn.try_lock() {
                        Ok(turn) => turn,
                        Err(_) => {
                            self.prompter.progress(Progress::SecurityKeyQueued {
                                hop: self.hop.clone(),
                            });
                            tokio::select! {
                                turn = self.turn.lock() => turn,
                                e = connection_lost(&mut loss) => return Err(SignerError::Lost(e)),
                            }
                        }
                    };
                    // Lost while it waited (or before): no touch for a dead connection.
                    if let Some(e) = loss.borrow().clone() {
                        return Err(SignerError::Lost(e));
                    }
                    self.prompter.progress(Progress::SecurityKeyTouch {
                        hop: self.hop.clone(),
                        key_type,
                        fingerprint,
                        comment,
                    });
                    let _guard = TouchGuard {
                        prompter: self.prompter,
                        hop: self.hop.clone(),
                    };
                    match tokio::time::timeout(limit, self.agent.auth_sign(key, hash_alg, to_sign))
                        .await
                    {
                        Ok(Ok(sig)) => Ok(sig),
                        Ok(Err(e)) => Err(SignerError::Agent(e)),
                        Err(_) => Err(SignerError::TouchTimeout(limit)),
                    }
                })
                .await
        } else {
            self.agent
                .auth_sign(key, hash_alg, to_sign)
                .await
                .map_err(SignerError::Agent)
        }
    }
}

async fn try_agent(
    handle: &mut Handle<ClientHandler>,
    ctx: &AuthCtx<'_>,
    st: &mut State,
) -> Result<Outcome, SshError> {
    // An agent path that is not acceptable (on Windows: not a local pipe or "pageant") is a
    // configuration error the user must see. An agent that is simply not there, or not
    // answering in time, is "nothing to try".
    let Some(choice) =
        crate::platform::agent_choice(ctx.ep.agent_socket.as_deref()).map_err(SshError::Agent)?
    else {
        return Ok(Outcome::Nothing);
    };
    let Some((mut agent, ids)) = agent_or_note(choice, st).await else {
        // Not fatal (other methods still run); the reason is in the tried list.
        return Ok(Outcome::Nothing);
    };
    let filter = if ctx.ep.identities_only {
        let paths = ctx.ep.identity_files.clone();
        tokio::task::spawn_blocking(move || identity_filter_paths(true, &paths))
            .await
            .map_err(|e| SshError::Io(e.to_string()))?
    } else {
        None
    };
    let user = ctx.ep.user.clone();
    let mut tried_any = false;
    let mut partial_any = false;
    for id in ids {
        if st.key_attempts >= MAX_KEY_ATTEMPTS || !st.offers(MethodKind::PublicKey) {
            st.note_key_cap();
            break;
        }
        let pk = id.public_key().into_owned();
        if let Some(f) = &filter
            && !f.iter().any(|k| k.key_data() == pk.key_data())
        {
            continue;
        }
        let hashes = rsa_hashes(handle, pk.algorithm(), ctx.legacy).await;
        if hashes.is_empty() {
            st.tried.push(
                "agent key (the server accepts only SHA-1 RSA signatures; legacy mode is off)"
                    .into(),
            );
            continue;
        }
        st.key_attempts += 1;
        tried_any = true;
        let mut stop = false;
        for hash in hashes {
            let deadline = Deadline::new(ctx.net_timeout);
            let mut signer = NotifyingSigner {
                agent: &mut agent,
                deadline: deadline.clone(),
                prompter: ctx.prompter,
                hop: ctx.hop.clone(),
                comment: id.comment().to_string(),
                touch_timeout: SECURITY_KEY_TOUCH_TIMEOUT,
                turn: &SECURITY_KEY_TURN,
                loss: ctx.loss.clone(),
            };
            let res = match id.clone() {
                AgentIdentity::PublicKey { key, .. } => {
                    deadline
                        .run(
                            "agent authentication",
                            handle.authenticate_publickey_with(
                                user.clone(),
                                key,
                                hash,
                                &mut signer,
                            ),
                        )
                        .await?
                }
                AgentIdentity::Certificate { certificate, .. } => {
                    deadline
                        .run(
                            "agent authentication",
                            handle.authenticate_certificate_with(
                                user.clone(),
                                certificate,
                                hash,
                                &mut signer,
                            ),
                        )
                        .await?
                }
            };
            match res {
                Ok(r) => {
                    let (step, partial) = st.apply(r);
                    if matches!(step, Step::Success) {
                        return Ok(Outcome::Success);
                    }
                    partial_any |= partial;
                    if partial {
                        stop = true;
                        break;
                    }
                }
                Err(SignerError::Lost(e)) => return Err(e),
                Err(e) => {
                    // The agent refused to sign or timed out waiting for touch: record why.
                    // A touch timeout leaves an unread response on the agent stream, so stop
                    // reusing this agent connection and let subsequent auth methods proceed.
                    let desynced = matches!(e, SignerError::TouchTimeout(_));
                    st.tried.push(agent_failed_to_sign(&pk, &e));
                    if desynced {
                        stop = true;
                    }
                    break;
                }
            }
            if !st.offers(MethodKind::PublicKey) {
                break;
            }
        }
        if stop {
            break;
        }
    }
    Ok(if tried_any {
        Outcome::Failed {
            partial: partial_any,
        }
    } else {
        Outcome::Nothing
    })
}

// ----------------------------------------------------------- key files

fn default_identity_files() -> Vec<PathBuf> {
    let Some(h) = home_dir() else {
        return Vec::new();
    };
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|n| h.join(".ssh").join(n))
        .filter(|p| p.exists())
        .collect()
}

fn load_cert_for(ep: &Endpoint, key_path: &Path, key: &PrivateKey) -> Option<Certificate> {
    let mut candidates: Vec<PathBuf> = ep
        .certificate_files
        .iter()
        .map(|p| expand_tilde(&p.to_string_lossy()))
        .collect();
    let mut adj = key_path.as_os_str().to_owned();
    adj.push("-cert.pub");
    candidates.push(PathBuf::from(adj));
    candidates
        .into_iter()
        .filter_map(|p| russh::keys::load_openssh_certificate(&p).ok())
        .find(|c| c.public_key() == key.public_key().key_data())
}

enum Loaded {
    Key(Box<PrivateKey>),
    Skip(String),
}

/// Read a key, asking for the passphrase when it is encrypted.
/// Hardware security keys (`sk-*`) are detected via their unencrypted public header before any
/// passphrase prompt and skipped with an actionable agent hint.
async fn load_key(ctx: &AuthCtx<'_>, path: &Path) -> Result<Loaded, SshError> {
    let inspect_path = path.to_path_buf();
    let inspected =
        tokio::task::spawn_blocking(move || super::key_info::inspect_key_file(&inspect_path))
            .await
            .map_err(|e| SshError::Io(e.to_string()))?;
    if let Ok(info) = inspected
        && info.is_security_key
    {
        return Ok(Loaded::Skip(format!(
            "hardware security key ({}) requires an SSH agent; add it with ssh-add or use an agent such as ssh-agent / Pageant",
            info.algorithm
        )));
    }
    // The file is read once (bounded); every attempt decodes this text.
    let p = path.to_path_buf();
    let text = match tokio::task::spawn_blocking(move || read_key_text(&p))
        .await
        .map_err(|e| SshError::Io(e.to_string()))?
    {
        Ok(t) => Arc::new(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Loaded::Skip("not found".into()));
        }
        Err(e) => return Ok(Loaded::Skip(e.to_string())),
    };
    // A PuTTY .ppk says in its plain header whether a passphrase is needed, and what it costs
    // to derive the key: a file the header already shows to be unusable is not handed to the
    // decoder (no passphrase question, no Argon2 run).
    let ppk = super::key_info::parse_ppk_header(&text);
    if let Some(h) = &ppk
        && let Some(problem) = h.problem()
    {
        return Ok(Loaded::Skip(problem));
    }
    if ppk.is_none() && text.trim_start().starts_with("PuTTY-User-Key-File-") {
        return Ok(Loaded::Skip(
            "PuTTY key file is in an old format (version 1) or damaged; open it in PuTTYgen and save it again, or export it as an OpenSSH key".into(),
        ));
    }
    let is_ppk = ppk.is_some();
    let ppk_encrypted = ppk.as_ref().is_some_and(|h| h.encrypted);
    let t = text.clone();
    let first = if ppk_encrypted {
        Err(russh::keys::Error::KeyIsEncrypted)
    } else {
        tokio::task::spawn_blocking(move || russh::keys::decode_secret_key(&t, None))
            .await
            .map_err(|e| SshError::Io(e.to_string()))?
    };
    match first {
        Ok(k) => return Ok(Loaded::Key(Box::new(k))),
        Err(russh::keys::Error::KeyIsEncrypted) => {}
        Err(e) if is_ppk => return Ok(Loaded::Skip(ppk_skip_text(&e))),
        Err(e) => return Ok(Loaded::Skip(e.to_string())),
    }
    // A legacy PEM (Proc-Type: 4,ENCRYPTED) has no check value: a wrong passphrase mostly fails
    // on padding but, 1 time in about 256, leaves valid padding and fails later, in the key
    // parser. For such a file every decode error after a passphrase was supplied means "wrong".
    let legacy_pem = is_legacy_encrypted_pem(text.as_bytes());
    for attempt in 1..=MAX_PASSPHRASE_ATTEMPTS {
        let Some(pass) = ctx
            .prompter
            .key_passphrase(PassphraseRequest {
                hop: ctx.hop.clone(),
                key_path: path.to_path_buf(),
                attempt,
            })
            .await
        else {
            if !ctx.prompter.is_interactive() {
                return Ok(Loaded::Skip("needs a passphrase".into()));
            }
            return Err(SshError::Cancelled);
        };
        let t = text.clone();
        let r = tokio::task::spawn_blocking(move || {
            russh::keys::decode_secret_key(&t, Some(pass.expose()))
        })
        .await
        .map_err(|e| SshError::Io(e.to_string()))?;
        match r {
            Ok(k) => return Ok(Loaded::Key(Box::new(k))),
            Err(e) if is_ppk && is_wrong_ppk_passphrase(&e) => {}
            Err(e) if is_ppk => return Ok(Loaded::Skip(ppk_skip_text(&e))),
            Err(e) if is_wrong_passphrase(&e, legacy_pem) => {}
            // Another reason (unsupported cipher, corrupt or mismatched key): asking again
            // cannot help, and "wrong passphrase" would send the user the wrong way.
            Err(e) => return Ok(Loaded::Skip(e.to_string())),
        }
    }
    Ok(Loaded::Skip("wrong passphrase".into()))
}

/// A PuTTY .ppk is decrypted and then checked against its MAC: a wrong passphrase gives a wrong
/// MAC and nothing else does. Any other error (the key inside is not valid, an unsupported
/// algorithm) comes after a good MAC, so the passphrase was right.
fn is_wrong_ppk_passphrase(e: &russh::keys::Error) -> bool {
    matches!(e, russh::keys::Error::SshKey(russh::keys::ssh_key::Error::Ppk(p))
        if p.to_string().contains("incorrect MAC"))
}

/// What to say when a .ppk could not be opened for a reason that is not the passphrase. The
/// error is reduced to one of two sentences: nothing from the file or the passphrase is shown.
fn ppk_skip_text(e: &russh::keys::Error) -> String {
    if is_wrong_ppk_passphrase(e) {
        "PuTTY key file: incorrect MAC (the file was changed or is damaged)".to_string()
    } else {
        "PuTTY key file is damaged or not supported".to_string()
    }
}

/// The decrypt errors a wrong passphrase causes: the OpenSSH format's check value does not
/// match, the padding of a PKCS#5/PKCS#8 body is wrong, or PKCS#8 reports a failed decryption.
/// Anything else (unsupported cipher or KDF, truncated or inconsistent key) is not the
/// passphrase's fault.
fn is_wrong_passphrase(e: &russh::keys::Error, legacy_pem: bool) -> bool {
    use russh::keys::Error as E;
    match e {
        E::SshKey(russh::keys::ssh_key::Error::Crypto) | E::Unpad(_) => true,
        E::Pkcs8(p) => p.to_string().contains("decryption failed"),

        // A legacy PEM has no check value: after valid padding the garbage fails in the parser.
        // An unsupported key type or cipher (and an I/O error) is not that.
        E::Der(_) | E::Pkcs1(_) | E::Rsa(_) | E::KeyIsCorrupt => legacy_pem,
        _ => false,
    }
}

/// Largest key file read (private keys are a few KiB; RSA 16384 about 13 KiB).
const MAX_KEY_FILE_BYTES: u64 = 256 * 1024;

fn read_key_text(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_KEY_FILE_BYTES + 1)
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_KEY_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "key file is larger than 256 KiB",
        ));
    }
    String::from_utf8(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Whether this is a legacy encrypted PEM: `Proc-Type: 4,ENCRYPTED` in the header block, that
/// is between the BEGIN line and the first blank line (the same text in a comment before the
/// key or in the body does not count).
fn is_legacy_encrypted_pem(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let mut in_header = false;
    for line in text.lines() {
        let line = line.trim();
        if !in_header {
            in_header = line.starts_with("-----BEGIN ");
            continue;
        }
        if line.is_empty() || !line.contains(':') {
            return false;
        }
        if line == "Proc-Type: 4,ENCRYPTED" {
            return true;
        }
    }
    false
}

async fn try_keys(
    handle: &mut Handle<ClientHandler>,
    ctx: &AuthCtx<'_>,
    st: &mut State,
) -> Result<Outcome, SshError> {
    let ep = ctx.ep;
    let files: Vec<PathBuf> = if !ep.identity_files.is_empty() {
        ep.identity_files
            .iter()
            .map(|p| expand_tilde(&p.to_string_lossy()))
            .collect()
    } else if ep.identities_only {
        Vec::new()
    } else {
        default_identity_files()
    };
    let user = ep.user.clone();
    let mut tried_any = false;
    let mut partial_any = false;
    for path in files {
        if st.key_attempts >= MAX_KEY_ATTEMPTS || !st.offers(MethodKind::PublicKey) {
            st.note_key_cap();
            break;
        }
        let key = match load_key(ctx, &path).await? {
            Loaded::Key(k) => *k,
            Loaded::Skip(why) => {
                st.tried
                    .push(format!("publickey ({}: {why})", path.display()));
                continue;
            }
        };
        let hashes = rsa_hashes(handle, key.algorithm(), ctx.legacy).await;
        let cert = load_cert_for(ep, &path, &key);
        let key = Arc::new(key);
        if hashes.is_empty() {
            st.tried.push(format!(
                "publickey ({}: the server accepts only SHA-1 RSA signatures; legacy mode is off)",
                path.display()
            ));
            continue;
        }
        if let Some(cert) = cert {
            st.key_attempts += 1;
            tried_any = true;
            let mut stop = false;
            for &hash in &hashes {
                let r = net(
                    ctx,
                    "authentication",
                    handle.authenticate_openssh_cert(
                        user.clone(),
                        PrivateKeyWithHashAlg::new(key.clone(), hash),
                        cert.clone(),
                    ),
                )
                .await?
                .map_err(SshError::from)?;
                let (step, partial) = st.apply(r);
                if matches!(step, Step::Success) {
                    return Ok(Outcome::Success);
                }
                partial_any |= partial;
                if partial {
                    stop = true;
                    break;
                }
                if !st.offers(MethodKind::PublicKey) {
                    break;
                }
            }
            if stop || st.key_attempts >= MAX_KEY_ATTEMPTS || !st.offers(MethodKind::PublicKey) {
                break;
            }
        }
        st.key_attempts += 1;
        tried_any = true;
        let mut stop = false;
        for hash in hashes {
            let r = net(
                ctx,
                "authentication",
                handle.authenticate_publickey(
                    user.clone(),
                    PrivateKeyWithHashAlg::new(key.clone(), hash),
                ),
            )
            .await?
            .map_err(SshError::from)?;
            let (step, partial) = st.apply(r);
            if matches!(step, Step::Success) {
                return Ok(Outcome::Success);
            }
            partial_any |= partial;
            if partial {
                stop = true;
                break;
            }
            if !st.offers(MethodKind::PublicKey) {
                break;
            }
        }
        if stop {
            break;
        }
    }
    Ok(if tried_any {
        Outcome::Failed {
            partial: partial_any,
        }
    } else {
        Outcome::Nothing
    })
}

// ------------------------------------------------- keyboard-interactive

async fn try_kbd(
    handle: &mut Handle<ClientHandler>,
    ctx: &AuthCtx<'_>,
    st: &mut State,
) -> Result<Outcome, SshError> {
    let user = ctx.ep.user.clone();
    let mut resp = net(
        ctx,
        "authentication",
        handle.authenticate_keyboard_interactive_start(user, None),
    )
    .await?
    .map_err(SshError::from)?;
    let mut answered: Option<String> = None;
    for _ in 0..MAX_KBD_ROUNDS {
        match resp {
            KeyboardInteractiveAuthResponse::Success => return Ok(Outcome::Success),
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success,
            } => {
                if !partial_success && answered.is_some() {
                    st.typed_refused = answered.take();
                }
                st.remaining = remaining_methods.iter().cloned().collect();
                return Ok(Outcome::Failed {
                    partial: partial_success,
                });
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                let answers: Vec<String> = if prompts.is_empty() {
                    Vec::new()
                } else {
                    if prompts.len() > MAX_PROMPTS {
                        return Err(SshError::Protocol(format!(
                            "the server sent {} keyboard-interactive prompts in one round",
                            prompts.len()
                        )));
                    }
                    // Everything the server wrote is sanitised and marked Untrusted here, once.
                    let req = KbdIntRequest {
                        hop: ctx.hop.clone(),
                        name: Untrusted::line(&name, MAX_NAME_CHARS),
                        instructions: Untrusted::text(&instructions, MAX_INSTRUCTION_LINES),
                        prompts: prompts
                            .into_iter()
                            .map(|p| KbdPrompt {
                                text: Untrusted::line(&p.prompt, MAX_PROMPT_CHARS),
                                echo: p.echo,
                            })
                            .collect(),
                    };
                    let n = req.prompts.len();
                    answered = Some(
                        req.prompts
                            .iter()
                            .map(|p| p.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                    let Some(a) = ctx.prompter.keyboard_interactive(req).await else {
                        if !ctx.prompter.is_interactive() {
                            return Ok(Outcome::LeftOpen);
                        }
                        return Err(SshError::Cancelled);
                    };
                    if a.len() != n {
                        return Err(SshError::Protocol(
                            "prompter returned the wrong number of answers".into(),
                        ));
                    }
                    st.secret_sent = true;
                    // Move the text out of the secrets (no second copy left behind).
                    a.into_iter().map(Secret::take).collect()
                };
                resp = net(
                    ctx,
                    "authentication",
                    handle.authenticate_keyboard_interactive_respond(answers),
                )
                .await?
                .map_err(SshError::from)?;
            }
        }
    }
    Ok(Outcome::Failed { partial: false })
}

// ------------------------------------------------------------ password

async fn try_password(
    handle: &mut Handle<ClientHandler>,
    ctx: &AuthCtx<'_>,
    st: &mut State,
) -> Result<Outcome, SshError> {
    let user = ctx.ep.user.clone();
    for attempt in 1..=MAX_PASSWORD_ATTEMPTS {
        if !st.offers(MethodKind::Password) {
            break;
        }
        let Some(pw) = ctx
            .prompter
            .password(PasswordRequest {
                hop: ctx.hop.clone(),
                attempt,
                refused_before: st.typed_refused.clone(),
            })
            .await
        else {
            if !ctx.prompter.is_interactive() {
                break;
            }
            return Err(SshError::Cancelled);
        };
        // Hand the text itself to the protocol layer instead of making another copy.
        st.secret_sent = true;
        let r = net(
            ctx,
            "authentication",
            handle.authenticate_password(user.clone(), pw.take()),
        )
        .await?
        .map_err(SshError::from)?;
        let (step, partial) = st.apply(r);
        if matches!(step, Step::Success) {
            return Ok(Outcome::Success);
        }
        if partial {
            return Ok(Outcome::Failed { partial: true });
        }
    }
    Ok(Outcome::Failed { partial: false })
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::HashAlg;

    #[test]
    fn rsa_never_falls_back_to_sha1_in_modern_mode() {
        // The server sent no server-sig-algs: sha2-512, then sha2-256, never ssh-rsa.
        assert_eq!(
            rsa_hash_candidates(None, false),
            vec![Some(HashAlg::Sha512), Some(HashAlg::Sha256)]
        );
        assert!(!rsa_hash_candidates(None, false).contains(&None));
        // The server only knows ssh-rsa: refused unless legacy mode is on.
        assert!(rsa_hash_candidates(Some(None), false).is_empty());
        assert_eq!(rsa_hash_candidates(Some(None), true), vec![None]);
        // The server named a hash: use exactly that.
        assert_eq!(
            rsa_hash_candidates(Some(Some(HashAlg::Sha256)), false),
            vec![Some(HashAlg::Sha256)]
        );
        // Legacy mode may fall back to SHA-1 last.
        assert_eq!(rsa_hash_candidates(None, true).last(), Some(&None));
    }

    #[test]
    fn reaching_the_key_cap_is_named_in_the_tried_list() {
        let mut st = State {
            remaining: Vec::new(),
            tried: Vec::new(),
            key_attempts: MAX_KEY_ATTEMPTS,
            typed_refused: None,
            secret_sent: false,
        };
        st.note_key_cap();
        st.note_key_cap();
        assert_eq!(st.tried.len(), 1, "{:?}", st.tried);
        assert!(st.tried[0].contains("key limit"), "{:?}", st.tried);
        assert!(
            st.tried[0].contains(&MAX_KEY_ATTEMPTS.to_string()),
            "{:?}",
            st.tried
        );
    }

    #[tokio::test]
    async fn an_unreachable_agent_is_named_in_the_tried_list() {
        // An explicit agent path that does not exist: not fatal, but the reason must be recorded.
        let name = format!("nekoterm-test-{}", std::process::id());
        #[cfg(windows)]
        let path = PathBuf::from(format!(r"\\.\pipe\{name}"));
        #[cfg(not(windows))]
        let path = std::env::temp_dir().join(format!("{name}.sock"));
        let choice = crate::platform::agent_choice(Some(&path))
            .expect("valid path")
            .expect("an agent choice");
        let mut st = State {
            remaining: Vec::new(),
            tried: Vec::new(),
            key_attempts: 0,
            typed_refused: None,
            secret_sent: false,
        };
        // The helper try_agent uses: no agent, and the reason lands in the State's tried list.
        assert!(
            agent_or_note(choice, &mut st).await.is_none(),
            "no agent runs there"
        );
        assert_eq!(st.tried.len(), 1, "{:?}", st.tried);
        let reason = st.tried[0].clone();
        assert!(reason.starts_with("agent: cannot connect to "), "{reason}");
        assert!(reason.contains(&name), "{reason}");
        let shown = SshError::AuthFailed { tried: st.tried }.to_string();
        assert!(
            shown.starts_with("authentication failed (tried: agent: cannot connect to "),
            "{shown}"
        );
        assert!(shown.contains(&name), "{shown}");
    }

    #[tokio::test]
    async fn an_untrusted_agent_endpoint_is_shown_escaped() {
        // On Unix the endpoint comes from IdentityAgent / SSH_AUTH_SOCK unvalidated.
        let evil = PathBuf::from("/tmp/x\u{1b}[31m\nsock");
        for endpoint in [
            crate::platform::AgentEndpoint::UnixSocket(evil.clone()),
            crate::platform::AgentEndpoint::NamedPipe(evil.clone()),
        ] {
            let choice = crate::platform::AgentChoice {
                endpoint,
                explicit: true,
            };
            let mut st = State {
                remaining: Vec::new(),
                tried: Vec::new(),
                key_attempts: 0,
                typed_refused: None,
                secret_sent: false,
            };
            assert!(agent_or_note(choice, &mut st).await.is_none());
            assert_eq!(st.tried.len(), 1, "{:?}", st.tried);
            assert!(
                !st.tried[0].chars().any(char::is_control),
                "raw control character in {:?}",
                st.tried[0]
            );
            assert!(st.tried[0].contains(r"\u{1b}[31m"), "{:?}", st.tried[0]);
        }
        let named = endpoint_name(&crate::platform::AgentEndpoint::UnixSocket(evil));
        assert!(!named.chars().any(char::is_control), "{named:?}");
        assert!(
            !agent_unusable(&named, ConnectFail::Absent)
                .chars()
                .any(char::is_control)
        );
        let bad = "boom\u{1b}[2J\nline2";
        let pk = russh::keys::parse_public_key_base64(
            "AAAAC3NzaC1lZDI1NTE5AAAAIOeOGgo8tLEd8Ix1YtUZ2V6FtY9lhxqoWqMZYNS5N3Yf",
        )
        .expect("valid key");
        let sign = agent_failed_to_sign(&pk, &bad);
        assert!(!sign.chars().any(char::is_control), "{sign:?}");
    }
    #[test]
    fn the_default_agent_not_running_is_worded_plainly() {
        let pipe = r"\\.\pipe\openssh-ssh-agent";
        assert_eq!(
            agent_unusable(pipe, ConnectFail::Absent),
            format!("agent: none running ({pipe}, Pageant)")
        );
        // Any other failure keeps its full reason.
        let denied = ConnectFail::Failed(SshError::Agent(
            "cannot connect to x: Access is denied. (os error 5)".into(),
        ));
        assert_eq!(
            agent_unusable("x", denied),
            "agent: cannot connect to x: Access is denied. (os error 5)"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_missing_default_pipe_without_pageant_reads_none_running() {
        // Non-explicit endpoint (the built-in default's path), pipe absent, no Pageant: "none running".
        if pageant_if_running(Duration::from_secs(2)).await.is_some() {
            eprintln!("SKIPPED: Pageant running");
            return;
        }
        let pipe = format!(r"\\.\pipe\nekoterm-test-default-{}", std::process::id());
        let choice = crate::platform::AgentChoice {
            endpoint: crate::platform::AgentEndpoint::NamedPipe(pipe.clone().into()),
            explicit: false,
        };
        let mut st = State {
            remaining: Vec::new(),
            tried: Vec::new(),
            key_attempts: 0,
            typed_refused: None,
            secret_sent: false,
        };
        assert!(agent_or_note(choice, &mut st).await.is_none());
        assert_eq!(
            st.tried,
            vec![format!("agent: none running (\"{pipe}\", Pageant)")]
        );
    }

    #[tokio::test]
    async fn a_stuck_agent_connect_is_bounded() {
        // russh's named-pipe connect retries ERROR_PIPE_BUSY forever: the wrapper gives up.
        let t0 = std::time::Instant::now();
        let r: Result<(), SshError> = bounded(
            "pipe".into(),
            Duration::from_millis(80),
            std::future::pending::<Result<(), std::io::Error>>(),
        )
        .await;
        let e = r.expect_err("timeout");
        assert!(
            matches!(&e, SshError::Agent(m) if m.contains("cannot connect to pipe") && m.contains("no answer")),
            "{e:?}"
        );
        assert!(t0.elapsed() < Duration::from_secs(2));
        let ok: Result<u8, SshError> = bounded("x".into(), Duration::from_secs(1), async {
            Ok::<u8, std::io::Error>(3)
        })
        .await;
        assert_eq!(ok.ok(), Some(3));
        let err: Result<u8, SshError> = bounded("x".into(), Duration::from_secs(1), async {
            Err::<u8, _>(std::io::Error::other("boom"))
        })
        .await;
        assert!(matches!(err, Err(SshError::Agent(m)) if m.contains("boom")));
    }

    // ------------------------------------------------- FIDO2 / security key tests

    struct RecordingPrompter {
        events: std::sync::Mutex<Vec<String>>,
        passphrase_calls: std::sync::atomic::AtomicUsize,
    }

    impl RecordingPrompter {
        fn new() -> Self {
            Self {
                events: std::sync::Mutex::new(Vec::new()),
                passphrase_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn events(&self) -> Vec<String> {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl Prompter for RecordingPrompter {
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
            self.passphrase_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
            _: super::super::prompter::UnknownHost,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn confirm_changed_host_key(
            &self,
            _: super::super::prompter::ChangedHostKey,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn progress(&self, p: Progress) {
            let line = match p {
                Progress::SecurityKeyTouch {
                    key_type,
                    fingerprint,
                    comment,
                    ..
                } => format!("touch:{key_type}:{fingerprint}:{comment}"),
                Progress::SecurityKeyDone { .. } => "done".to_string(),
                Progress::SecurityKeyQueued { .. } => "queued".to_string(),
                _ => "other".to_string(),
            };
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(line);
        }
    }

    /// A connection that is never lost (its sender is gone, so no loss ever arrives).
    fn no_loss() -> tokio::sync::watch::Receiver<Option<SshError>> {
        tokio::sync::watch::channel(None).1
    }

    fn test_hop() -> Hop {
        Hop {
            host: "server.example".into(),
            port: 22,
            user: "alice".into(),
            index: 0,
            total: 1,
        }
    }

    fn ssh_put_string(buf: &mut Vec<u8>, bytes: &[u8]) {
        buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        buf.extend_from_slice(bytes);
    }

    fn encode_sk_ed25519_pubkey_blob(pub_bytes: &[u8; 32], app: &str) -> Vec<u8> {
        let mut blob = Vec::new();
        ssh_put_string(&mut blob, b"sk-ssh-ed25519@openssh.com");
        ssh_put_string(&mut blob, pub_bytes);
        ssh_put_string(&mut blob, app.as_bytes());
        blob
    }

    fn encode_ed25519_pubkey_blob(pub_bytes: &[u8; 32]) -> Vec<u8> {
        let mut blob = Vec::new();
        ssh_put_string(&mut blob, b"ssh-ed25519");
        ssh_put_string(&mut blob, pub_bytes);
        blob
    }

    async fn read_agent_frame(s: &mut tokio::io::DuplexStream) -> Option<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        let mut len_buf = [0u8; 4];
        if s.read_exact(&mut len_buf).await.is_err() {
            return None;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut body = vec![0u8; len];
        if s.read_exact(&mut body).await.is_err() {
            return None;
        }
        Some(body)
    }

    async fn write_agent_frame(s: &mut tokio::io::DuplexStream, body: &[u8]) {
        use tokio::io::AsyncWriteExt;
        let _ = s.write_all(&(body.len() as u32).to_be_bytes()).await;
        let _ = s.write_all(body).await;
        let _ = s.flush().await;
    }

    fn build_identities_answer(key_blob: &[u8], comment: &str) -> Vec<u8> {
        let mut body = vec![12u8]; // SSH_AGENT_IDENTITIES_ANSWER
        body.extend_from_slice(&1u32.to_be_bytes());
        ssh_put_string(&mut body, key_blob);
        ssh_put_string(&mut body, comment.as_bytes());
        body
    }

    fn build_sk_sign_response(sig_bytes: &[u8; 64], flags: u8, counter: u32) -> Vec<u8> {
        let mut inner = Vec::new();
        ssh_put_string(&mut inner, b"sk-ssh-ed25519@openssh.com");
        ssh_put_string(&mut inner, sig_bytes);
        inner.push(flags);
        inner.extend_from_slice(&counter.to_be_bytes());
        let mut body = vec![14u8]; // SSH_AGENT_SIGN_RESPONSE
        ssh_put_string(&mut body, &inner);
        body
    }

    fn build_ed25519_sign_response(sig_bytes: &[u8; 64]) -> Vec<u8> {
        let mut inner = Vec::new();
        ssh_put_string(&mut inner, b"ssh-ed25519");
        ssh_put_string(&mut inner, sig_bytes);
        let mut body = vec![14u8]; // SSH_AGENT_SIGN_RESPONSE
        ssh_put_string(&mut body, &inner);
        body
    }

    #[tokio::test]
    async fn notifying_signer_pauses_deadline_emits_touch_and_done_and_returns_u2f_sig() {
        use russh::Signer;

        let (client_stream, mut server_stream) = tokio::io::duplex(4096);
        let key_blob = encode_sk_ed25519_pubkey_blob(&[0x33; 32], "ssh:");
        let comment = "yubikey\x1b[31m\u{202E}work";
        let sig_bytes = [0xAB; 64];
        let flags = 0x01u8;
        let counter = 42u32;

        let server = tokio::spawn(async move {
            // 1. REQUEST_IDENTITIES (11)
            let req = read_agent_frame(&mut server_stream).await.expect("req ids");
            assert_eq!(req.first(), Some(&11));
            write_agent_frame(
                &mut server_stream,
                &build_identities_answer(&key_blob, comment),
            )
            .await;

            // 2. SIGN_REQUEST (13) — simulate physical touch taking longer than connect_timeout.
            let sign_req = read_agent_frame(&mut server_stream)
                .await
                .expect("sign req");
            assert_eq!(sign_req.first(), Some(&13));
            tokio::time::sleep(Duration::from_millis(220)).await;
            write_agent_frame(
                &mut server_stream,
                &build_sk_sign_response(&sig_bytes, flags, counter),
            )
            .await;
        });

        let mut agent: DynAgent = AgentClient::connect(client_stream).dynamic();
        let ids = agent.request_identities().await.expect("identities");
        assert_eq!(ids.len(), 1);
        let id = &ids[0];
        assert_eq!(id.public_key().algorithm(), Algorithm::SkEd25519);

        let prompter = RecordingPrompter::new();
        // Short connect timeout (80ms) must survive the 220ms touch wait via Deadline::asking.
        let deadline = Deadline::new(Duration::from_millis(80));
        let mut signer = NotifyingSigner {
            agent: &mut agent,
            deadline: deadline.clone(),
            prompter: &prompter,
            hop: test_hop(),
            comment: id.comment().to_string(),
            touch_timeout: Duration::from_secs(5),
            turn: &tokio::sync::Mutex::const_new(()),
            loss: no_loss(),
        };

        let to_sign = b"session-transcript".to_vec();
        let signed = deadline
            .run(
                "agent authentication",
                signer.auth_sign(id, None, to_sign.clone()),
            )
            .await
            .expect("deadline must pause while waiting for touch")
            .expect("valid PROTOCOL.u2f signature");

        server.await.expect("mock agent task");

        // Returned buffer starts with `to_sign` followed by the PROTOCOL.u2f signature envelope
        // ending with flags (0x01) + counter (42u32 BE).
        assert!(signed.starts_with(&to_sign));
        let tail = &signed[to_sign.len()..];
        assert!(
            tail.windows(b"sk-ssh-ed25519@openssh.com".len())
                .any(|w| w == b"sk-ssh-ed25519@openssh.com")
        );
        assert_eq!(tail[tail.len() - 5], flags);
        assert_eq!(&tail[tail.len() - 4..], &counter.to_be_bytes());

        // Event ordering: Touch -> Done, with control & bidi stripped from comment.
        let events = prompter.events();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events[0].starts_with("touch:sk-ssh-ed25519@openssh.com:SHA256:"));
        assert!(events[0].ends_with(":yubikey[31mwork"), "{events:?}");
        assert!(!events[0].chars().any(char::is_control));
        assert_eq!(events[1], "done");
    }

    #[tokio::test]
    async fn notifying_signer_does_not_emit_touch_for_non_sk_keys() {
        use russh::Signer;

        let (client_stream, mut server_stream) = tokio::io::duplex(4096);
        let key_blob = encode_ed25519_pubkey_blob(&[0x55; 32]);
        let sig_bytes = [0xCD; 64];

        let server = tokio::spawn(async move {
            let _ = read_agent_frame(&mut server_stream).await;
            write_agent_frame(
                &mut server_stream,
                &build_identities_answer(&key_blob, "regular@host"),
            )
            .await;
            let _ = read_agent_frame(&mut server_stream).await;
            write_agent_frame(&mut server_stream, &build_ed25519_sign_response(&sig_bytes)).await;
        });

        let mut agent: DynAgent = AgentClient::connect(client_stream).dynamic();
        let ids = agent.request_identities().await.expect("identities");
        let prompter = RecordingPrompter::new();
        let deadline = Deadline::new(Duration::from_secs(5));
        let mut signer = NotifyingSigner {
            agent: &mut agent,
            deadline: deadline.clone(),
            prompter: &prompter,
            hop: test_hop(),
            comment: ids[0].comment().to_string(),
            touch_timeout: Duration::from_secs(5),
            turn: &tokio::sync::Mutex::const_new(()),
            loss: no_loss(),
        };
        let _ = signer
            .auth_sign(&ids[0], None, b"data".to_vec())
            .await
            .expect("regular sign");
        server.await.expect("mock agent");
        assert!(prompter.events().is_empty(), "{:?}", prompter.events());
    }

    #[tokio::test(start_paused = true)]
    async fn notifying_signer_emits_done_on_timeout_and_on_cancellation() {
        use russh::Signer;

        // 1. Timeout path: agent never replies to SIGN_REQUEST.
        let (client_stream, mut server_stream) = tokio::io::duplex(4096);
        let key_blob = encode_sk_ed25519_pubkey_blob(&[0x77; 32], "ssh:");
        let _server = tokio::spawn(async move {
            let _ = read_agent_frame(&mut server_stream).await;
            write_agent_frame(
                &mut server_stream,
                &build_identities_answer(&key_blob, "slow-key"),
            )
            .await;
            let _ = read_agent_frame(&mut server_stream).await;
            std::future::pending::<()>().await;
        });

        let mut agent: DynAgent = AgentClient::connect(client_stream).dynamic();
        let ids = agent.request_identities().await.expect("identities");
        let prompter = RecordingPrompter::new();
        let deadline = Deadline::new(Duration::from_secs(5));
        let mut signer = NotifyingSigner {
            agent: &mut agent,
            deadline: deadline.clone(),
            prompter: &prompter,
            hop: test_hop(),
            comment: "slow-key".into(),
            touch_timeout: Duration::from_millis(60),
            turn: &tokio::sync::Mutex::const_new(()),
            loss: no_loss(),
        };
        let err = signer
            .auth_sign(&ids[0], None, b"data".to_vec())
            .await
            .expect_err("should time out");
        assert!(matches!(err, SignerError::TouchTimeout(_)), "{err:?}");
        let events = prompter.events();
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events[0].starts_with("touch:sk-ssh-ed25519@openssh.com:"));
        assert_eq!(events[1], "done");

        // 2. Cancellation path: future dropped mid-wait still runs TouchGuard::drop.
        let (client_stream2, mut server_stream2) = tokio::io::duplex(4096);
        let key_blob2 = encode_sk_ed25519_pubkey_blob(&[0x88; 32], "ssh:");
        let _server2 = tokio::spawn(async move {
            let _ = read_agent_frame(&mut server_stream2).await;
            write_agent_frame(
                &mut server_stream2,
                &build_identities_answer(&key_blob2, "cancel-key"),
            )
            .await;
            let _ = read_agent_frame(&mut server_stream2).await;
            std::future::pending::<()>().await;
        });
        let mut agent2: DynAgent = AgentClient::connect(client_stream2).dynamic();
        let ids2 = agent2.request_identities().await.expect("identities");
        let prompter2 = RecordingPrompter::new();
        let deadline2 = Deadline::new(Duration::from_secs(5));
        {
            let mut signer2 = NotifyingSigner {
                agent: &mut agent2,
                deadline: deadline2,
                prompter: &prompter2,
                hop: test_hop(),
                comment: "cancel-key".into(),
                touch_timeout: Duration::from_secs(60),
                turn: &tokio::sync::Mutex::const_new(()),
                loss: no_loss(),
            };
            let fut = signer2.auth_sign(&ids2[0], None, b"data".to_vec());
            let _ = tokio::time::timeout(Duration::from_millis(50), fut).await;
        }
        let events2 = prompter2.events();
        assert_eq!(events2.len(), 2, "{events2:?}");
        assert!(events2[0].starts_with("touch:sk-ssh-ed25519@openssh.com:"));
        assert_eq!(events2[1], "done");
    }

    /// A mock agent with one security key that answers its sign request `delay` after it arrives,
    /// recording when the request came in.
    fn slow_sk_agent(
        key_byte: u8,
        delay: Duration,
        asked_at: std::sync::Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
    ) -> tokio::io::DuplexStream {
        let (client_stream, mut server_stream) = tokio::io::duplex(4096);
        let key_blob = encode_sk_ed25519_pubkey_blob(&[key_byte; 32], "ssh:");
        tokio::spawn(async move {
            let _ = read_agent_frame(&mut server_stream).await;
            write_agent_frame(&mut server_stream, &build_identities_answer(&key_blob, "k")).await;
            if read_agent_frame(&mut server_stream).await.is_none() {
                return;
            }
            *asked_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(tokio::time::Instant::now());
            tokio::time::sleep(delay).await;
            write_agent_frame(
                &mut server_stream,
                &build_sk_sign_response(&[0xAB; 64], 1, 1),
            )
            .await;
            std::future::pending::<()>().await;
        });
        client_stream
    }

    /// Audit 2 L6: the agent signs one request at a time, so two panes asking for a touch at once
    /// must take turns: the second pane says only that it waits for another connection's touch, and
    /// its touch timeout does not start until the first touch is over (before, both asked at once
    /// and the second's 60 s ran while the key was busy with the first). A pane waiting for its turn
    /// can be cancelled and leaves the turn free. Paused time: the margins are exact, not wall clock.
    #[tokio::test(start_paused = true)]
    async fn security_key_touches_take_turns_and_the_second_clock_starts_at_its_turn() {
        use russh::Signer;
        use std::sync::{Arc, Mutex};

        // The process-wide turn in production; this test's own, so other tests do not wait on it.
        let turn = tokio::sync::Mutex::new(());
        let first_asked = Arc::new(Mutex::new(None));
        let second_asked = Arc::new(Mutex::new(None));
        // The first touch takes 300 ms; the second 100 ms once asked, with a 200 ms limit: it
        // succeeds only if its clock starts at its turn, not when it was requested.
        let mut agent1: DynAgent = AgentClient::connect(slow_sk_agent(
            0x11,
            Duration::from_millis(300),
            first_asked.clone(),
        ))
        .dynamic();
        let mut agent2: DynAgent = AgentClient::connect(slow_sk_agent(
            0x22,
            Duration::from_millis(100),
            second_asked.clone(),
        ))
        .dynamic();
        let ids1 = agent1.request_identities().await.expect("identities 1");
        let ids2 = agent2.request_identities().await.expect("identities 2");
        let fp1 = ids1[0]
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        let prompter = RecordingPrompter::new();
        let mut s1 = NotifyingSigner {
            agent: &mut agent1,
            deadline: Deadline::new(Duration::from_secs(5)),
            prompter: &prompter,
            hop: test_hop(),
            comment: "one".into(),
            touch_timeout: Duration::from_secs(5),
            turn: &turn,
            loss: no_loss(),
        };
        let mut s2 = NotifyingSigner {
            agent: &mut agent2,
            deadline: Deadline::new(Duration::from_secs(5)),
            prompter: &prompter,
            hop: test_hop(),
            comment: "two".into(),
            touch_timeout: Duration::from_millis(200),
            turn: &turn,
            loss: no_loss(),
        };
        let first = s1.auth_sign(&ids1[0], None, b"one".to_vec());
        let second = async {
            // Ask a moment after the first, so the first has the turn.
            tokio::time::sleep(Duration::from_millis(30)).await;
            s2.auth_sign(&ids2[0], None, b"two".to_vec()).await
        };
        let (r1, r2) = tokio::join!(first, second);
        r1.expect("first touch");
        r2.expect("the second's clock starts at its turn");
        let events = prompter.events();
        assert_eq!(events.len(), 5, "{events:?}");
        assert!(events[0].contains(&fp1), "{events:?}");
        assert_eq!(
            events[1], "queued",
            "the second says why it waits: {events:?}"
        );
        assert_eq!(events[2], "done", "one touch at a time: {events:?}");
        assert!(events[3].starts_with("touch:") && !events[3].contains(&fp1));
        assert_eq!(events[4], "done");
        let t1 = first_asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .expect("first asked");
        let t2 = second_asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .expect("second asked");
        assert!(
            t2 >= t1 + Duration::from_millis(300),
            "the second request reaches its agent only after the first touch"
        );

        // A pane waiting for its turn is cancelled (its future dropped): it said nothing, and the
        // turn is free for the next one.
        let holder_asked = Arc::new(Mutex::new(None));
        let mut agent3: DynAgent = AgentClient::connect(slow_sk_agent(
            0x33,
            Duration::from_millis(200),
            holder_asked,
        ))
        .dynamic();
        let mut agent4: DynAgent = AgentClient::connect(slow_sk_agent(
            0x44,
            Duration::from_millis(10),
            Arc::new(Mutex::new(None)),
        ))
        .dynamic();
        let ids3 = agent3.request_identities().await.expect("identities 3");
        let ids4 = agent4.request_identities().await.expect("identities 4");
        let holder_prompter = RecordingPrompter::new();
        let waiter_prompter = RecordingPrompter::new();
        let mut holder = NotifyingSigner {
            agent: &mut agent3,
            deadline: Deadline::new(Duration::from_secs(5)),
            prompter: &holder_prompter,
            hop: test_hop(),
            comment: "holder".into(),
            touch_timeout: Duration::from_secs(5),
            turn: &turn,
            loss: no_loss(),
        };
        let held = holder.auth_sign(&ids3[0], None, b"h".to_vec());
        let cancelled = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let mut waiter = NotifyingSigner {
                agent: &mut agent4,
                deadline: Deadline::new(Duration::from_secs(5)),
                prompter: &waiter_prompter,
                hop: test_hop(),
                comment: "waiter".into(),
                touch_timeout: Duration::from_secs(5),
                turn: &turn,
                loss: no_loss(),
            };
            tokio::time::timeout(
                Duration::from_millis(50),
                waiter.auth_sign(&ids4[0], None, b"w".to_vec()),
            )
            .await
            .is_err()
        };
        let (held, was_cancelled) = tokio::join!(held, cancelled);
        held.expect("holder touch");
        assert!(was_cancelled, "the waiter was still waiting for its turn");
        assert_eq!(
            waiter_prompter.events(),
            ["queued"],
            "a pane waiting for its turn says so and shows no touch request"
        );
        let mut next = NotifyingSigner {
            agent: &mut agent4,
            deadline: Deadline::new(Duration::from_secs(5)),
            prompter: &waiter_prompter,
            hop: test_hop(),
            comment: "next".into(),
            touch_timeout: Duration::from_secs(5),
            turn: &turn,
            loss: no_loss(),
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            next.auth_sign(&ids4[0], None, b"n".to_vec()),
        )
        .await
        .expect("the turn was released")
        .expect("next touch");
    }

    /// Audit 2 L6 review: a connection waiting for its turn can be closed by the server meanwhile
    /// (LoginGraceTime). It stops waiting at once with the loss, never shows a touch for the dead
    /// connection and never takes the turn; a connection already lost when its turn comes asks
    /// nothing either. Paused time.
    #[tokio::test(start_paused = true)]
    async fn a_queued_touch_gives_up_when_its_connection_is_lost() {
        use russh::Signer;
        use std::sync::{Arc, Mutex};

        let turn = tokio::sync::Mutex::new(());
        let mut holder_agent: DynAgent = AgentClient::connect(slow_sk_agent(
            0x55,
            Duration::from_millis(300),
            Arc::new(Mutex::new(None)),
        ))
        .dynamic();
        let waiter_asked = Arc::new(Mutex::new(None));
        let mut waiter_agent: DynAgent = AgentClient::connect(slow_sk_agent(
            0x66,
            Duration::from_millis(10),
            waiter_asked.clone(),
        ))
        .dynamic();
        let holder_ids = holder_agent.request_identities().await.expect("identities");
        let waiter_ids = waiter_agent.request_identities().await.expect("identities");
        let holder_prompter = RecordingPrompter::new();
        let waiter_prompter = RecordingPrompter::new();
        let (loss_tx, loss_rx) = tokio::sync::watch::channel(None);
        let mut holder = NotifyingSigner {
            agent: &mut holder_agent,
            deadline: Deadline::new(Duration::from_secs(5)),
            prompter: &holder_prompter,
            hop: test_hop(),
            comment: "holder".into(),
            touch_timeout: Duration::from_secs(5),
            turn: &turn,
            loss: no_loss(),
        };
        let mut waiter = NotifyingSigner {
            agent: &mut waiter_agent,
            deadline: Deadline::new(Duration::from_secs(5)),
            prompter: &waiter_prompter,
            hop: test_hop(),
            comment: "waiter".into(),
            touch_timeout: Duration::from_secs(5),
            turn: &turn,
            loss: loss_rx.clone(),
        };
        let start = tokio::time::Instant::now();
        let held = holder.auth_sign(&holder_ids[0], None, b"h".to_vec());
        let lost = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let r = waiter.auth_sign(&waiter_ids[0], None, b"w".to_vec()).await;
            (r, tokio::time::Instant::now())
        };
        let close = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = loss_tx.send(Some(SshError::ConnectionLost("server closed it".into())));
        };
        let (held, (lost, lost_at), ()) = tokio::join!(held, lost, close);
        held.expect("the holder's touch is not disturbed");
        assert!(
            matches!(lost, Err(SignerError::Lost(SshError::ConnectionLost(_)))),
            "{lost:?}"
        );
        let waited = lost_at - start;
        assert!(
            waited >= Duration::from_millis(100) && waited < Duration::from_millis(300),
            "it stops waiting when the connection is lost, not at its turn: {waited:?}"
        );
        drop(waiter);
        drop(holder);
        assert_eq!(
            waiter_prompter.events(),
            ["queued"],
            "no touch for a dead connection"
        );
        assert!(
            waiter_asked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "its agent was never asked to sign"
        );

        // Lost before its turn came round (the turn is free): no touch either.
        let gone_prompter = RecordingPrompter::new();
        let mut gone = NotifyingSigner {
            agent: &mut waiter_agent,
            deadline: Deadline::new(Duration::from_secs(5)),
            prompter: &gone_prompter,
            hop: test_hop(),
            comment: "gone".into(),
            touch_timeout: Duration::from_secs(5),
            turn: &turn,
            loss: loss_rx,
        };
        let r = gone.auth_sign(&waiter_ids[0], None, b"g".to_vec()).await;
        assert!(matches!(r, Err(SignerError::Lost(_))), "{r:?}");
        assert!(
            gone_prompter.events().is_empty(),
            "{:?}",
            gone_prompter.events()
        );
        assert!(turn.try_lock().is_ok(), "the turn is free");
    }

    #[test]
    fn identity_filter_extracts_publess_sk_private_keys() {
        use russh::keys::ssh_key::LineEnding;
        use russh::keys::ssh_key::private::{KeypairData, SkEd25519 as PrivateSkEd25519};
        use russh::keys::ssh_key::public::{Ed25519PublicKey, SkEd25519 as PublicSkEd25519};

        let dir = tempfile::tempdir().expect("tempdir");
        let pub_sk = PublicSkEd25519::new(Ed25519PublicKey([0x99; 32]), "ssh:");
        let priv_sk = PrivateSkEd25519::new(pub_sk, 0x01, vec![9, 8, 7]).expect("sk handle");
        let sk_key = PrivateKey::new(KeypairData::SkEd25519(priv_sk), "token@test").expect("key");
        let key_path = dir.path().join("id_ed25519_sk");
        std::fs::write(
            &key_path,
            sk_key.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("write");

        let mut ep = Endpoint::new("host.example", 22, "alice");
        ep.identities_only = true;
        ep.identity_files = vec![key_path];

        let filtered = identity_filter(&ep).expect("filter active");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].key_data(), sk_key.public_key().key_data());
        assert_eq!(filtered[0].algorithm(), Algorithm::SkEd25519);
    }

    #[tokio::test]
    async fn load_key_skips_security_key_files_without_passphrase_prompt() {
        use russh::keys::ssh_key::LineEnding;
        use russh::keys::ssh_key::private::{KeypairData, SkEd25519 as PrivateSkEd25519};
        use russh::keys::ssh_key::public::{Ed25519PublicKey, SkEd25519 as PublicSkEd25519};

        let dir = tempfile::tempdir().expect("tempdir");
        let pub_sk = PublicSkEd25519::new(Ed25519PublicKey([0xAA; 32]), "ssh:");
        let priv_sk = PrivateSkEd25519::new(pub_sk, 0x01, vec![1, 2, 3]).expect("sk handle");
        let sk_key = PrivateKey::new(KeypairData::SkEd25519(priv_sk), "token@test").expect("key");

        // Test both unencrypted and encrypted security-key handles.
        let unenc_path = dir.path().join("id_ed25519_sk");
        std::fs::write(
            &unenc_path,
            sk_key.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("write unenc");

        let mut rng = rand::rng();
        let enc_key = sk_key.encrypt(&mut rng, "my-pass").expect("encrypt");
        let enc_path = dir.path().join("id_ed25519_sk_enc");
        std::fs::write(
            &enc_path,
            enc_key.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("write enc");

        let ep = Endpoint::new("host.example", 22, "alice");
        let prompter = RecordingPrompter::new();
        let ctx = AuthCtx {
            ep: &ep,
            prompter: &prompter,
            net_timeout: Duration::from_secs(5),
            hop: test_hop(),
            legacy: false,
            loss: no_loss(),
            server_ended: Default::default(),
        };

        for p in [&unenc_path, &enc_path] {
            match load_key(&ctx, p).await.expect("load_key ok") {
                Loaded::Skip(msg) => {
                    assert!(
                        msg.contains("hardware security key (sk-ssh-ed25519@openssh.com) requires an SSH agent"),
                        "unexpected skip message: {msg}"
                    );
                    assert!(msg.contains("ssh-add"), "{msg}");
                    assert!(msg.contains("Pageant"), "{msg}");
                }
                Loaded::Key(_) => panic!("security key must not load for direct signing"),
            }
        }
        assert_eq!(
            prompter
                .passphrase_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "encrypted security key must not prompt for passphrase"
        );
    }

    // ------------------------------------------------- A-2 / A-3

    /// Answers every passphrase / password question with a fixed text and counts the questions.
    struct AnsweringPrompter {
        text: &'static str,
        passphrases: std::sync::atomic::AtomicUsize,
        passwords: std::sync::atomic::AtomicUsize,
        /// Stop answering after this many password questions (a loop guard for the test).
        password_limit: usize,
    }

    impl AnsweringPrompter {
        fn new(text: &'static str, password_limit: usize) -> Self {
            Self {
                text,
                passphrases: std::sync::atomic::AtomicUsize::new(0),
                passwords: std::sync::atomic::AtomicUsize::new(0),
                password_limit,
            }
        }
    }

    impl Prompter for AnsweringPrompter {
        fn password(
            &self,
            _: PasswordRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
            let n = self
                .passwords
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let answer = (n <= self.password_limit).then(|| Secret::new(self.text));
            Box::pin(async move { answer })
        }
        fn key_passphrase(
            &self,
            _: PassphraseRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
            self.passphrases
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let s = Secret::new(self.text);
            Box::pin(async move { Some(s) })
        }
        fn keyboard_interactive(
            &self,
            _: KbdIntRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Vec<Secret>>> {
            Box::pin(async { None })
        }
        fn confirm_unknown_host(
            &self,
            _: super::super::prompter::UnknownHost,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn confirm_changed_host_key(
            &self,
            _: super::super::prompter::ChangedHostKey,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
    }

    /// A server that wants a password or keyboard-interactive and answers every attempt with
    /// "partial success" (each method alone never completes the login).
    #[derive(Clone)]
    struct AlwaysPartial;

    impl russh::server::Server for AlwaysPartial {
        type Handler = AlwaysPartial;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl russh::server::Handler for AlwaysPartial {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(
                    &[MethodKind::Password, MethodKind::KeyboardInteractive][..],
                )),
                partial_success: false,
            })
        }

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(
                    &[MethodKind::Password, MethodKind::KeyboardInteractive][..],
                )),
                partial_success: true,
            })
        }

        async fn auth_keyboard_interactive<'a>(
            &'a mut self,
            _user: &str,
            _submethods: &str,
            _response: Option<russh::server::Response<'a>>,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(
                    &[MethodKind::Password, MethodKind::KeyboardInteractive][..],
                )),
                partial_success: true,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_always_answers_partial_success_does_not_prompt_forever() {
        use super::super::{ConnectOptions, SshConnection, StrictHostKeyChecking};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("key");
        let cfg = Arc::new(russh::server::Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::from_millis(1),
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let srv = tokio::spawn(async move {
            use russh::server::Server as _;
            let mut s = AlwaysPartial;
            if let Ok((stream, addr)) = listener.accept().await {
                let handler = s.new_client(Some(addr));
                let _ = russh::server::run_stream(cfg, stream, handler).await;
            }
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
        opts.target.auth = vec![AuthMethod::Password, AuthMethod::KeyboardInteractive];
        opts.target.identities_only = true;
        opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
        opts.known_hosts = Some(tmp.path().join("known_hosts"));
        opts.strict_host_key_checking = StrictHostKeyChecking::No;
        opts.connect_timeout_secs = 10;
        // The guard stops a loop that never ends: after 60 questions the prompter says "cancel".
        let prompter = Arc::new(AnsweringPrompter::new("pw", 60));
        let r = SshConnection::connect(&opts, prompter.clone()).await;
        let asked = prompter.passwords.load(std::sync::atomic::Ordering::SeqCst);
        match r {
            Err(SshError::AuthFailed { tried }) => {
                assert!(
                    tried.iter().any(|t| t.contains("partial")),
                    "the error says why: {tried:?}"
                );
            }
            Err(e) => panic!("expected AuthFailed, got {e} after {asked} password questions"),
            Ok(_) => panic!("a server that never accepts must not let the login succeed"),
        }
        assert!(asked <= 10, "{asked} password questions");
        srv.abort();
    }

    #[tokio::test]
    async fn a_key_that_fails_for_another_reason_than_the_passphrase_is_skipped_with_that_reason() {
        use russh::keys::ssh_key::LineEnding;
        let mut rng = rand::rng();
        let a = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("a");
        let b = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("b");
        let enc = a.encrypt(&mut rng, "right").expect("encrypt");
        // Put another key's public half into the (unencrypted) header: the passphrase
        // is right, the decrypted pair does not match the header.
        let mut bytes = enc.to_bytes().expect("bytes").to_vec();
        // (The binary form is edited, then written out again as PEM text.)
        let pa = a.public_key().key_data().ed25519().expect("ed").0;
        let pb = b.public_key().key_data().ed25519().expect("ed").0;
        let at = bytes
            .windows(32)
            .position(|w| w == pa)
            .expect("header holds the public key");
        bytes[at..at + 32].copy_from_slice(&pb);
        let odd = PrivateKey::from_bytes(&bytes).expect("still parses");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("id_odd");
        std::fs::write(
            &path,
            odd.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("write");

        let ep = Endpoint::new("host.example", 22, "alice");
        let prompter = AnsweringPrompter::new("right", 0);
        let ctx = AuthCtx {
            ep: &ep,
            prompter: &prompter,
            net_timeout: Duration::from_secs(5),
            hop: test_hop(),
            legacy: false,
            loss: no_loss(),
            server_ended: Default::default(),
        };
        match load_key(&ctx, &path).await.expect("load_key") {
            Loaded::Skip(msg) => assert!(
                !msg.contains("wrong passphrase"),
                "the real reason is shown: {msg}"
            ),
            Loaded::Key(_) => panic!("a mismatched key must not load"),
        }
        assert_eq!(
            prompter
                .passphrases
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a right passphrase is not asked for again"
        );
    }

    #[tokio::test]
    async fn a_wrong_passphrase_is_asked_again_and_then_reported_as_wrong() {
        let mut rng = rand::rng();
        let a = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("a");
        let enc = a.encrypt(&mut rng, "right").expect("encrypt");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("id_enc");
        std::fs::write(
            &path,
            enc.to_openssh(russh::keys::ssh_key::LineEnding::LF)
                .expect("pem")
                .as_bytes(),
        )
        .expect("write");
        let ep = Endpoint::new("host.example", 22, "alice");
        let prompter = AnsweringPrompter::new("wrong", 0);
        let ctx = AuthCtx {
            ep: &ep,
            prompter: &prompter,
            net_timeout: Duration::from_secs(5),
            hop: test_hop(),
            legacy: false,
            loss: no_loss(),
            server_ended: Default::default(),
        };
        match load_key(&ctx, &path).await.expect("load_key") {
            Loaded::Skip(msg) => assert!(msg.contains("wrong passphrase"), "{msg}"),
            Loaded::Key(_) => panic!("wrong passphrase must not load"),
        }
        assert_eq!(
            prompter
                .passphrases
                .load(std::sync::atomic::Ordering::SeqCst),
            MAX_PASSPHRASE_ATTEMPTS as usize
        );
    }

    // ------------------------------------------------- PuTTY .ppk key files

    async fn load_ppk(text: &str, answer: &'static str) -> (Result<Loaded, SshError>, usize) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("id.ppk");
        std::fs::write(&path, text).expect("write");
        let ep = Endpoint::new("host.example", 22, "alice");
        let prompter = AnsweringPrompter::new(answer, 0);
        let ctx = AuthCtx {
            ep: &ep,
            prompter: &prompter,
            net_timeout: Duration::from_secs(5),
            hop: test_hop(),
            legacy: false,
            loss: no_loss(),
            server_ended: Default::default(),
        };
        let r = load_key(&ctx, &path).await;
        let asked = prompter
            .passphrases
            .load(std::sync::atomic::Ordering::SeqCst);
        (r, asked)
    }

    fn loaded_key(r: Result<Loaded, SshError>) -> PrivateKey {
        match r.expect("load_key") {
            Loaded::Key(k) => *k,
            Loaded::Skip(why) => panic!("the key did not load: {why}"),
        }
    }

    #[tokio::test]
    async fn unencrypted_ppk_files_of_every_key_type_load_without_a_question() {
        use super::super::ppk_fixture as fx;
        use russh::keys::ssh_key::EcdsaCurve;
        let algs = [
            Algorithm::Ed25519,
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP384,
            },
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP521,
            },
        ];
        for alg in algs {
            for version in [2u8, 3] {
                let original = fx::random_key(alg.clone());
                let text = fx::encode_unencrypted(&original, version, "me@host");
                let (r, asked) = load_ppk(&text, "unused").await;
                let key = loaded_key(r);
                assert_eq!(asked, 0, "{alg:?} v{version}");
                assert_eq!(
                    key.public_key().key_data(),
                    original.public_key().key_data(),
                    "{alg:?} v{version}"
                );
                assert_eq!(
                    key.key_data(),
                    original.key_data(),
                    "{alg:?} v{version}: same private half"
                );
            }
        }
    }

    #[tokio::test]
    async fn published_unencrypted_ppk_files_load() {
        use super::super::ppk_fixture as fx;
        for text in [fx::ED25519_V3, fx::P256_V3, fx::RSA_V3, fx::RSA_V2] {
            let (r, asked) = load_ppk(text, "unused").await;
            let _ = loaded_key(r);
            assert_eq!(asked, 0);
        }
    }

    #[tokio::test]
    async fn published_encrypted_ppk_files_ask_for_the_passphrase_once_and_load() {
        use super::super::ppk_fixture as fx;
        // v3 (Argon2 + AES-256-CBC + HMAC-SHA-256) and v2 (SHA-1 + AES-256-CBC + HMAC-SHA-1).
        for text in [
            fx::ED25519_V3_ENC,
            fx::P256_V3_ENC,
            fx::RSA_V3_ENC,
            fx::RSA_V2_ENC,
        ] {
            let (r, asked) = load_ppk(text, fx::PASSPHRASE).await;
            let _ = loaded_key(r);
            assert_eq!(asked, 1);
        }
    }

    #[tokio::test]
    async fn a_wrong_ppk_passphrase_is_asked_again_and_then_reported_as_wrong() {
        use super::super::ppk_fixture as fx;
        for text in [fx::ED25519_V3_ENC, fx::RSA_V2_ENC] {
            let (r, asked) = load_ppk(text, "wrong").await;
            match r.expect("load_key") {
                Loaded::Skip(msg) => assert!(msg.contains("wrong passphrase"), "{msg}"),
                Loaded::Key(_) => panic!("wrong passphrase must not load"),
            }
            assert_eq!(asked, MAX_PASSPHRASE_ATTEMPTS as usize);
        }
    }

    #[tokio::test]
    async fn a_ppk_whose_mac_does_not_match_is_not_used() {
        use super::super::ppk_fixture as fx;
        for version in [2u8, 3] {
            let original = fx::random_key(Algorithm::Ed25519);
            let good = fx::encode_unencrypted(&original, version, "me@host");
            // The comment is covered by the MAC: a changed comment must be refused.
            let bad = good.replace("Comment: me@host", "Comment: me@evil");
            let (r, asked) = load_ppk(&bad, "unused").await;
            match r.expect("load_key") {
                Loaded::Skip(msg) => {
                    assert!(!msg.contains("wrong passphrase"), "{msg}");
                    assert!(msg.to_ascii_lowercase().contains("mac"), "{msg}");
                }
                Loaded::Key(_) => panic!("a file whose MAC is wrong must not load"),
            }
            assert_eq!(asked, 0);
        }
    }

    #[tokio::test]
    async fn a_ppk_that_fails_after_a_good_mac_is_damaged_not_a_wrong_passphrase() {
        use super::super::ppk_fixture as fx;
        use russh::keys::ssh_key::EcdsaCurve;
        let key = fx::random_key(Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP256,
        });
        // A private scalar of 40 bytes: the MAC is right (the encoder computes it over this),
        // the key inside is not a P-256 key.
        let mut blob = Vec::new();
        fx::mpint(&mut blob, &[0x7f; 40]);
        let text = fx::encode_unencrypted_with_private(&key, 3, "c", blob);
        let (r, asked) = load_ppk(&text, "unused").await;
        match r.expect("load_key") {
            Loaded::Skip(msg) => {
                assert!(msg.contains("damaged or not supported"), "{msg}");
                assert!(!msg.contains("wrong passphrase"), "{msg}");
            }
            Loaded::Key(_) => panic!("an invalid key must not load"),
        }
        assert_eq!(asked, 0);
        let crypto = russh::keys::Error::SshKey(russh::keys::ssh_key::Error::Crypto);
        assert!(
            is_wrong_passphrase(&crypto, false),
            "other formats keep this rule"
        );
        assert!(!is_wrong_ppk_passphrase(&crypto), "a .ppk does not");
    }

    #[tokio::test]
    async fn a_ppk_with_an_unsupported_cipher_is_refused_without_a_passphrase_question() {
        use super::super::ppk_fixture as fx;
        let text = fx::RSA_V3_ENC.replace("Encryption: aes256-cbc", "Encryption: aes128-ctr");
        let (r, asked) = load_ppk(&text, fx::PASSPHRASE).await;
        match r.expect("load_key") {
            Loaded::Skip(msg) => assert!(msg.contains("does not support"), "{msg}"),
            Loaded::Key(_) => panic!("must not load"),
        }
        assert_eq!(asked, 0);
    }

    #[tokio::test]
    async fn a_ppk_that_asks_for_an_excessive_argon2_cost_is_refused_before_any_work() {
        use super::super::ppk_fixture as fx;
        for (from, to) in [
            ("Argon2-Memory: 8192", "Argon2-Memory: 4194304"),
            ("Argon2-Passes: 34", "Argon2-Passes: 65"),
            ("Argon2-Parallelism: 1", "Argon2-Parallelism: 17"),
        ] {
            assert!(fx::ED25519_V3_ENC.contains(from), "{from}");
            let text = fx::ED25519_V3_ENC.replace(from, to);
            let (r, asked) = load_ppk(&text, fx::PASSPHRASE).await;
            match r.expect("load_key") {
                Loaded::Skip(msg) => assert!(msg.contains("too much to open safely"), "{msg}"),
                Loaded::Key(_) => panic!("must not load"),
            }
            assert_eq!(asked, 0, "{to}");
        }
        // The limits themselves are allowed (the published file is below them).
        let at_limit = fx::ED25519_V3_ENC.replace("Argon2-Passes: 34", "Argon2-Passes: 64");
        let h = super::super::key_info::parse_ppk_header(&at_limit).expect("header");
        assert_eq!(h.problem(), None);
    }

    #[tokio::test]
    async fn a_ppk_version_1_file_says_so() {
        let (r, asked) = load_ppk("PuTTY-User-Key-File-1: ssh-rsa\nEncryption: none\n", "x").await;
        match r.expect("load_key") {
            Loaded::Skip(msg) => assert!(msg.contains("old format"), "{msg}"),
            Loaded::Key(_) => panic!("must not load"),
        }
        assert_eq!(asked, 0);
    }

    #[tokio::test]
    async fn ppk_errors_never_show_key_bytes_or_the_passphrase() {
        use super::super::ppk_fixture as fx;
        let (r, _) = load_ppk(fx::ED25519_V3_ENC, "hunter2-passphrase").await;
        let Loaded::Skip(msg) = r.expect("load_key") else {
            panic!("wrong passphrase must not load");
        };
        assert!(!msg.contains("hunter2"), "{msg}");
        assert!(!msg.contains("AAAAC3NzaC1lZDI1NTE5"), "{msg}");
    }

    /// A legacy encrypted PEM (AES-128-CBC) with a wrong passphrase decrypts to garbage whose
    /// padding is, by chance (about 1 in 256), valid: then the failure is a DER error, not a
    /// padding error. That is still "wrong passphrase".
    #[tokio::test]
    async fn a_legacy_pem_whose_wrong_passphrase_gives_valid_padding_is_asked_again() {
        use base64::Engine as _;
        let pem_for = |n: u32| {
            let mut body = [0u8; 48]; // a multiple of 3: no base64 padding
            // The last blocks decide the padding, so the counter goes there.
            body[40..44].copy_from_slice(&n.to_be_bytes());
            body[16..20].copy_from_slice(&n.to_be_bytes());
            format!(
                "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,000102030405060708090a0b0c0d0e0f\n\n{}\n-----END RSA PRIVATE KEY-----\n",
                base64::engine::general_purpose::STANDARD.encode(body)
            )
        };
        // Deterministic search for a body that the wrong passphrase decrypts with valid padding.
        let n = (0u32..100_000)
            .find(|&n| {
                matches!(
                    russh::keys::decode_secret_key(&pem_for(n), Some("wrong")),
                    Err(e) if !matches!(e, russh::keys::Error::Unpad(_))
                )
            })
            .expect("some body gives valid padding");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("id_legacy");
        std::fs::write(&path, pem_for(n)).expect("write");
        let ep = Endpoint::new("host.example", 22, "alice");
        let prompter = AnsweringPrompter::new("wrong", 0);
        let ctx = AuthCtx {
            ep: &ep,
            prompter: &prompter,
            net_timeout: Duration::from_secs(5),
            hop: test_hop(),
            legacy: false,
            loss: no_loss(),
            server_ended: Default::default(),
        };
        match load_key(&ctx, &path).await.expect("load_key") {
            Loaded::Skip(msg) => assert!(msg.contains("wrong passphrase"), "{msg}"),
            Loaded::Key(_) => panic!("must not load"),
        }
        assert_eq!(
            prompter
                .passphrases
                .load(std::sync::atomic::Ordering::SeqCst),
            MAX_PASSPHRASE_ATTEMPTS as usize,
            "asked again, like for any wrong passphrase"
        );
    }

    #[test]
    fn only_decode_errors_of_a_legacy_pem_count_as_a_wrong_passphrase() {
        use russh::keys::Error as E;
        let unsupported = E::UnsupportedKeyType {
            key_type_string: "DSA".into(),
            key_type_raw: Vec::new(),
        };
        assert!(
            !is_wrong_passphrase(&unsupported, true),
            "an unsupported key type is not the passphrase's fault"
        );
        assert!(!is_wrong_passphrase(&E::CouldNotReadKey, false));
        assert!(!is_wrong_passphrase(
            &E::IO(std::io::Error::other("x")),
            true
        ));
        assert!(is_wrong_passphrase(&E::KeyIsCorrupt, true));
        assert!(!is_wrong_passphrase(&E::KeyIsCorrupt, false));
    }

    #[test]
    fn the_legacy_marker_counts_only_in_the_header_block() {
        let header = b"-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,00\n\nAAAA\n-----END RSA PRIVATE KEY-----\n";
        assert!(is_legacy_encrypted_pem(header));
        let crlf = b"-----BEGIN RSA PRIVATE KEY-----\r\nProc-Type: 4,ENCRYPTED\r\nDEK-Info: AES-128-CBC,00\r\n\r\nAAAA\r\n-----END RSA PRIVATE KEY-----\r\n";
        assert!(is_legacy_encrypted_pem(crlf));
        // The same text elsewhere (a comment line before the key, the body) is not the header.
        let elsewhere = b"# Proc-Type: 4,ENCRYPTED\n-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n";
        assert!(!is_legacy_encrypted_pem(elsewhere));
        let in_body = b"-----BEGIN RSA PRIVATE KEY-----\n\nProc-Type: 4,ENCRYPTED\n-----END RSA PRIVATE KEY-----\n";
        assert!(!is_legacy_encrypted_pem(in_body));
    }

    // ------------------------------------------------- A4-1: a link lost during login

    /// A server that offers only "publickey" and then drops the connection when the first key is
    /// offered (a link that dies in the middle of the login).
    #[derive(Clone)]
    struct DropsDuringKeyLogin;

    impl russh::server::Server for DropsDuringKeyLogin {
        type Handler = DropsDuringKeyLogin;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl russh::server::Handler for DropsDuringKeyLogin {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(&[MethodKind::PublicKey][..])),
                partial_success: false,
            })
        }

        async fn auth_publickey_offered(
            &mut self,
            _user: &str,
            _offer: russh::server::PublicKeyOffer<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            // Ending the handler with an error closes the socket, as a reset would.
            Err(russh::Error::Disconnect)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_that_dies_during_key_login_is_a_lost_connection_not_a_rejected_key() {
        use super::super::{ConnectOptions, SshConnection, StrictHostKeyChecking};
        use russh::keys::ssh_key::LineEnding;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("key");
        let cfg = Arc::new(russh::server::Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::from_millis(1),
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let srv = tokio::spawn(async move {
            use russh::server::Server as _;
            let mut s = DropsDuringKeyLogin;
            if let Ok((stream, addr)) = listener.accept().await {
                let handler = s.new_client(Some(addr));
                let _ = russh::server::run_stream(cfg, stream, handler).await;
            }
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let user_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("key");
        let key_path = tmp.path().join("id_test");
        std::fs::write(
            &key_path,
            user_key.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("write key");
        let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
        opts.target.auth = vec![AuthMethod::PublicKey];
        opts.target.identities_only = true;
        opts.target.identity_files = vec![key_path];
        opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
        opts.known_hosts = Some(tmp.path().join("known_hosts"));
        opts.strict_host_key_checking = StrictHostKeyChecking::No;
        opts.connect_timeout_secs = 10;
        let prompter = Arc::new(AnsweringPrompter::new("pw", 0));
        let r = SshConnection::connect(&opts, prompter).await;
        match r {
            Err(SshError::ConnectionLost(_)) => {}
            Err(e) => panic!("a dead link must be a lost connection, got: {e}"),
            Ok(_) => panic!("the server never accepts"),
        }
        srv.abort();
    }

    #[test]
    fn a_refusal_on_a_closed_transport_is_a_lost_connection() {
        let refused = || {
            Err(SshError::AuthFailed {
                tried: vec!["publickey".into()],
            })
        };
        let end = |transport_closed, loss, server_ended, secret_sent| LoginEnd {
            transport_closed,
            loss,
            server_ended,
            secret_sent,
        };
        // The transport is still up: a real refusal stays one.
        assert!(matches!(
            refusal_or_lost(refused(), end(false, None, false, false)),
            Err(SshError::AuthFailed { .. })
        ));
        // The handle is closed and nothing was said: lost.
        assert!(matches!(
            refusal_or_lost(refused(), end(true, None, false, false)),
            Err(SshError::ConnectionLost(_))
        ));
        // The loss signal carries the reason: it is kept.
        let why = SshError::ConnectionLost("connection reset by peer".into());
        match refusal_or_lost(refused(), end(false, Some(why.clone()), false, false)) {
            Err(SshError::ConnectionLost(m)) => assert_eq!(m, "connection reset by peer"),
            other => panic!("{other:?}"),
        }
        // The server ended the connection with a disconnect message (too many tries): a refusal,
        // whatever the transport did afterwards.
        assert!(matches!(
            refusal_or_lost(refused(), end(true, Some(why.clone()), true, false)),
            Err(SshError::AuthFailed { .. })
        ));
        // A password or answer was sent and the link then ended: a refusal, never retried.
        assert!(matches!(
            refusal_or_lost(refused(), end(true, Some(why.clone()), false, true)),
            Err(SshError::AuthFailed { .. })
        ));
        // Other errors and success are never rewritten.
        assert!(matches!(
            refusal_or_lost(Err(SshError::Cancelled), end(true, None, false, false)),
            Err(SshError::Cancelled)
        ));
        assert!(refusal_or_lost(Ok(()), end(true, None, false, false)).is_ok());
    }

    /// Offers publickey and password and rejects everything; the server config caps the tries, so
    /// it answers the third request with a disconnect message ("Too many authentication
    /// attempts"), as a real server does after a wrong password.
    #[derive(Clone)]
    struct RejectsThenHangsUp;

    impl russh::server::Server for RejectsThenHangsUp {
        type Handler = RejectsThenHangsUp;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl russh::server::Handler for RejectsThenHangsUp {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(
                    &[MethodKind::PublicKey, MethodKind::Password][..],
                )),
                partial_success: false,
            })
        }

        async fn auth_publickey_offered(
            &mut self,
            _user: &str,
            _offer: russh::server::PublicKeyOffer<'_>,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(&[MethodKind::Password][..])),
                partial_success: false,
            })
        }

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(&[MethodKind::Password][..])),
                partial_success: false,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_the_server_ended_with_too_many_tries_stays_a_refusal() {
        use super::super::{ConnectOptions, SshConnection, StrictHostKeyChecking};
        use russh::keys::ssh_key::LineEnding;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("key");
        let cfg = Arc::new(russh::server::Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::from_millis(1),
            auth_rejection_time_initial: Some(Duration::ZERO),
            max_auth_attempts: 2,
            ..Default::default()
        });
        let srv = tokio::spawn(async move {
            use russh::server::Server as _;
            let mut s = RejectsThenHangsUp;
            if let Ok((stream, addr)) = listener.accept().await {
                let handler = s.new_client(Some(addr));
                let _ = russh::server::run_stream(cfg, stream, handler).await;
            }
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("key");
        let key_path = tmp.path().join("id_test");
        std::fs::write(
            &key_path,
            user_key.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("write key");
        let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
        opts.target.auth = vec![AuthMethod::PublicKey, AuthMethod::Password];
        opts.target.identities_only = true;
        opts.target.identity_files = vec![key_path];
        opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
        opts.known_hosts = Some(tmp.path().join("known_hosts"));
        opts.strict_host_key_checking = StrictHostKeyChecking::No;
        opts.connect_timeout_secs = 10;
        let prompter = Arc::new(AnsweringPrompter::new("wrong", 1));
        let r = SshConnection::connect(&opts, prompter).await;
        match r {
            Err(SshError::AuthFailed { .. }) => {}
            Err(e) => panic!("a refused login must stay a refusal, got: {e}"),
            Ok(_) => panic!("the server never accepts"),
        }
        srv.abort();
    }
    // ------------------------------------------------- B3-5: the question after a refused answer

    /// Offers keyboard-interactive (one prompt) and password; refuses every answer.
    #[derive(Clone)]
    struct RefusesTypedAnswers;

    impl russh::server::Server for RefusesTypedAnswers {
        type Handler = RefusesTypedAnswers;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    fn kbd_and_password() -> Option<russh::MethodSet> {
        Some(russh::MethodSet::from(
            &[MethodKind::Password, MethodKind::KeyboardInteractive][..],
        ))
    }

    impl russh::server::Handler for RefusesTypedAnswers {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: kbd_and_password(),
                partial_success: false,
            })
        }

        async fn auth_keyboard_interactive<'a>(
            &'a mut self,
            _user: &str,
            _submethods: &str,
            response: Option<russh::server::Response<'a>>,
        ) -> Result<russh::server::Auth, Self::Error> {
            if response.is_none() {
                return Ok(russh::server::Auth::Partial {
                    name: "".into(),
                    instructions: "".into(),
                    prompts: vec![("Password: ".into(), false)].into(),
                });
            }
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: kbd_and_password(),
                partial_success: false,
            })
        }

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: kbd_and_password(),
                partial_success: false,
            })
        }
    }

    /// Answers the keyboard-interactive question, records the password questions, then cancels.
    struct RecordsPasswordQuestions {
        asked: std::sync::Mutex<Vec<(u32, Option<String>)>>,
    }

    impl Prompter for RecordsPasswordQuestions {
        fn password(
            &self,
            req: PasswordRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
            self.asked
                .lock()
                .unwrap()
                .push((req.attempt, req.refused_before.clone()));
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
            Box::pin(async { Some(vec![Secret::new("wrong")]) })
        }
        fn confirm_unknown_host(
            &self,
            _: super::super::prompter::UnknownHost,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn confirm_changed_host_key(
            &self,
            _: super::super::prompter::ChangedHostKey,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_password_question_after_a_refused_keyboard_answer_says_so() {
        use super::super::{ConnectOptions, SshConnection, StrictHostKeyChecking};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("key");
        let cfg = Arc::new(russh::server::Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::from_millis(1),
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let srv = tokio::spawn(async move {
            use russh::server::Server as _;
            let mut s = RefusesTypedAnswers;
            if let Ok((stream, addr)) = listener.accept().await {
                let handler = s.new_client(Some(addr));
                let _ = russh::server::run_stream(cfg, stream, handler).await;
            }
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
        opts.target.auth = vec![AuthMethod::KeyboardInteractive, AuthMethod::Password];
        opts.target.identities_only = true;
        opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
        opts.known_hosts = Some(tmp.path().join("known_hosts"));
        opts.strict_host_key_checking = StrictHostKeyChecking::No;
        opts.connect_timeout_secs = 10;
        let prompter = Arc::new(RecordsPasswordQuestions {
            asked: std::sync::Mutex::new(Vec::new()),
        });
        let r = SshConnection::connect(&opts, prompter.clone()).await;
        assert!(matches!(r, Err(SshError::Cancelled)), "{:?}", r.err());
        let asked = prompter.asked.lock().unwrap().clone();
        assert_eq!(
            asked,
            vec![(1, Some("Password:".to_string()))],
            "the first password question follows the refused keyboard-interactive answer"
        );
        srv.abort();
    }

    /// Answers the first password question at once and the next ones late, so the server's socket
    /// is already gone when the second password is sent.
    struct SlowSecondPassword(std::sync::atomic::AtomicUsize);

    impl Prompter for SlowSecondPassword {
        fn password(
            &self,
            _: PasswordRequest,
        ) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if n == 0 {
                    return Some(Secret::new("wrong"));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                (n < 3).then(|| Secret::new("wrong"))
            })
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
            _: super::super::prompter::UnknownHost,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn confirm_changed_host_key(
            &self,
            _: super::super::prompter::ChangedHostKey,
        ) -> futures_util::future::BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
    }

    /// Rejects every password, telling the test when the first one came in.
    #[derive(Clone)]
    struct RejectsPasswordThenDrops(Arc<tokio::sync::Notify>);

    impl russh::server::Server for RejectsPasswordThenDrops {
        type Handler = RejectsPasswordThenDrops;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl russh::server::Handler for RejectsPasswordThenDrops {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(&[MethodKind::Password][..])),
                partial_success: false,
            })
        }

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            self.0.notify_one();
            Ok(russh::server::Auth::Reject {
                proceed_with_methods: Some(russh::MethodSet::from(&[MethodKind::Password][..])),
                partial_success: false,
            })
        }
    }

    /// A server that refuses a password and then closes the socket with no disconnect message (a
    /// ban list does that) must read as a refusal: a lost connection would be retried by
    /// auto-reconnect with the same wrong password.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_password_refused_and_then_a_dropped_socket_is_a_refusal_not_a_lost_connection() {
        use super::super::{ConnectOptions, SshConnection, StrictHostKeyChecking};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("key");
        let cfg = Arc::new(russh::server::Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::from_millis(1),
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let seen = Arc::new(tokio::sync::Notify::new());
        let seen_srv = seen.clone();
        let srv = tokio::spawn(async move {
            use russh::server::Server as _;
            let mut s = RejectsPasswordThenDrops(seen_srv.clone());
            if let Ok((stream, addr)) = listener.accept().await {
                let handler = s.new_client(Some(addr));
                let session = tokio::spawn(russh::server::run_stream(cfg, stream, handler));
                seen_srv.notified().await;
                // Long enough for the failure reply to go out, then the socket just closes.
                tokio::time::sleep(Duration::from_millis(50)).await;
                session.abort();
            }
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
        opts.target.auth = vec![AuthMethod::Password];
        opts.target.identities_only = true;
        opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
        opts.known_hosts = Some(tmp.path().join("known_hosts"));
        opts.strict_host_key_checking = StrictHostKeyChecking::No;
        opts.connect_timeout_secs = 10;
        let prompter = Arc::new(SlowSecondPassword(std::sync::atomic::AtomicUsize::new(0)));
        let r = SshConnection::connect(&opts, prompter).await;
        match r {
            Err(SshError::AuthFailed { .. }) => {}
            Err(e) => panic!("a refused password must stay a refusal, got: {e}"),
            Ok(_) => panic!("the server never accepts"),
        }
        srv.abort();
    }
}

/// A prompter with nobody behind it: what it cannot answer rules out only what needed it.
#[cfg(test)]
mod non_interactive_tests;
