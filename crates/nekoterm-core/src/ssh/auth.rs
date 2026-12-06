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

pub(crate) struct AuthCtx<'a> {
    pub ep: &'a Endpoint,
    pub prompter: &'a dyn Prompter,
    pub net_timeout: Duration,
    /// Which hop is being authenticated (named in every prompt).
    pub hop: Hop,
    /// Legacy mode: SHA-1 RSA signatures (`ssh-rsa`) may be used.
    pub legacy: bool,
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
}

enum Step {
    Success,
    Failed,
}

impl State {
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
    let user = ctx.ep.user.clone();
    let mut st = State {
        remaining: Vec::new(),
        tried: Vec::new(),
        key_attempts: 0,
    };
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
    loop {
        let mut progressed = false;
        for &m in &ctx.ep.auth {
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
                AuthMethod::Agent => try_agent(handle, ctx, &mut st).await?,
                AuthMethod::PublicKey => try_keys(handle, ctx, &mut st).await?,
                AuthMethod::KeyboardInteractive => try_kbd(handle, ctx, &mut st).await?,
                AuthMethod::Password => try_password(handle, ctx, &mut st).await?,
            };
            match outcome {
                Outcome::Success => return Ok(()),
                Outcome::Nothing => {}
                Outcome::Failed { partial } => {
                    st.tried.push(method_name(m).to_string());
                    if partial {
                        // The server moved to the next stage: earlier methods may be needed again.
                        attempted.clear();
                        attempted.insert(m);
                    }
                }
            }
        }
        if !progressed {
            break;
        }
    }
    st.tried.dedup();
    Err(SshError::AuthFailed { tried: st.tried })
}

enum Outcome {
    Success,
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

fn identity_filter(ep: &Endpoint) -> Option<Vec<PublicKey>> {
    if !ep.identities_only {
        return None;
    }
    let mut v = Vec::new();
    for p in &ep.identity_files {
        let expanded = match p.to_str() {
            Some(s) => super::util::expand_tilde(s),
            None => p.clone(),
        };
        if let Ok(k) = russh::keys::load_public_key(&expanded) {
            v.push(k);
            continue;
        }
        let mut pubp = expanded.into_os_string();
        pubp.push(".pub");
        if let Ok(k) = russh::keys::load_public_key(PathBuf::from(pubp)) {
            v.push(k);
        }
    }
    Some(v)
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
    let filter = identity_filter(ctx.ep);
    let user = ctx.ep.user.clone();
    let mut tried_any = false;
    let mut partial_any = false;
    for id in ids {
        if st.key_attempts >= MAX_KEY_ATTEMPTS || !st.offers(MethodKind::PublicKey) {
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
            let res = match id.clone() {
                AgentIdentity::PublicKey { key, .. } => {
                    net(
                        ctx,
                        "agent authentication",
                        handle.authenticate_publickey_with(user.clone(), key, hash, &mut agent),
                    )
                    .await?
                }
                AgentIdentity::Certificate { certificate, .. } => {
                    net(
                        ctx,
                        "agent authentication",
                        handle.authenticate_certificate_with(
                            user.clone(),
                            certificate,
                            hash,
                            &mut agent,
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
                Err(e) => {
                    // The agent refused to sign: record why and try the next identity.
                    st.tried.push(agent_failed_to_sign(&pk, &e));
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
async fn load_key(ctx: &AuthCtx<'_>, path: &Path) -> Result<Loaded, SshError> {
    let p = path.to_path_buf();
    let first = tokio::task::spawn_blocking(move || russh::keys::load_secret_key(&p, None))
        .await
        .map_err(|e| SshError::Io(e.to_string()))?;
    match first {
        Ok(k) => return Ok(Loaded::Key(Box::new(k))),
        Err(russh::keys::Error::KeyIsEncrypted) => {}
        Err(russh::keys::Error::IO(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Loaded::Skip("not found".into()));
        }
        Err(e) => return Ok(Loaded::Skip(e.to_string())),
    }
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
            return Err(SshError::Cancelled);
        };
        let p = path.to_path_buf();
        let r = tokio::task::spawn_blocking(move || {
            russh::keys::load_secret_key(&p, Some(pass.expose()))
        })
        .await
        .map_err(|e| SshError::Io(e.to_string()))?;
        if let Ok(k) = r {
            return Ok(Loaded::Key(Box::new(k)));
        }
    }
    Ok(Loaded::Skip("wrong passphrase".into()))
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
    for _ in 0..MAX_KBD_ROUNDS {
        match resp {
            KeyboardInteractiveAuthResponse::Success => return Ok(Outcome::Success),
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success,
            } => {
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
                    let Some(a) = ctx.prompter.keyboard_interactive(req).await else {
                        return Err(SshError::Cancelled);
                    };
                    if a.len() != n {
                        return Err(SshError::Protocol(
                            "prompter returned the wrong number of answers".into(),
                        ));
                    }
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
            })
            .await
        else {
            return Err(SshError::Cancelled);
        };
        // Hand the text itself to the protocol layer instead of making another copy.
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
}
