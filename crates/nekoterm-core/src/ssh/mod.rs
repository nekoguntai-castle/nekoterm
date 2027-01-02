//! SSH client sessions for NekoTerm, built on `russh`. UI independent: every
//! question for the user goes through the [`Prompter`] trait.
//!
//! ```ignore
//! let opts = ConnectOptions::new("host", 22, "me");
//! let conn = SshConnection::connect(&opts, prompter).await?;
//! let (shell, mut events) = conn.open_shell(&conn.shell_defaults()).await?;
//! shell.try_write("ls\r".into());
//! while let Some(ev) = events.recv().await { /* Data / End(why) */ }
//! ```
//!
//! All connections run on one shared tokio runtime ([`runtime`]), so callers
//! without their own runtime can `runtime::spawn` and talk over channels.

pub mod agent_forward;
pub mod algorithms;
mod auth;
mod channel;
pub mod config;
mod connection;
mod error;
pub mod exec;
mod flow;
mod forward;
mod handler;
pub mod key_info;
pub mod key_list;
pub mod keygen;
pub mod known_hosts;
pub mod metrics;
pub mod multi_exec;
mod names;
mod options;
pub mod pool;
#[cfg(test)]
mod ppk_fixture;
pub(crate) mod prompter;
pub mod runtime;
mod session_trust;
pub mod sftp;
mod shell;
mod transport;
mod util;
pub mod x11;

pub use agent_forward::{
    AgentForwardEvent, AgentForwardState, AgentForwardStatus, MAX_AGENT_CHANNELS,
};
pub use channel::SessionChannel;
pub use config::{
    CachedConfig, HostSummary, ResolvedHost, SshConfig, parse_target, parse_target_checked,
};
pub use connection::{PaneHold, PaneHolders, SshConnection};
pub use error::SshError;
pub use exec::{
    DEFAULT_EXEC_MAX_BYTES, DEFAULT_EXEC_TIMEOUT, ExecOptions, ExecOutput, MAX_EXEC_MAX_BYTES,
    MAX_EXEC_TIMEOUT, SecretExecOutput,
};
pub use flow::ChannelIo;
pub use forward::{
    ForwardId, ForwardInfo, ForwardState, MAX_FORWARD_CONNECTIONS, MAX_SERVER_OPENED_CHANNELS,
};
pub use key_info::{
    KeyFileInfo, KeyInspectError, MAX_KEY_INSPECT_BYTES, PpkHeader, extract_public_key_from_path,
    inspect_key_file, is_security_key_algorithm,
};
pub use multi_exec::{
    DEFAULT_CONCURRENCY, DEFAULT_MAX_BYTES_PER_HOST, DEFAULT_TIMEOUT, HostClock, HostClockHold,
    HostExecOutcome, HostExecProgress, HostExecStatus, HostStage, MAX_BYTES_PER_HOST,
    MAX_COMMAND_BYTES, MAX_CONCURRENCY, MAX_TARGETS_PER_RUN, MAX_TIMEOUT, MIN_CONCURRENCY,
    MultiExecCancel, MultiExecError, MultiExecLease, MultiExecOptions, MultiExecTarget,
    run_multi_exec, validate_command,
};
pub use names::{valid_host, valid_user};
pub use options::{
    AuthMethod, ConnectOptions, Endpoint, ForwardSpec, Proxy, StrictHostKeyChecking,
    default_auth_order,
};
pub use pool::{
    AcquireStatus, AcquiredSsh, AuthFingerprint, AuthMaterial, LeasedForward, SharedSshLease,
    SharedSshObserver, SshConnectionPool, SshShareKey,
};
pub use prompter::{
    ChangedHostKey, DenyPrompter, Hop, KbdIntRequest, KbdPrompt, PassphraseRequest,
    PasswordRequest, Progress, Prompter, ProxyPasswordRequest, Secret, UnknownHost, Untrusted,
    UserRequest, user_answer,
};
pub use session_trust::{SessionBasis, SessionHostKeys};
pub use shell::{
    EnvNotAccepted, ShellEnd, ShellEvent, ShellOptions, ShellSession, env_refused_text,
};
pub use transport::{AsyncStream, BoxStream};
pub use x11::{MAX_X11_CHANNELS, X11_SETUP_TIMEOUT, X11Event, X11Refusal, X11State, X11Status};
