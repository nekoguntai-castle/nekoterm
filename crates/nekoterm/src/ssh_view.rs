//! An SSH tab: connection progress, in-window prompts (password, passphrase,
//! keyboard-interactive, host key confirmation), the terminal once connected,
//! and the "press Enter to reconnect" state after the connection ends.
//!
//! Typed answers live in the shared [`TextField`] widget (masked for secrets, zeroised
//! when taken); nothing secret is logged or written to disk. Saved passwords from a
//! bookmark are supplied by the [`SavedSecretsPrompter`] so only missing answers are asked.

use crate::banner::{Click, DownBanner, EditForm};
use crate::conn_mode::{ConnMode, ModeInputs};
use crate::connect::{
    SavedSecrets, SavedSecretsPrompter, SharedCapture, TypedCapture, forward_failures,
};
use crate::disconnect::{self, Action, FormKind, KeyOutcome, Mods, Reason, Transport};
use crate::ext_connect::{Attempt, CancelOnDrop, ExtEvent, ExtRefs, Use};
use crate::files::{FilesEvent, FilesView};
use crate::host_question::{self, Verdict, YesNoKeys, host_key_question};
use crate::pane_question::{Kind, PROMPT_FRAME, Question, QuestionId, Row, Shape};
use crate::session::SessionEnd;
use crate::session_down::{BannerWindowKey, EditAction, StartKind};
use crate::ssh_session;
use crate::theme::Theme;
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CARD, R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{FloatFrame, badge, checkbox};
use crate::view::{
    DropTargetKind, TermSettings, TerminalView, Typed, ViewEvent, estimate_grid_for,
};
use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use futures::future::BoxFuture;
use gpui::AppContext as _;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, Task, Window, div, px,
};
use nekoterm_core::resilient::LinkPhase;
use nekoterm_core::ssh::sftp::{SftpClient, SftpOptions};
use nekoterm_core::ssh::{
    AcquireStatus, AuthMaterial, ChangedHostKey, ConnectOptions, KbdIntRequest, PassphraseRequest,
    PasswordRequest, Progress, Prompter, Secret, SharedSshLease, SharedSshObserver, ShellOptions,
    SshConfig, SshConnection, SshConnectionPool, SshError, SshShareKey, UnknownHost, UserRequest,
    parse_target, runtime, user_answer,
};
use nekoterm_store::Destination;
use nekoterm_store::lease::Leased;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub use nekoterm_ipc::SshArgs;

/// Why a target with a password in it is refused (the text never repeats the password).
pub const PASSWORD_IN_TARGET: &str = "A password cannot be part of the address: it would show up in the window title, the tab and the log, and be sent as the user name. Type user@host; NekoTerm asks for the password securely when the server needs it.";

/// Does the user part of a target (`user[:pass]@host`) or an explicit user name carry a password?
/// SSH user names never contain `:`, so one that does is a `user:password@host` mistake.
pub fn user_has_password(user: &str) -> bool {
    user.contains(':')
}

/// The text a refused target is shown as when the user is asked to correct it: the same target
/// without the `:password` part, so a typed password is not echoed back into the bar.
pub fn strip_target_password(target: &str) -> String {
    let t = target.trim();
    match t.rsplit_once('@') {
        Some((userinfo, host)) => match userinfo.split_once(':') {
            Some((user, _)) => format!("{user}@{host}"),
            None => t.to_string(),
        },
        None => t.to_string(),
    }
}

/// Resolve the target with an empty ssh_config into connection options, and a label for the
/// tab. Test-only and hermetic: neither `~/.ssh/config` nor `NEKOTERM_SSH_CONFIG` is read (a
/// test that needs a config passes it to [`resolve_in`]).
#[cfg(test)]
pub fn resolve(args: &SshArgs) -> Result<(ConnectOptions, String), String> {
    resolve_in(args, || {
        Ok(Arc::new(SshConfig::parse(
            "",
            std::path::Path::new("config"),
            std::path::Path::new("."),
        )))
    })
}

/// [`resolve`] with the config supplied by `load` (called after the target is checked).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn resolve_in(
    args: &SshArgs,
    load: impl FnOnce() -> Result<Arc<SshConfig>, String>,
) -> Result<(ConnectOptions, String), String> {
    resolve_in_with(args, None, load)
}

/// [`resolve`] with optional global UI defaults (`ui.ssh_*`) and `ssh_config` supplied by `load`.
pub(crate) fn resolve_in_with(
    args: &SshArgs,
    settings: Option<&nekoterm_store::settings::AppSettings>,
    load: impl FnOnce() -> Result<Arc<SshConfig>, String>,
) -> Result<(ConnectOptions, String), String> {
    let (u, host, p) = parse_target(args.target.trim());
    if host.is_empty() {
        return Err("no host given".into());
    }
    if u.as_deref().is_some_and(user_has_password)
        || args.user.as_deref().is_some_and(user_has_password)
    {
        return Err(PASSWORD_IN_TARGET.into());
    }
    let user = args.user.clone().or(u);
    let port = args.port.or(p);
    let cfg = load()?;
    let r = cfg
        .resolve(&host, user.as_deref(), port)
        .map_err(|e| e.to_string())?;
    let user_known = r.user_known;
    let keepalive_explicit = r.keepalive_explicit;
    let connect_timeout_explicit = r.connect_timeout_explicit;
    let mut opts = r.options;
    if let Some(s) = settings {
        crate::connect::mapping::apply_global_ssh_defaults(
            &mut opts,
            keepalive_explicit,
            connect_timeout_explicit,
            crate::connect::mapping::ssh_keepalive_secs(s),
            crate::connect::mapping::ssh_connect_timeout_secs(s),
        );
    }
    // Nobody said who to log in as (no `user@`, no User field, no `User` in ssh_config): the tab asks,
    // after the host key and before any login. `target.user` stays the local account name, the hint.
    opts.target.ask_user = !user_known;
    // Quick connect has no X11 or agent forwarding option in this version: off whatever ssh_config
    // says (`Host * / ForwardX11 yes`, `ForwardAgent yes`). A bookmark can ask for them (`crate::x11`, `crate::agent_fwd`).
    crate::connect::mapping::force_x11_off(&mut opts);
    crate::connect::mapping::force_agent_forward_off(&mut opts);
    if !args.identity_files.is_empty() {
        opts.target.identity_files = args.identity_files.clone();
    }
    // Until the user name is typed the label is the host alone: the local account name is only the
    // question's hint, never shown as if it were who logs in (rc.5 on-screen check).
    let label = if opts.target.ask_user {
        host
    } else {
        format!("{}@{}", opts.target.user, host)
    };
    Ok((opts, label))
}

/// The address `nekoterm ssh ...` names, as quick-connect text (`user@host:port`; `-l` and `-p` win over
/// the target's own). The keys of `-i` are not part of it.
pub fn address_of_args(args: &SshArgs) -> Option<String> {
    let (u, host, p) = parse_target(args.target.trim());
    crate::quick_form::compose(&crate::quick_form::Fields {
        protocol: crate::quick_form::Protocol::Ssh,
        host,
        port: args.port.or(p).map(|p| p.to_string()).unwrap_or_default(),
        user: args.user.clone().or(u).unwrap_or_default(),
        ..Default::default()
    })
    .ok()
}

/// Everything an SSH tab needs to connect (again): options, what to type after login, and
/// the bookmark it belongs to. **No secrets**: saved passwords and passphrases are handed to
/// one connection attempt ([`SshView::restart`]) and dropped (zeroised) when it ends, so
/// locking the vault leaves nothing behind in an open tab. A reconnect of a bookmark tab
/// goes back through the root, which loads the secrets again (asking for an unlock if needed).
#[derive(Clone)]
pub struct SshStart {
    pub opts: ConnectOptions,
    pub label: String,
    /// Typed into the shell after login (start directory, startup command).
    pub post_login: Option<String>,
    pub bookmark_id: Option<String>,
    /// Where the bookmark pointed when this attempt was planned (host, port, user of its
    /// session). A password typed for this login is offered for exactly this destination.
    pub destination: Option<Destination>,
    /// Lines shown in the tab (fields that cannot be honoured yet, secret problems).
    pub notices: Vec<String>,
    /// X11 forwarding this connection asks for (before display and host are looked at).
    pub x11: crate::x11::Plan,
    /// SSH agent forwarding this connection asks for (before endpoint and host are looked at).
    pub agent_forwarding: crate::agent_fwd::Plan,
    /// Open the file browser (SFTP) on this connection instead of a shell. Only read when the
    /// view is made: a view keeps its kind through reconnects.
    pub files: bool,
    /// A private quick connect: nothing about it is saved (no history, no bookmark, no saved
    /// password, host keys trusted for this session only) and its tab says so. Kept through
    /// reconnects and the Files pane of the tab.
    pub private: bool,
    /// The quick-connect history entry of this connection, held back while the user name is unknown
    /// and written (with the name) once it is typed. Never set for a private connection.
    pub pending_history: Option<crate::quick_form::HistoryWrite>,
    /// The user name was typed for this target (it did not say who to log in as): the label names
    /// that user, and a split to the same host logs in as it without asking again.
    pub typed_user: bool,
    /// True when secret loading degraded (store error or unbound/unrecorded secret rejected), so
    /// this connection must not pool or borrow pooled transports.
    pub degraded_secrets: bool,
    /// Slots that take their secret from an external password manager. Nothing is looked up
    /// until the connection asks for it.
    pub external: Arc<ExtRefs>,
    /// The next attempt is an automatic reconnect: a failed lookup ends it instead of asking.
    /// Consumed by [`SshView::start_connect`].
    pub ext_unattended: bool,
    /// When true, bypass the shared SSH connection pool and open an independent connection.
    pub force_new_connection: bool,
    /// An explicit live lease to reuse (e.g. opening Files from an active X11 SSH pane).
    /// Consumed once by [`SshView::start_connect`] and never retained across reconnects.
    pub reuse_lease: Option<SharedSshLease>,
    /// How many times "Edit and retry" pointed this start elsewhere; part of its
    /// [`ConnectionIdentity`]. Only [`SshStart::retarget`] moves it (the count is private).
    pub retargets: Retargets,
    /// The address of a tab opened with `nekoterm ssh -i key ...`. A split goes there with the same keys;
    /// nothing else opens it again from the text alone, which does not name the keys.
    pub keyed_address: Option<String>,
    /// The bookmark asks for Mosh or Eternal Terminal: SSH only starts the session. A Files pane never does.
    pub resilient: Option<crate::resilient::Plan>,
    /// This tab was opened to be plain SSH whatever the bookmark says.
    pub plain: bool,
}

/// The "Edit and retry" count of an [`SshStart`]. Made as `Default` (none); only
/// [`SshStart::retarget`] counts one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Retargets(u32);

/// What an SSH pane is connected as, for what is learned from its shell (the Follow home): the
/// target it logs in to and its "Edit and retry" count. It changes when the pane is pointed
/// somewhere else ("Edit and retry", a login name typed for a target without one, a reconnect
/// to a bookmark whose address changed). It does not change when a quick connect is saved as a
/// bookmark (the session stays where it is) or on a reconnect to the same target. Limit: jump
/// hosts and proxy are not part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionIdentity {
    dest: Destination,
    retargets: Retargets,
}

impl SshStart {
    pub fn from_args_with(
        args: &SshArgs,
        settings: Option<&nekoterm_store::settings::AppSettings>,
    ) -> Result<SshStart, String> {
        Self::from_args_in_with(args, settings, || {
            SshConfig::load_default_cached().map_err(|e| e.to_string())
        })
    }

    /// [`SshStart::from_args_with`] with the config supplied by `load`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn from_args_in(
        args: &SshArgs,
        load: impl FnOnce() -> Result<Arc<SshConfig>, String>,
    ) -> Result<SshStart, String> {
        Self::from_args_in_with(args, None, load)
    }

    pub(crate) fn from_args_in_with(
        args: &SshArgs,
        settings: Option<&nekoterm_store::settings::AppSettings>,
        load: impl FnOnce() -> Result<Arc<SshConfig>, String>,
    ) -> Result<SshStart, String> {
        let mut start = Self::from_resolved(resolve_in_with(args, settings, load)?)?;
        start.resilient = crate::resilient::Plan::new(&args.transport, &Default::default())?;
        Ok(start)
    }

    /// Point this start at an edited target for one retry ("Edit and retry"). It keeps the keys,
    /// the agent and the jump and proxy route, and clears everything else the bookmark carried that
    /// should not follow the user to another host: startup command, post-login text, forwards (remote
    /// ones included), X11, the host key alias and the saved destination (so no saved password is
    /// offered or used). The host key policy never gets looser than Ask.
    pub fn retarget(&mut self, t: &crate::disconnect::Target) {
        use nekoterm_core::ssh::StrictHostKeyChecking as Strict;
        let o = &mut self.opts;
        o.target.host = t.host.clone();
        o.target.port = t.port;
        o.target.user = t.user.clone();
        o.target.ask_user = false;
        o.target.host_key_alias = None;
        o.startup_command = None;
        o.forwards.clear();
        o.forward_x11 = false;
        o.forward_x11_trusted = false;
        o.forward_agent = false;
        o.env.clear();
        if matches!(o.strict_host_key_checking, Strict::AcceptNew | Strict::No) {
            o.strict_host_key_checking = Strict::Ask;
        }
        self.post_login = None;
        self.x11 = crate::x11::Plan::QUICK;
        self.agent_forwarding = crate::agent_fwd::Plan::QUICK;
        self.destination = None;
        self.external = Default::default();
        self.ext_unattended = false;
        self.pending_history = None;
        self.typed_user = false;
        self.degraded_secrets = false;
        self.force_new_connection = true;
        self.reuse_lease = None;
        // The other host keeps the kind of session, not what was set for this one.
        if let Some(p) = self.resilient.as_mut() {
            p.options = Default::default();
        }
        self.label = format!("{}@{}", t.user, t.host);
        self.retargets = Retargets(self.retargets.0.wrapping_add(1));
    }

    /// What this start connects as (see [`ConnectionIdentity`]).
    pub fn connection_identity(&self) -> ConnectionIdentity {
        let t = &self.opts.target;
        ConnectionIdentity {
            dest: Destination::new(&t.host, t.port, &t.user),
            retargets: self.retargets,
        }
    }

    /// The user name typed for a target that asked for one: log in as `name`, and the label names
    /// it ("name@host"; before, the label was the host alone).
    pub fn set_user(&mut self, name: &str) {
        self.opts.target.user = name.to_string();
        self.opts.target.ask_user = false;
        self.typed_user = true;
        // A host name has no '@', so the last one separates a user from the host.
        let host = self
            .label
            .rsplit_once('@')
            .map_or(self.label.as_str(), |(_, h)| h)
            .to_string();
        self.label = format!("{name}@{host}");
    }

    /// A split of a pane whose user name was typed (`source`: that user, and the host and port it
    /// logged in to) opens a start that would ask again: when it is for the same host and port, it
    /// logs in as the same user instead. True when the user was taken over.
    pub fn reuse_typed_user(&mut self, source: Option<(&str, &str, u16)>) -> bool {
        let Some((user, host, port)) = source else {
            return false;
        };
        let t = &self.opts.target;
        if !t.ask_user || t.host != host || t.port != port {
            return false;
        }
        self.set_user(user);
        true
    }

    /// A split of a tab opened with `-i` goes to the same host with the same keys (for any other tab
    /// they are what ssh_config gave both).
    pub fn take_identity_files_of(&mut self, source: &ConnectOptions) {
        let t = &mut self.opts.target;
        if t.host == source.target.host && t.port == source.target.port {
            t.identity_files.clone_from(&source.target.identity_files);
        }
    }

    fn from_resolved((opts, label): (ConnectOptions, String)) -> Result<SshStart, String> {
        Ok(SshStart {
            opts,
            label,
            post_login: None,
            bookmark_id: None,
            destination: None,
            notices: Vec::new(),
            x11: crate::x11::Plan::QUICK,
            agent_forwarding: crate::agent_fwd::Plan::QUICK,
            files: false,
            private: false,
            pending_history: None,
            typed_user: false,
            keyed_address: None,
            degraded_secrets: false,
            external: Default::default(),
            ext_unattended: false,
            force_new_connection: false,
            reuse_lease: None,
            retargets: Default::default(),
            resilient: None,
            plain: false,
        })
    }
}

// --------------------------------------------------------------- plumbing

enum PromptReq {
    Password {
        req: PasswordRequest,
        reply: oneshot::Sender<Option<Secret>>,
    },
    Passphrase {
        req: PassphraseRequest,
        reply: oneshot::Sender<Option<Secret>>,
    },
    Kbd {
        req: KbdIntRequest,
        reply: oneshot::Sender<Option<Vec<Secret>>>,
    },
    Unknown {
        info: UnknownHost,
        reply: oneshot::Sender<bool>,
    },
    Changed {
        info: ChangedHostKey,
        reply: oneshot::Sender<bool>,
    },
    /// The user name, when nobody gave one.
    User {
        req: UserRequest,
        reply: oneshot::Sender<Option<String>>,
    },
}

struct ShareReadyInfo {
    key: Option<SshShareKey>,
    observer: Option<SharedSshObserver>,
    count_rx: tokio::sync::watch::Receiver<usize>,
    reused: bool,
    lock_gen: u64,
    /// The connect attempt that produced this (`SshView::share_attempt` when it started).
    attempt: u64,
    pool_epoch: Option<u64>,
}

struct FilesReady {
    conn: std::sync::Weak<SshConnection>,
    sftp: SftpClient,
    loss_rx: tokio::sync::watch::Receiver<Option<SshError>>,
    hold: nekoterm_core::ssh::PaneHold,
    host_key_fingerprint: Option<String>,
    host_key_was_known: bool,
}

enum UiMsg {
    Progress(Progress),
    /// Local status line emitted by pooling/connection setup (e.g. waiting as a Follower).
    Status(String),
    /// A lookup in an external password manager.
    Ext(ExtEvent),
    Prompt(PromptReq),
    /// Connected and signed in, about to open the shell: may this host get trusted X11 forwarding?
    X11Ask(crate::x11::AskRequest),
    /// How the X11 decision came out, and the connection to stop forwarding on.
    X11Decided(crate::x11::Outcome, std::sync::Weak<SshConnection>),
    /// The engine's latest status (sent at most once per throttle window).
    X11Status(Box<nekoterm_core::ssh::X11Status>),
    /// Connected and signed in, about to open the shell: may this host receive agent forwarding?
    AgentFwdAsk(crate::agent_fwd::AskRequest),
    /// How the agent forwarding decision came out, and the connection to stop it on.
    AgentFwdDecided(
        crate::agent_fwd::Outcome,
        std::sync::Weak<SshConnection>,
        Box<nekoterm_core::ssh::AgentForwardStatus>,
    ),
    /// The engine's latest agent-forwarding status (sent at most once per throttle window).
    AgentFwdStatus(Box<nekoterm_core::ssh::AgentForwardStatus>),
    /// A Mosh or Eternal Terminal session was started over SSH, or could not be.
    Started(Result<Box<crate::resilient::Opened>, Box<Reason>>, u16, u16),
    Connected(
        Result<
            (
                crate::session::Connected,
                std::sync::Weak<SshConnection>,
                nekoterm_core::ssh::PaneHold,
            ),
            SshError,
        >,
        u16,
        u16,
        Vec<String>,
    ),
    /// Remote `/proc` server resource metrics sample arrived.
    Metrics(nekoterm_core::ssh::metrics::ServerMetrics),
    /// Remote host is not Linux / does not support `/proc` metrics; disable poller.
    MetricsUnsupported,
    /// A Files pane's connection and SFTP session are ready (or why not).
    FilesConnected(Result<Box<FilesReady>, SshError>, Vec<String>),
    /// Active lease observer + channel count watch for this connection attempt.
    ShareReady(Box<ShareReadyInfo>),
    /// The connection under a Files pane was lost.
    Lost(String),
}

/// The core's `Prompter`, answered by the tab's overlay.
struct GuiPrompter {
    tx: mpsc::UnboundedSender<UiMsg>,
}

impl GuiPrompter {
    fn ask<T: Send + 'static>(
        &self,
        make: impl FnOnce(oneshot::Sender<T>) -> PromptReq,
        cancelled: T,
    ) -> BoxFuture<'static, T> {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.unbounded_send(UiMsg::Prompt(make(reply))).is_ok();
        Box::pin(async move {
            if !sent {
                return cancelled;
            }
            rx.await.unwrap_or(cancelled)
        })
    }
}

impl Prompter for GuiPrompter {
    fn password(&self, req: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        self.ask(|reply| PromptReq::Password { req, reply }, None)
    }
    fn key_passphrase(&self, req: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
        self.ask(|reply| PromptReq::Passphrase { req, reply }, None)
    }
    fn keyboard_interactive(&self, req: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
        self.ask(|reply| PromptReq::Kbd { req, reply }, None)
    }
    fn user_name(&self, req: UserRequest) -> BoxFuture<'_, Option<String>> {
        self.ask(|reply| PromptReq::User { req, reply }, None)
    }
    fn confirm_unknown_host(&self, info: UnknownHost) -> BoxFuture<'_, bool> {
        self.ask(|reply| PromptReq::Unknown { info, reply }, false)
    }
    fn confirm_changed_host_key(&self, info: ChangedHostKey) -> BoxFuture<'_, bool> {
        self.ask(|reply| PromptReq::Changed { info, reply }, false)
    }
    fn progress(&self, p: Progress) {
        let _ = self.tx.unbounded_send(UiMsg::Progress(p));
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Which forwarding popover is currently open in the bottom-right corner of the pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ForwardingPopover {
    #[default]
    None,
    X11,
    Agent,
    /// The "Shared" chip's list of tabs.
    Shared,
}

impl ForwardingPopover {
    fn toggle(&mut self, which: ForwardingPopover) {
        *self = if *self == which {
            ForwardingPopover::None
        } else {
            which
        };
    }
}

/// What a password question says when an earlier answer was refused. `asked` is the question
/// that answer was for: only a single question that looks like a password question is called a
/// password; a code or a round of several questions is just "not accepted".
fn refused_line(asked: &str) -> &'static str {
    if !asked.contains('\n') && crate::connect::prompter::looks_like_password_prompt(asked) {
        "Password not accepted, try again"
    } else {
        "Not accepted, try again"
    }
}

/// The open forwarding popover once the Shared chip is (or is not) drawn: a hidden chip cannot have
/// its popover open, or it would reopen by itself when the chip came back.
fn popover_after(chip_visible: bool, p: ForwardingPopover) -> ForwardingPopover {
    if !chip_visible && p == ForwardingPopover::Shared {
        ForwardingPopover::None
    } else {
        p
    }
}

/// What a question box says (`SshView::prompt_text`).
struct PromptText {
    title: String,
    lines: Vec<(String, nekoterm_store::Color)>,
    hint: String,
    /// The label above the answer field.
    label: String,
    /// A keyboard-interactive round: the hop whose server asks.
    server_hop: Option<String>,
    danger: bool,
}

/// One question being asked. The answers are `TextField`s (masked for secrets).
struct Prompt {
    /// The question's identity: a dialog opened for it answers it and nothing else.
    id: QuestionId,
    req: Option<PromptReq>,
    fields: Vec<Entity<TextField>>,
    cur: usize,
    /// A line under the field (the answer was neither yes nor no, ...).
    note: Option<String>,
    /// The question has the "Keep for this tab until I close it" box: the login method it asks
    /// for, decided when the question was made.
    keep_method: Option<&'static str>,
    /// That box: off until ticked.
    keep: bool,
    /// The keyboard focus of that box (Tab to it, Space ticks it).
    keep_focus: FocusHandle,
    /// A host-key question (new host or changed key): its keys and the quiet period. No fields then.
    keys: Option<YesNoKeys>,
    /// Why saved passwords are not used, as last read: the shape (fit rule) and the box drawn from
    /// it say the same thing. Refreshed at the start of each render.
    keychain: Option<String>,
    /// Why this question follows an external password manager lookup (it failed, or the server
    /// refused what it gave).
    lookup: Option<String>,
    _subs: Vec<Subscription>,
}

impl Prompt {
    /// What is being asked, for `pane_question`. None once answered.
    fn kind(&self) -> Option<Kind> {
        Some(match self.req.as_ref()? {
            PromptReq::Password { .. } => Kind::Password,
            PromptReq::Passphrase { .. } => Kind::Passphrase,
            PromptReq::Kbd { .. } => Kind::ServerQuestion,
            PromptReq::Unknown { .. } => Kind::HostKeyNew,
            PromptReq::Changed { .. } => Kind::HostKeyChanged,
            PromptReq::User { .. } => Kind::UserName,
        })
    }
}

fn field_masked(req: &PromptReq, i: usize) -> bool {
    match req {
        PromptReq::Password { .. } | PromptReq::Passphrase { .. } => true,
        PromptReq::Kbd { req, .. } => req.prompts.get(i).is_some_and(|p| !p.echo),
        _ => false,
    }
}

impl Prompt {
    /// Answer and consume. `ok` false means cancel / refuse.
    fn finish(&mut self, ok: bool, cx: &mut App) {
        let Some(req) = self.req.take() else { return };
        let mut texts: Vec<String> = Vec::new();
        for f in &self.fields {
            texts.push(f.update(cx, |f, cx| f.take_text(cx)));
        }
        answer_prompt(req, texts, ok);
    }
}

/// Send the answer of a question to whoever asked it. `texts`: what was typed in its fields (none
/// for a host-key question), `ok` false means cancel / refuse.
fn answer_prompt(req: PromptReq, mut texts: Vec<String>, ok: bool) {
    {
        let mut secrets = || -> Vec<Secret> { texts.drain(..).map(Secret::new).collect() };
        match req {
            PromptReq::Password { reply, .. } | PromptReq::Passphrase { reply, .. } => {
                let _ = reply.send(ok.then(|| {
                    secrets()
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| Secret::new(""))
                }));
            }
            PromptReq::Kbd { reply, .. } => {
                let _ = reply.send(ok.then(secrets));
            }
            // A host key, new or changed: the answer is the button or key, there is no text.
            PromptReq::Unknown { reply, .. } | PromptReq::Changed { reply, .. } => {
                let _ = reply.send(ok);
            }
            PromptReq::User { req, reply } => {
                let name = texts
                    .first()
                    .and_then(|t| user_answer(t, &req.suggestion).ok())
                    .filter(|_| ok);
                let _ = reply.send(name);
            }
        }
    }
}

const MAX_CONSECUTIVE_METRIC_FAILURES: u32 = 3;

/// Advance consecutive metrics failure count, returning `None` when polling should stop
/// (`Unsupported` immediately or `MAX_CONSECUTIVE_METRIC_FAILURES` reached).
fn next_metric_failure_count(
    prev: u32,
    err: &nekoterm_core::ssh::metrics::ProbeError,
) -> Option<u32> {
    if matches!(err, nekoterm_core::ssh::metrics::ProbeError::Unsupported) {
        return None;
    }
    let next = prev.saturating_add(1);
    (next < MAX_CONSECUTIVE_METRIC_FAILURES).then_some(next)
}

/// Lifecycle of the tab (one value, not a pile of flags).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Connecting,
    Authenticating,
    Running,
    /// The session ended and the tab stays (non-zero exit, signal, lost connection).
    Ended(SessionEnd),
    /// Could not connect (host unreachable, auth failed, host key refused, ...), and why.
    Failed(Reason),
    /// Ended cleanly; the tab is about to close.
    Closed,
}

impl State {
    /// The session is down (ended, or never came up): the disconnect banner and its letters belong
    /// to exactly these states and no others.
    pub fn is_down(&self) -> bool {
        matches!(self, State::Ended(_) | State::Failed(_))
    }
}

pub enum SshEvent {
    /// A right click in the terminal opened its menu (the root draws and runs it).
    ContextMenu(crate::term_menu::MenuRequest),
    /// The user `Ctrl/Cmd+Click`ed an HTTP(S) link in the terminal.
    OpenLink(String),
    /// The emulator emitted `TermEvent::Bell`.
    Bell,
    /// Esc in a file browser with nothing left to cancel (the docked browser gives the keyboard back).
    LeaveFiles,
    /// A right click on a row of the file browser inside: the window draws the menu.
    FilesMenu(crate::files::menu::MenuRequest),
    /// The file browser modified a local folder (downloads or compare/sync ops): refresh local view.
    FilesLocalChanged(std::path::PathBuf),
    /// Remote-to-remote SFTP copy requested by a `FilesView`.
    FilesCopyToServer(crate::files::CopyToServerRequest),
    TitleChanged,
    /// "Use a separate connection" on the Shared chip: the root asks, then reconnects this pane on
    /// its own connection.
    SeparateConnection,
    /// "Open forwards over SSH": a plain SSH tab beside a Mosh or Eternal Terminal session.
    OpenPlain(Box<SshStart>),
    /// The terminal inside sent what the user typed (broadcast typing may pass it on).
    Typed(Typed),
    /// The user asked to paste this text into the terminal inside.
    PasteRequested {
        text: String,
        hidden: bool,
        broadcast: bool,
    },
    /// Clean exit: close the pane (and its tab when it was the last).
    Close,
    /// Non-clean disconnect/end (pane stays open with disconnect banner; Fleet Diff marks ended).
    Disconnected,
    /// The connect attempt ended without a session (failed, cancelled): whoever waits for this
    /// pane to sign in is let go of (`reconnect_group`).
    ConnectFailed,
    /// Login succeeded (for last-used, use count and history).
    Established,
    /// A user name was typed in the tab for a quick connect: the history entry that waited for it.
    HistoryEntry(crate::quick_form::HistoryWrite),
    /// The user pressed "Save password" in the tab's notice bar for the password that worked at
    /// `dest`. The offer stays in the tab until the root reports the outcome with
    /// [`SshView::offer_result`].
    SavePassword {
        secret: Secret,
        dest: Destination,
    },
    /// The tab wants its keyboard handle focused (a prompt appeared, it connected, ...). The
    /// root grants it only when this tab is the active one and nothing above it owns the keyboard.
    WantsFocus,
    /// The user or auto-reconnect asked to reconnect. The root reloads the secrets (unless `auto`).
    /// `plain`: "Connect with plain SSH" was chosen on a Mosh/ET tab.
    ReconnectRequested {
        auto: bool,
        plain: bool,
    },
    /// The user clicked the tab's prompt while the keyboard was elsewhere (the sidebar, say):
    /// an explicit move, honoured by the root at once (unlike `WantsFocus`).
    ClaimKeyboard,
    /// Something for a toast (a saved password was refused, forwards failed, ...).
    Notice(String),
    /// The tab's "save password" offer is gone (answered, dismissed, expired, withdrawn, the vault
    /// locked or a new attempt started): whatever waited for an unlock on its behalf has no purpose.
    OfferGone,
    /// The connection wants trusted X11 forwarding for a host key. The root answers it (from the
    /// remembered hosts, or with a dialog, one at a time) through the request's reply.
    X11Ask(crate::x11::AskRequest),
    /// The connection wants SSH agent forwarding for a host key. The root answers it (from the
    /// remembered hosts, or with a consent dialog) through the request's reply.
    AgentFwdAsk(crate::agent_fwd::AskRequest),
    /// The user clicked the Tunnels chip to open the live port-forwards dialog.
    PortForwards,
    /// A request from the file browser inside (a dialog, a toast).
    App(crate::app::AppRequest),
    /// The terminal inside printed output that changed its screen, or rang the bell (`bell`).
    Activity {
        bell: bool,
    },
    /// A rate-limited trigger alert matched terminal output.
    TriggerAlert(String, usize),
    /// A sanitized terminal notification (`OSC 9`, `OSC 777`, `OSC 99`).
    Notification {
        title: String,
        body: String,
    },
    /// User clicked "All tabs" in the pane's find bar.
    SearchAllTabs {
        query: String,
        opts: nekoterm_term_core::find::FindOptions,
    },
    /// A program set the clipboard (`OSC 52`); the host decides whether it may.
    ClipboardWrite(String),
    /// Dropped OSC 52 writes: the notice text, for the host to show if it would take the writes.
    ClipboardDropped(String),
    /// Scrollback offset (`scrollback_offset()`) changed in the embedded terminal.
    ScrollChanged,
    /// Transient terminal overlay mode (Copy Mode / Quick-Select) changed.
    ModeChanged,
    /// Grid dimensions (`cols×rows`) changed in the embedded terminal.
    GridResized,
    /// Unfinished transfer count changed in the embedded file browser.
    TransfersChanged,
    /// Local OS file(s) were dropped onto the running SSH terminal pane.
    ExternalDrop {
        paths: Vec<PathBuf>,
        reported_cwd: Option<String>,
    },
    /// Something was dropped on the terminal (`ViewEvent::Pointed`): make this the active pane.
    Pointed,
    /// Server file(s) were dropped onto the running SSH terminal pane: paste text and its browser.
    RemoteDrop {
        origin: Option<gpui::WeakEntity<crate::files::FilesView>>,
        text: String,
    },
    /// Prod Shield pre-Enter firewall intercepted a destructive command in the embedded terminal.
    FirewallBlocked {
        line: String,
        hit: crate::prod_shield::FirewallHit,
        submit: crate::view::SubmitKey,
        session_token: u64,
    },
    /// Broadcast submit key held so `Root` can inspect Production broadcast receivers first.
    BroadcastSubmit {
        submit: crate::view::SubmitKey,
        hidden: bool,
        session_token: u64,
    },
    /// OSC 133 command mark captured while Fleet Diff capture was armed.
    /// A finished file operation of the browser inside, for the flight recorder.
    FlightFile(Box<crate::flight_recorder::FileRecord>),
    /// A command mark for the flight recorder.
    FlightMark {
        session_token: u64,
        mark: crate::flight_recorder::FlightMark,
    },
    FleetMark {
        session_token: u64,
        event: crate::ui::fleet_diff::FleetMarkEvent,
    },
    /// A `tmux -CC` control-mode adapter event from the embedded SSH terminal.
    Tmux(crate::tmux_ui::TmuxAdapterMsg),
}

/// Where a line of the connection log came from. Server text is never drawn like our own.
enum LogKind {
    Ours,
    /// Text the server sent (banner), with the hop it came from.
    Server(String),
    /// A local warning (known_hosts trouble, ...).
    Warning,
}

struct LogLine {
    text: String,
    kind: LogKind,
}

/// The log keeps this many lines (oldest dropped) and the tab draws only the newest few, so a
/// server that floods banners cannot make the UI thread build thousands of elements.
const MAX_LOG_LINES: usize = 200;
const VISIBLE_LOG_LINES: usize = 40;
const BANNER_LINES_PER_MESSAGE: usize = 40;

pub(crate) trait LiveSshConn: Send + Sync {
    fn is_closed(&self) -> bool;
    fn forwards(&self) -> Vec<nekoterm_core::ssh::ForwardInfo>;
    fn stop_forwards(&self);
    /// This pane's claim on the connection (see `nekoterm_core::ssh::PaneHolders`); `None` for a
    /// stand-in that has no other users.
    #[cfg(test)]
    fn hold(&self) -> Option<nekoterm_core::ssh::PaneHold> {
        None
    }
    /// Identity of the transport: equal for every view on one connection. 0 is "unknown".
    fn conn_id(&self) -> u64 {
        0
    }
    /// Upgrade the underlying live [`SshConnection`] if this handle wraps a real SSH transport.
    fn upgrade_ssh_connection(&self) -> Option<Arc<SshConnection>> {
        None
    }
    fn backend(
        self: Arc<Self>,
        active: Arc<std::sync::atomic::AtomicBool>,
        label: String,
    ) -> Arc<dyn crate::forwards_ui::ForwardBackend>;
}

impl LiveSshConn for SshConnection {
    fn is_closed(&self) -> bool {
        SshConnection::is_closed(self)
    }

    fn forwards(&self) -> Vec<nekoterm_core::ssh::ForwardInfo> {
        SshConnection::forwards(self)
    }

    fn stop_forwards(&self) {
        SshConnection::stop_forwards(self);
    }

    fn conn_id(&self) -> u64 {
        self.id()
    }

    #[cfg(test)]
    fn hold(&self) -> Option<nekoterm_core::ssh::PaneHold> {
        Some(self.hold_for_pane())
    }

    fn backend(
        self: Arc<Self>,
        active: Arc<std::sync::atomic::AtomicBool>,
        label: String,
    ) -> Arc<dyn crate::forwards_ui::ForwardBackend> {
        Arc::new(crate::forwards_ui::SshForwardBackend::new(
            Arc::downgrade(&self),
            active,
            label,
        ))
    }
}

/// Height of the closed transfers strip at the bottom of a Files view, which the chips clear.
const TRANSFERS_STRIP: f32 = 26.0;

/// Weak-backed `LiveSshConn` adapter so pooled SSH connections are never kept alive by `SshView`.
struct WeakSshConn {
    conn: std::sync::Weak<SshConnection>,
    /// Read while the connection was alive. A dropped connection is freed before its panes hear
    /// of it, and they still have to know which one it was (`reconnect_group`).
    id: u64,
}

impl WeakSshConn {
    fn new(conn: std::sync::Weak<SshConnection>) -> Self {
        let id = conn.upgrade().map_or(0, |c| c.id());
        Self { conn, id }
    }
}

impl LiveSshConn for WeakSshConn {
    fn is_closed(&self) -> bool {
        self.conn
            .upgrade()
            .is_none_or(|c| SshConnection::is_closed(&c))
    }

    fn forwards(&self) -> Vec<nekoterm_core::ssh::ForwardInfo> {
        self.conn
            .upgrade()
            .map_or_else(Vec::new, |c| SshConnection::forwards(&c))
    }

    fn stop_forwards(&self) {
        if let Some(c) = self.conn.upgrade() {
            SshConnection::stop_forwards(&c);
        }
    }

    fn conn_id(&self) -> u64 {
        self.id
    }

    fn upgrade_ssh_connection(&self) -> Option<Arc<SshConnection>> {
        self.conn.upgrade()
    }

    #[cfg(test)]
    fn hold(&self) -> Option<nekoterm_core::ssh::PaneHold> {
        self.conn.upgrade().map(|c| c.hold_for_pane())
    }

    fn backend(
        self: Arc<Self>,
        active: Arc<std::sync::atomic::AtomicBool>,
        label: String,
    ) -> Arc<dyn crate::forwards_ui::ForwardBackend> {
        Arc::new(crate::forwards_ui::SshForwardBackend::new(
            self.conn.clone(),
            active,
            label,
        ))
    }
}

/// A pane lets go of its connection: its tunnels end only when it was the last pane on it. The hold
/// is still counted while the decision is made, so a neighbour that holds it too makes this one
/// not last.
fn release_connection(live: Option<LiveConn>) {
    if let Some(live) = live
        && live.is_last_user()
    {
        live.conn.stop_forwards();
    }
}

/// The pane's claim on the connection it ends up on: the one taken when the lease was acquired
/// (so the pane counted while its channel was opening), or a new one when the attempt moved to
/// another connection (a stale lease replaced by a fresh dial).
fn keep_hold(
    early: nekoterm_core::ssh::PaneHold,
    early_id: u64,
    final_id: u64,
    retake: impl FnOnce() -> nekoterm_core::ssh::PaneHold,
) -> nekoterm_core::ssh::PaneHold {
    if early_id == final_id {
        early
    } else {
        retake()
    }
}

/// RAII handle keeping the live SSH connection and an atomic active flag together so any
/// clear/drop immediately marks existing `SshForwardBackend` handles disconnected.
struct LiveConn {
    conn: Arc<dyn LiveSshConn>,
    active: Arc<std::sync::atomic::AtomicBool>,
    /// Held while this pane is on the connection; the last one to let go stops its tunnels.
    hold: Option<nekoterm_core::ssh::PaneHold>,
}

impl LiveConn {
    /// A pane on `conn` that already holds it (taken when the lease was acquired).
    fn with_hold(conn: Arc<dyn LiveSshConn>, hold: nekoterm_core::ssh::PaneHold) -> Self {
        Self {
            hold: Some(hold),
            conn,
            active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    /// Is this pane the last one on its connection (a stand-in with no hold has no neighbours)?
    fn is_last_user(&self) -> bool {
        self.hold.as_ref().is_none_or(|h| h.is_last())
    }

    #[cfg(test)]
    fn with_conn(conn: Arc<dyn LiveSshConn>) -> Self {
        Self {
            hold: conn.hold(),
            conn,
            active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }
}

impl Drop for LiveConn {
    fn drop(&mut self) {
        self.active
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A confirmed terminal-drop upload queued on a Files-mode `SshView`, bound to the exact
/// destination the user confirmed so a bookmark retarget can never upload to another host.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingSshDropUpload {
    expected_dest: Destination,
    target_dir: Option<String>,
    paths: Vec<PathBuf>,
    /// The list the upload shows under (the terminal it was dropped on).
    route: crate::transfer_strip::StripRoute,
}

/// Remove queued uploads whose confirmed destination no longer matches `target`, returning how
/// many entries were dropped.
fn drop_mismatched_pending_uploads(
    pending: &mut Vec<PendingSshDropUpload>,
    target: &Destination,
) -> usize {
    let before = pending.len();
    pending.retain(|u| u.expected_dest == *target);
    before - pending.len()
}

/// Active FIDO2 hardware security key touch prompt state: the pane's question while the agent waits
/// for the touch (`pane_question::Kind::SecurityKeyTouch`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct TouchPromptState {
    /// This touch request's question id: a new one for each request (a retry, the next hop).
    id: QuestionId,
    /// Named jump/target hop when connecting through multiple hops (`hop.total > 1`).
    hop: Option<String>,
    key_type: String,
    fingerprint: String,
    comment: nekoterm_core::ssh::Untrusted,
}

impl TouchPromptState {
    fn callout_text(&self) -> String {
        match &self.hop {
            Some(hop) => format!(
                "Touch your security key for {hop} ({}, {}) — press Esc to cancel",
                self.key_type, self.fingerprint
            ),
            None => format!(
                "Touch your security key ({}, {}) — press Esc to cancel",
                self.key_type, self.fingerprint
            ),
        }
    }

    /// The layout `touch_callout` draws, for the fit rule (`pane_question`).
    fn shape(&self) -> Shape {
        let mut rows = vec![Row::text(&self.callout_text())];
        if !self.comment.is_empty() {
            rows.push(Row::text(&format!(
                "Key comment (from SSH agent): {}",
                self.comment
            )));
        }
        Shape {
            frame: PROMPT_FRAME,
            rows,
        }
    }
}

/// The pane's touch question: asked while the agent waits for the touch, no prompt is open (a
/// prompt comes first) and the session is not down.
fn touch_question(
    touch: Option<&TouchPromptState>,
    prompt_open: bool,
    down: bool,
) -> Option<QuestionId> {
    touch.filter(|_| !prompt_open && !down).map(|t| t.id)
}

/// Log lines emitted for a security-key touch prompt: keeps untrusted agent comments clearly
/// attributed on a separate line rather than interpolating them into NekoTerm's own instruction.
fn touch_log_lines(
    hop: &nekoterm_core::ssh::Hop,
    key_type: &str,
    fingerprint: &str,
    comment: &nekoterm_core::ssh::Untrusted,
) -> Vec<String> {
    let mut lines = vec![format!(
        "Touch your security key for {} ({key_type}, {fingerprint})...",
        hop.describe()
    )];
    if !comment.is_empty() {
        lines.push(format!("Key comment (from SSH agent): {comment}"));
    }
    lines
}

/// The log line while this connection waits for another connection's security-key touch (the
/// agent signs one at a time; this pane's own touch request comes after it).
fn queued_log_line(hop: &nekoterm_core::ssh::Hop) -> String {
    format!(
        "Waiting for another connection's security-key touch before asking for yours ({})...",
        hop.describe()
    )
}

/// Pure transition rule for `touch_waiting` across `Progress` notifications.
fn apply_touch_progress(touch: &mut Option<TouchPromptState>, p: &Progress) {
    match p {
        Progress::SecurityKeyTouch {
            hop,
            key_type,
            fingerprint,
            comment,
        } => {
            *touch = Some(TouchPromptState {
                id: QuestionId::alloc(),
                hop: (hop.total > 1).then(|| hop.describe()),
                key_type: key_type.clone(),
                fingerprint: fingerprint.clone(),
                comment: comment.clone(),
            });
        }
        Progress::SecurityKeyDone { .. }
        | Progress::Connected
        | Progress::Connecting { .. }
        | Progress::Handshake { .. }
        | Progress::Authenticating { .. } => {
            *touch = None;
        }
        Progress::Banner { .. }
        | Progress::Warning(_)
        | Progress::HostKeyAdded(_)
        | Progress::SecurityKeyQueued { .. }
        | Progress::PartialSuccess { .. } => {}
    }
}

/// Whether this progress event requires live user interaction (suppressing auto-reconnect loops
/// if the attempt later times out or fails while the user is away).
fn progress_is_interactive(p: &Progress) -> bool {
    matches!(p, Progress::SecurityKeyTouch { .. })
}

/// Entering any down, running, or closed state always clears a pending security key touch prompt.
fn clear_touch_for_state(touch: &mut Option<TouchPromptState>, next: &State) {
    if next.is_down() || matches!(next, State::Running | State::Closed) {
        *touch = None;
    }
}

pub struct SshView {
    /// The size of the pane this view sits in (set by the root whenever the layout changes). A
    /// session that starts or restarts begins with it, never with another pane's size.
    pane_size: Option<gpui::Size<gpui::Pixels>>,
    /// Which requests may restart a live session (shared rule, see `streams::restart`).
    restart_guard: crate::streams::restart::RestartGuard,
    start: SshStart,
    settings: TermSettings,
    theme: Arc<Theme>,
    state: State,
    log: std::collections::VecDeque<LogLine>,
    prompt: Option<Prompt>,
    /// Active FIDO2 hardware security key touch prompt; cleared on done/connected/cancel/down.
    touch_waiting: Option<TouchPromptState>,
    /// The last touch question that ended (touched, refused or timed out at the agent, or
    /// cancelled). Apart from `down_state.answered`, so a touch ending never overwrites the prompt
    /// or banner the user answered (`pane_question::Answered`).
    touch_answered: Option<QuestionId>,
    term: Option<Entity<TerminalView>>,
    /// The emulator of the last session that showed output: the next session starts from its text
    /// (see `history`).
    kept: Option<crate::terminal::Carried>,
    _term_sub: Option<Subscription>,
    /// Shown over the top of the terminal until dismissed.
    notices: Vec<String>,
    capture: SharedCapture,
    focus: FocusHandle,
    /// Restarts the quiet period of a Yes / No question when the keyboard comes to this tab.
    _focus_in: Option<Subscription>,
    _pump: Option<Task<()>>,
    _connect: Option<AbortOnDrop>,
    /// The current attempt's lookups; dropping it cancels them.
    ext: Option<(Arc<Attempt>, CancelOnDrop)>,
    /// Why the password question for this use follows a lookup (failed, or refused).
    ext_line: Option<(Use, String)>,
    /// Secrets for the very first attempt only (taken by `start_connect`; never kept).
    first_saved: Option<SavedSecrets>,
    /// The method of the latest authentication attempt the core announced.
    last_method: Option<&'static str>,
    /// "Save this password?" notice, shown inside the tab after a login with a typed password.
    offer: Option<SaveOffer>,
    /// The password that logged in a quick-connect tab (no bookmark yet), bound to the exact
    /// destination it authenticated against, leased like an offer and dropped on reconnect, after
    /// the offer lifetime, or when the vault locks. Only `adopt_bookmark` uses it.
    quick_secret: Option<(Destination, Arc<Leased<Secret>>, Task<()>)>,
    /// The password the user asked to keep for this tab ("Keep for this tab until I close it"):
    /// memory only, one owner, bound to the destination it was typed for. A reconnect answers the
    /// password question with it (`kept_password`).
    kept_pw: crate::kept_password::KeptPassword,
    /// Pending "Keep for this tab" answer staged by `submit_prompt` and promoted into `kept_pw`
    /// only once authentication succeeds.
    pending_kept_pw: Option<(Destination, &'static str, Option<Secret>)>,
    /// The kept password was handed to the connect attempt that is running (or ran last).
    kept_applied: bool,
    /// Another pane's sign-in this pane waits for to reconnect over it: its name, and until when
    /// the banner says so (`reconnect_group`).
    waiting_for: Option<(String, std::time::Instant)>,
    /// What this connection does about X11 and how it stands; reset by every connect attempt
    /// (a reconnect decides again and its counts start at zero).
    x11: crate::x11::PaneX11,
    /// The connection forwarding runs on, for "Stop forwarding". Weak: the tab never keeps a
    /// connection alive.
    x11_conn: Option<std::sync::Weak<dyn crate::x11::HaltForwarding + Send + Sync>>,
    /// Live SSH connection handle for port-forwards (`Weak`-backed for real pooled connections).
    ssh_conn: Option<LiveConn>,
    /// The Mosh or Eternal Terminal session of the current attempt. Reset by `start_connect`.
    link: Option<Link>,
    /// "Connect with plain SSH" was chosen and committed on a restart: holds for every later attempt.
    plain_override: bool,
    /// "Connect with plain SSH" was requested; only committed once the restart enters `start_connect`.
    pending_plain_override: bool,
    /// The bookmark's forwards were not started: the notice offers a plain SSH tab for them.
    forwards_offer: bool,
    /// Redraws the status line while the link is gone, for its count of seconds.
    _link_tick: Option<gpui::Task<()>>,
    /// The connection this pane was on when its session dropped (cleared by the next attempt):
    /// panes that dropped on the same one reconnect together (`reconnect_group`).
    dropped_conn: Option<u64>,
    /// The trusted question of this pane waits behind another dialog (said once in the log).
    x11_waiting: bool,
    /// What this connection does about SSH agent forwarding and how it stands; reset per attempt.
    agent_fwd: crate::agent_fwd::PaneAgentFwd,
    agent_fwd_conn:
        Option<std::sync::Weak<dyn crate::agent_fwd::StopAgentForwarding + Send + Sync>>,
    agent_fwd_waiting: bool,
    forwarding_popover: ForwardingPopover,
    /// A Files pane (the view's kind never changes after it is made).
    files_mode: bool,
    /// The file browser and the exact destination it was created for; stays through reconnects to
    /// the same destination and is dropped if the pane retargets to a different destination.
    files: Option<(Destination, Entity<crate::files::FilesView>)>,
    /// The road the browser's current session took; a reconnect over another road does not
    /// carry the browser (and its queue) over. See `route_identity`.
    files_route: Option<crate::route_identity::RouteIdentity>,
    /// GPU preview textures retired from a dropped `FilesView` when no `Window` was available,
    /// drained via `window.drop_image` on the next `SshView::render`.
    retired_files_images: Vec<Arc<gpui::RenderImage>>,
    /// The window hosting this pane, as told by the root (see `set_host_window`).
    host_window: Option<gpui::WindowId>,
    /// Confirmed terminal-drop uploads waiting for this Files-mode view's SFTP session to attach.
    pending_drop_uploads: Vec<PendingSshDropUpload>,
    _files_sub: Option<Subscription>,
    /// Waits for the connection under the browser to be lost.
    _watch: Option<AbortOnDrop>,
    /// Messages of the current connection attempt (kept to hand the watcher its sender).
    msg_tx: Option<mpsc::UnboundedSender<UiMsg>>,
    /// What the tab knows about its down period (banner, edit form, retarget, answers): one reset
    /// for every start path (`session_down`).
    down_state: crate::session_down::Down<EditForm>,
    /// The handle of the window's dialog when this pane's question is shown there (a Yes / No
    /// question or the banner, which have no field of their own). The root's dialog tracks it.
    dialog_focus: FocusHandle,
    _dialog_focus_in: Option<Subscription>,
    /// Live SSH connection handle (Weak: view never extends connection lifetime).
    conn: Option<std::sync::Weak<SshConnection>>,
    /// Latest `/proc` server metrics when `ui.ssh_resource_bar` is enabled.
    metrics: Option<nekoterm_core::ssh::metrics::ServerMetrics>,
    /// True once the remote host failed the Linux `/proc` check.
    metrics_unsupported: bool,
    /// Background 5s metrics poller task (aborted on disconnect/disable/drop).
    _metrics: Option<AbortOnDrop>,
    /// Bounded opt-in auto-reconnect state and countdown task.
    auto_reconnect: crate::reconnect::AutoReconnect,
    _auto_reconnect_task: Option<Task<()>>,
    /// Forwards saved after connecting, and session-only ones a connection took to its end.
    forward_memory: crate::forwards_ui::ForwardMemory,
    /// An interactive credential/user prompt was shown during the current connect attempt.
    saw_interactive_prompt: bool,
    /// Shared SSH connection pool (`None` for `--temporary` profile or tests without `Services`).
    pool: Option<Arc<SshConnectionPool>>,
    temporary_profile: bool,
    /// How the active/most recent connect attempt relates to other tabs' connections, decided once
    /// per attempt in `start_connect` (see `conn_mode.rs`).
    conn_mode: ConnMode,
    /// Incremented on every `clear_secrets()` (vault lock) so stale `ShareReady` messages from
    /// in-flight connects cannot repopulate `active_share_key` or `share_observer`.
    lock_gen: u64,
    /// Counts connect attempts; a `ShareReady` from an earlier one is dropped.
    share_attempt: u64,
    /// Weak observer of the live connection's sharing state (`Shared · N` badge + SFTP borrow).
    share_observer: Option<SharedSshObserver>,
    active_share_key: Option<SshShareKey>,
    shared_channels: usize,
    _share_watch: Option<Task<()>>,
    /// The OS window whose focus-in subscriptions are currently registered.
    bound_window: Option<gpui::WindowId>,
    /// Whether this pane is currently visible on screen (hidden tabs/unzoomed splits pause `/proc`
    /// metrics polling while preserving cached readings).
    visible: bool,
    /// Observe mode (read-only pane lock), persisted across auto-reconnects.
    observe: bool,
    /// Prod Shield pre-Enter command firewall state, persisted across auto-reconnects.
    prod_firewall: bool,
    prod_custom_rules: Arc<Vec<String>>,
}

/// How long the "save password?" notice stays (the secret is dropped when it goes).
const OFFER_LIFETIME_SECS: u64 = 120;

/// The countdown of an offer. `NEKOTERM_OFFER_SECONDS` shortens it for the end-to-end scripts (a `test-hooks` build only).
fn offer_lifetime() -> std::time::Duration {
    let secs = crate::update::hooks::offer_seconds().unwrap_or(OFFER_LIFETIME_SECS);
    std::time::Duration::from_secs(secs)
}

/// A typed password that logged in, waiting for the user's decision. It is a non-modal bar
/// with explicit buttons: it never takes focus and Enter does nothing to it, so a command typed
/// right after login cannot confirm it by accident.
///
/// The offer lives until the password is **saved**, the user says "Not now", the bookmark moves
/// to another destination, the vault locks (the secret is a lease, `nekoterm_store::lease`) or the
/// tab closes. A save that cannot happen yet (vault locked or not created) leaves it in place,
/// in the `Saving` state, while the unlock dialog is open; the timeout does not run then.
struct SaveOffer {
    secret: Arc<Leased<Secret>>,
    /// The destination the password logged in to.
    dest: Destination,
    state: OfferState,
    /// "Details" is open: the longer explanation shows above the bar's line.
    details_open: bool,
    _timer: Task<()>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OfferState {
    Showing,
    /// A save is under way: the countdown is paused.
    Saving,
    /// The save waits for the Unlock dialog: the countdown stays paused.
    WaitingForUnlock,
}

/// The root's answer to [`SshEvent::SavePassword`].
#[derive(Clone, Debug)]
pub enum OfferResult {
    Saved,
    /// The vault must be unlocked (or created) first: keep the offer, pause the countdown.
    WaitingForUnlock,
    /// The save did not happen; the offer stays so the user can try again.
    Failed,
    /// The keychain is out, so saving cannot work now: the toast said why; the offer is withdrawn.
    Unavailable,
    /// The bookmark does not point where the login went: the offer is withdrawn.
    Moved,
    /// The unlock dialog was cancelled: back to a plain offer.
    UnlockCancelled,
}

/// What a tab knows about its Mosh or Eternal Terminal session.
struct Link {
    kind: crate::resilient::Kind,
    addr: std::net::SocketAddr,
    phase: LinkPhase,
    /// The server answered once. Never goes back: the tab is then a session, not an attempt.
    contact: bool,
    /// Typed into the shell at the first contact.
    typed: Option<String>,
    #[cfg(feature = "test-hooks")]
    unanswered_logged: bool,
}

/// What a timer firing does to an offer.
pub fn offer_expires(saving: bool) -> bool {
    !saving
}

impl EventEmitter<SshEvent> for SshView {}

impl Focusable for SshView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if let Some(p) = &self.prompt {
            if let Some(f) = p.fields.get(p.cur) {
                return f.read(cx).focus_handle(cx);
            }
            // A Yes / No question has no field: the tab itself reads its keys.
            return self.focus.clone();
        }
        if self.edit_open()
            && let Some(h) = self
                .down_state
                .edit
                .as_ref()
                .and_then(|e| e.handles(cx).into_iter().next())
        {
            return h;
        }
        match (self.shown_term(), &self.files) {
            (Some(t), _) => t.read(cx).focus_handle(cx),
            (None, Some((_, f))) => f.read(cx).focus_handle(cx),
            (None, None) => self.focus.clone(),
        }
    }
}

/// How often the tab is told about X11 changes at most. A server that opens and closes X11
/// channels in a loop costs one update per window, not one per channel.
const X11_UPDATE_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

/// Forward the engine's X11 events to the tab as throttled status snapshots (the first change at
/// once, a burst folded into one update at the end of its window). Ends when the connection is
/// gone or the tab stopped listening.
fn spawn_x11_pump(
    conn: std::sync::Weak<SshConnection>,
    mut events: tokio::sync::broadcast::Receiver<nekoterm_core::ssh::X11Event>,
    tx: mpsc::UnboundedSender<UiMsg>,
) {
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};
    let _ = runtime::spawn(async move {
        let mut throttle = crate::x11::Throttle::new(X11_UPDATE_EVERY);
        loop {
            match events.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
            let wait = throttle.wait(std::time::Instant::now());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            // Everything that happened meanwhile is in the snapshot taken now.
            loop {
                match events.try_recv() {
                    Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Closed) => return,
                }
            }
            let Some(st) = conn.upgrade().and_then(|c| c.x11_status()) else {
                break;
            };
            if tx.unbounded_send(UiMsg::X11Status(Box::new(st))).is_err() {
                break;
            }
        }
    });
}

fn spawn_agent_fwd_pump(
    conn: std::sync::Weak<SshConnection>,
    mut events: tokio::sync::broadcast::Receiver<nekoterm_core::ssh::AgentForwardEvent>,
    tx: mpsc::UnboundedSender<UiMsg>,
) {
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};
    let _ = runtime::spawn(async move {
        let mut throttle = crate::agent_fwd::Throttle::new(X11_UPDATE_EVERY);
        loop {
            match events.recv().await {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
            let wait = throttle.wait(std::time::Instant::now());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            loop {
                match events.try_recv() {
                    Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Closed) => return,
                }
            }
            let Some(st) = conn.upgrade().map(|c| c.agent_forward_status()) else {
                break;
            };
            if tx
                .unbounded_send(UiMsg::AgentFwdStatus(Box::new(st)))
                .is_err()
            {
                break;
            }
        }
    });
}

impl SshView {
    /// "Stop agent forwarding for this session": closes open forwarded agent channels and refuses
    /// future requests while keeping the shell running.
    pub fn stop_agent_fwd(&mut self, cx: &mut Context<Self>) {
        if let Some(c) = self
            .agent_fwd_conn
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
        {
            c.stop_agent_forwarding();
            if let Some(st) = c.agent_forward_status() {
                self.agent_fwd.status = Some(st);
            }
        }
        cx.notify();
    }

    pub fn set_agent_fwd_waiting(&mut self, waiting: bool, cx: &mut Context<Self>) {
        if waiting && !self.agent_fwd_waiting {
            self.log_ours(crate::agent_fwd::WAITING_TEXT);
            cx.notify();
        }
        self.agent_fwd_waiting = waiting;
    }

    fn stop_agent_fwd_on_end(&mut self) {
        crate::agent_fwd::stop_on_end(self.agent_fwd_conn.as_ref());
        if let Some(c) = self
            .agent_fwd_conn
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            && let Some(st) = c.agent_forward_status()
        {
            self.agent_fwd.status = Some(st);
        }
    }

    /// "Stop forwarding for this session": the open X11 channels are closed and later ones
    /// refused; the shell keeps running. Reconnecting decides again.
    pub fn stop_x11(&mut self, cx: &mut Context<Self>) {
        if let Some(c) = self.x11_conn.as_ref().and_then(std::sync::Weak::upgrade) {
            c.halt_forwarding();
            self.x11.status = c.forwarding_status();
        }
        cx.notify();
    }

    /// The root says whether this pane's trusted question waits behind another dialog. The pane
    /// says so once, so the user knows what the connection waits for.
    pub fn set_x11_waiting(&mut self, waiting: bool, cx: &mut Context<Self>) {
        if waiting && !self.x11_waiting {
            self.log_ours(crate::x11::WAITING_TEXT);
            cx.notify();
        }
        self.x11_waiting = waiting;
    }

    /// Forwarding never outlives what the user can see and stop: the chip and its Stop button are
    /// shown while the session runs, so when the session ends (any status) the connection stops
    /// forwarding and closes its open X11 channels. The shell's output stays in the tab, the
    /// connection stays only as long as the terminal holds it, and it forwards nothing.
    fn halt_x11_on_end(&mut self) {
        crate::x11::halt_on_end(self.x11_conn.as_ref());
        if let Some(c) = self.x11_conn.as_ref().and_then(std::sync::Weak::upgrade) {
            self.x11.status = c.forwarding_status();
        }
    }

    /// The chip and, when opened, the popover (bottom right of the pane).
    fn x11_chip(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !matches!(self.state, State::Running) || !self.x11.shows_chip() {
            return None;
        }
        let (text, attention) = self.x11.chip();
        if text.is_empty() {
            return None;
        }
        let edge = if attention { pal.warn } else { pal.border };
        let mut col = div().flex().flex_col().items_end().gap_1();
        if self.forwarding_popover == ForwardingPopover::X11 {
            let mut pop = div()
                .id("x11-popover")
                .max_w(px(460.0))
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded(px(R_CARD))
                .bg(hsla(pal.raised))
                .border_1()
                .border_color(hsla(edge))
                .text_color(hsla(pal.text))
                .text_size(px(T_SMALL));
            for l in self.x11.popover_lines() {
                pop = pop.child(div().child(crate::ui::display::display_text(&l, 400)));
            }
            let can_stop = self.x11.can_stop();
            pop = pop.child(crate::ui::widgets::button(
                "x11-stop",
                "Stop forwarding for this session",
                crate::ui::widgets::ButtonKind::Secondary,
                can_stop,
                pal,
                cx.listener(|this, _e: &gpui::ClickEvent, _w, cx| this.stop_x11(cx)),
            ));
            col = col.child(pop);
        }
        col = col.child(
            div()
                .id("x11-chip")
                .cursor_pointer()
                .px_2()
                .py_1()
                .rounded_full()
                .bg(hsla(pal.raised))
                .border_1()
                .border_color(hsla(edge))
                .text_color(hsla(if attention { pal.warn } else { pal.text_dim }))
                .text_size(px(T_CAPTION))
                .child(crate::ui::display::display_text(&text, 80))
                .on_click(cx.listener(|this, _e, _w, cx| {
                    this.forwarding_popover.toggle(ForwardingPopover::X11);
                    cx.notify();
                })),
        );
        Some(col.into_any_element())
    }

    /// The connection this pane runs on, when it is running on a live one.
    pub fn share_conn_id(&self) -> Option<u64> {
        if !matches!(self.state, State::Running) {
            return None;
        }
        let live = self.ssh_conn.as_ref().filter(|c| !c.conn.is_closed())?;
        Some(live.conn.conn_id()).filter(|id| *id != 0)
    }

    /// The tabs that use this pane's connection (this one included), as the window roots last
    /// published them.
    pub fn sharing_tabs(&self, me: gpui::EntityId, cx: &App) -> Vec<crate::share_chip::TabOnConn> {
        match self.share_conn_id() {
            Some(conn) => crate::share_chip::tabs_for_view(conn, me.as_u64(), cx),
            None => Vec::new(),
        }
    }

    /// Zero-clone count of distinct tabs sharing this pane's connection across `live` windows.
    pub fn sharing_tab_count_in(&self, live: &[u64], cx: &App) -> usize {
        match self.share_conn_id() {
            Some(conn) => crate::share_chip::tab_count_for_conn_in(conn, live, cx),
            None => 0,
        }
    }

    /// Zero-clone count of distinct tabs sharing this pane's connection and whether any is a
    /// docked panel.
    fn sharing_tab_summary(&self, cx: &App) -> (usize, bool) {
        match self.share_conn_id() {
            Some(conn) => crate::share_chip::tab_summary_for_view(conn, cx),
            None => (0, false),
        }
    }

    /// The Shared chip: the number of tabs on this connection; clicked, which ones and why, the
    /// connection's tunnels, and the way to leave it.
    fn shared_chip(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (tab_count, has_docked) = self.sharing_tab_summary(cx);
        let running = matches!(self.state, State::Running);
        let visible = crate::share_chip::chip_visible(running, self.offer.is_some(), tab_count);
        if popover_after(visible, self.forwarding_popover) != self.forwarding_popover {
            // Drawing only notices; the fix is made once the frame is done.
            let this = cx.entity();
            cx.defer(move |cx| {
                this.update(cx, |v, _| {
                    v.forwarding_popover = popover_after(false, v.forwarding_popover);
                })
            });
        }
        if !visible {
            return None;
        }
        let mut col = div().flex().flex_col().items_end().gap_1();
        if self.forwarding_popover == ForwardingPopover::Shared {
            let tabs = self.sharing_tabs(cx.entity_id(), cx);
            let tunnels: Vec<String> = self
                .ssh_conn
                .as_ref()
                .map(|c| c.conn.forwards())
                .unwrap_or_default()
                .iter()
                .map(|i| {
                    let s = crate::forwards_ui::summarize(i);
                    format!("{} {} ({})", s.kind_badge, s.endpoints, s.state_label)
                })
                .collect();
            let sharing_on = crate::app::settings(cx).ssh_connection_sharing;
            if let Some(chip) = crate::share_chip::chip(&tabs, sharing_on, &tunnels) {
                let p = &chip.popover;
                let mut pop = div()
                    .id("ssh-shared-popover")
                    .max_w(px(460.0))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded(px(R_CARD))
                    .bg(hsla(pal.raised))
                    .border_1()
                    .border_color(hsla(pal.border))
                    .text_color(hsla(pal.text))
                    .text_size(px(T_SMALL))
                    .child(div().child(p.title.clone()))
                    .child(div().text_color(hsla(pal.text_dim)).child(p.reason.clone()));
                for t in &p.tabs {
                    pop = pop.child(div().child(format!(
                        "\u{2022} {}",
                        crate::ui::display::display_text(t, 80)
                    )));
                }
                if let Some(h) = &p.tunnels_heading {
                    pop = pop.child(div().text_color(hsla(pal.text_dim)).child(h.clone()));
                    for l in &p.tunnels {
                        pop = pop.child(div().child(crate::ui::display::display_text(l, 120)));
                    }
                }
                if let Some(n) = &p.sharing_off {
                    pop = pop.child(div().text_color(hsla(pal.warn)).child(n.clone()));
                }
                pop = pop.child(crate::ui::widgets::button(
                    "ssh-shared-separate",
                    &p.action,
                    crate::ui::widgets::ButtonKind::Secondary,
                    true,
                    pal,
                    cx.listener(|this, _e: &gpui::ClickEvent, _w, cx| {
                        this.forwarding_popover = ForwardingPopover::None;
                        cx.emit(SshEvent::SeparateConnection);
                        cx.notify();
                    }),
                ));
                col = col.child(pop);
            }
        }
        let chip_text = crate::share_chip::chip_text(tab_count);
        let chip_tooltip = crate::share_chip::chip_tooltip(tab_count, has_docked);
        col = col.child(
            div()
                .id("ssh-shared-chip")
                .cursor_pointer()
                .px_2()
                .py_1()
                .rounded_full()
                .bg(hsla(pal.raised))
                .border_1()
                .border_color(hsla(pal.border))
                .text_color(hsla(pal.text_dim))
                .text_size(px(T_CAPTION))
                .tooltip(crate::ui::tooltip::tooltip(chip_tooltip, *pal))
                .child(chip_text)
                .on_click(cx.listener(|this, _e, _w, cx| {
                    this.forwarding_popover.toggle(ForwardingPopover::Shared);
                    cx.notify();
                })),
        );
        Some(col.into_any_element())
    }

    /// Compact "Tunnels (N)" chip shown when live port forwards exist on the running SSH session.
    fn tunnels_chip(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !matches!(self.state, State::Running) {
            return None;
        }
        let live = self.ssh_conn.as_ref().filter(|c| !c.conn.is_closed())?;
        let forwards = live.conn.forwards();
        let (text, attention) = crate::forwards_ui::chip_label(&forwards)?;
        let edge = if attention { pal.warn } else { pal.border };
        Some(
            div()
                .id("tunnels-chip")
                .cursor_pointer()
                .px_2()
                .py_1()
                .rounded_full()
                .bg(hsla(pal.raised))
                .border_1()
                .border_color(hsla(edge))
                .text_color(hsla(if attention { pal.warn } else { pal.text_dim }))
                .text_size(px(T_CAPTION))
                .child(crate::ui::display::display_text(&text, 40))
                .on_click(cx.listener(|_this, _e, _w, cx| {
                    cx.emit(SshEvent::PortForwards);
                }))
                .into_any_element(),
        )
    }

    /// The Agent forwarding chip and popover (bottom right of the pane).
    fn agent_fwd_chip(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !matches!(self.state, State::Running) || !self.agent_fwd.shows_chip() {
            return None;
        }
        let (text, attention) = self.agent_fwd.chip();
        if text.is_empty() {
            return None;
        }
        let edge = if attention { pal.warn } else { pal.border };
        let mut col = div().flex().flex_col().items_end().gap_1();
        if self.forwarding_popover == ForwardingPopover::Agent {
            let mut pop = div()
                .id("agent-fwd-popover")
                .max_w(px(460.0))
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded(px(R_CARD))
                .bg(hsla(pal.raised))
                .border_1()
                .border_color(hsla(edge))
                .text_color(hsla(pal.text))
                .text_size(px(T_SMALL));
            for l in self.agent_fwd.popover_lines() {
                pop = pop.child(div().child(crate::ui::display::display_text(&l, 400)));
            }
            let can_stop = self.agent_fwd.can_stop();
            pop = pop.child(crate::ui::widgets::button(
                "agent-fwd-stop",
                "Stop agent forwarding for this session",
                crate::ui::widgets::ButtonKind::Secondary,
                can_stop,
                pal,
                cx.listener(|this, _e: &gpui::ClickEvent, _w, cx| this.stop_agent_fwd(cx)),
            ));
            col = col.child(pop);
        }
        col = col.child(
            div()
                .id("agent-fwd-chip")
                .cursor_pointer()
                .px_2()
                .py_1()
                .rounded_full()
                .bg(hsla(pal.raised))
                .border_1()
                .border_color(hsla(edge))
                .text_color(hsla(if attention { pal.warn } else { pal.text_dim }))
                .text_size(px(T_CAPTION))
                .child(crate::ui::display::display_text(&text, 80))
                .on_click(cx.listener(|this, _e, _w, cx| {
                    this.forwarding_popover.toggle(ForwardingPopover::Agent);
                    cx.notify();
                })),
        );
        Some(col.into_any_element())
    }

    fn forwarding_chips(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tunnels = self.tunnels_chip(pal, cx);
        let x11 = self.x11_chip(pal, cx);
        let agent = self.agent_fwd_chip(pal, cx);
        let shared = self.shared_chip(pal, cx);
        if tunnels.is_none() && x11.is_none() && agent.is_none() && shared.is_none() {
            return None;
        }
        Some(
            div()
                .absolute()
                // In a Files view the transfers strip is at the bottom: stay above its buttons.
                .bottom(px(if self.files_mode {
                    TRANSFERS_STRIP
                } else {
                    0.0
                }))
                .right_0()
                .p_2()
                .flex()
                .flex_row()
                .items_end()
                .gap_2()
                .children(tunnels)
                .children(x11)
                .children(agent)
                .children(shared)
                .into_any_element(),
        )
    }

    /// The forwards on this pane's connection that a reconnect will not bring back, judged
    /// against the bookmark's forwards as they are now (`current`; the connect-time list when it
    /// could not be read). Empty unless this pane is the last one on the connection (otherwise
    /// the tunnels stay with the panes that remain).
    pub fn session_only_forwards(
        &self,
        current: Option<&[nekoterm_core::ssh::ForwardSpec]>,
    ) -> Vec<nekoterm_core::ssh::ForwardSpec> {
        let Some(live) = self.ssh_conn.as_ref().filter(|c| c.is_last_user()) else {
            return Vec::new();
        };
        crate::forwards_ui::session_only_against(
            &live.conn.forwards(),
            current,
            &self.start.opts.forwards,
        )
    }

    /// Other panes (this tab's or other tabs') use this pane's SSH connection: the pool's count
    /// of holders, the same fact that decides whether the tunnels end with this pane.
    pub fn shares_connection(&self) -> bool {
        self.ssh_conn.as_ref().is_some_and(|c| !c.is_last_user())
    }

    /// Say, once, which forwards of the last connection did not come back: the ones the
    /// bookmark, read again for this attempt (`start.opts`), does not list.
    fn note_lost_forwards(&mut self, cx: &mut Context<Self>) {
        if let Some(n) = self.forward_memory.on_connected(&self.start.opts.forwards)
            && let Some(n) = crate::ui::display::push_notice(&mut self.notices, &n)
        {
            cx.emit(SshEvent::Notice(n));
        }
    }

    /// The forwards this pane's start lists (from its bookmark), as the live ones are compared to.
    pub fn configured_forwards(&self) -> Vec<nekoterm_core::ssh::ForwardSpec> {
        self.start.opts.forwards.clone()
    }

    /// Live port-forwarding backend for this running SSH pane (`None` when not connected).
    pub fn forwards_backend(&self) -> Option<Arc<dyn crate::forwards_ui::ForwardBackend>> {
        if !matches!(self.state, State::Running) {
            return None;
        }
        let live = self.ssh_conn.as_ref().filter(|c| !c.conn.is_closed())?;
        Some(
            live.conn
                .clone()
                .backend(live.active.clone(), self.start.label.clone()),
        )
    }

    /// Return a strong handle to this pane's active [`SshConnection`] if the pane is running and
    /// its transport is still open. Never dials a new connection.
    pub fn live_ssh_connection(&self) -> Option<Arc<SshConnection>> {
        if !matches!(self.state, State::Running) {
            return None;
        }
        let conn = self
            .ssh_conn
            .as_ref()
            .and_then(|live| live.conn.upgrade_ssh_connection())
            .or_else(|| self.conn.as_ref().and_then(std::sync::Weak::upgrade))?;
        (!conn.is_closed()).then_some(conn)
    }

    /// Return `(conn_id, forwards)` for this running SSH pane's active transport (`(0, [])` when
    /// not connected).
    pub fn live_forwards(&self) -> (u64, Vec<nekoterm_core::ssh::ForwardInfo>) {
        if !matches!(self.state, State::Running) {
            return (0, Vec::new());
        }
        let Some(live) = self.ssh_conn.as_ref().filter(|c| !c.conn.is_closed()) else {
            return (0, Vec::new());
        };
        (live.conn.conn_id(), live.conn.forwards())
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn new_running_for_test(
        conn: Arc<dyn LiveSshConn>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SshView {
        let start = SshStart {
            opts: ConnectOptions::new("db.internal", 22, "tester"),
            label: "tester@db.internal".into(),
            post_login: None,
            bookmark_id: None,
            destination: None,
            notices: Vec::new(),
            x11: crate::x11::Plan::QUICK,
            agent_forwarding: crate::agent_fwd::Plan::QUICK,
            files: false,
            private: false,
            pending_history: None,
            typed_user: false,
            keyed_address: None,
            degraded_secrets: false,
            external: Default::default(),
            ext_unattended: false,
            force_new_connection: false,
            reuse_lease: None,
            retargets: Default::default(),
            resilient: None,
            plain: false,
        };
        let theme = Arc::new(Theme::from_store(
            &nekoterm_store::theme::builtin_themes()[0],
        ));
        let mut v = SshView {
            x11: crate::x11::PaneX11::new(start.x11),
            x11_conn: None,
            ssh_conn: Some(LiveConn::with_conn(conn)),
            link: None,
            plain_override: false,
            pending_plain_override: false,
            forwards_offer: false,
            _link_tick: None,
            dropped_conn: None,
            kept: None,
            x11_waiting: false,
            agent_fwd: crate::agent_fwd::PaneAgentFwd::new(start.agent_forwarding),
            agent_fwd_conn: None,
            agent_fwd_waiting: false,
            forwarding_popover: ForwardingPopover::None,
            pane_size: None,
            restart_guard: Default::default(),
            start,
            settings: TermSettings::default(),
            theme,
            state: State::Running,
            log: std::collections::VecDeque::new(),
            prompt: None,
            touch_waiting: None,
            touch_answered: None,
            term: None,
            _term_sub: None,
            observe: false,
            prod_firewall: false,
            prod_custom_rules: Arc::new(Vec::new()),
            notices: Vec::new(),
            capture: Arc::new(Mutex::new(TypedCapture::default())),
            focus: cx.focus_handle(),
            _focus_in: None,
            _pump: None,
            _connect: None,
            ext: None,
            ext_line: None,
            first_saved: None,
            last_method: None,
            offer: None,
            quick_secret: None,
            kept_pw: Default::default(),
            pending_kept_pw: None,
            kept_applied: false,
            waiting_for: None,
            files_mode: false,
            files: None,
            files_route: None,
            retired_files_images: Vec::new(),
            host_window: None,
            pending_drop_uploads: Vec::new(),
            _files_sub: None,
            _watch: None,
            msg_tx: None,
            down_state: crate::session_down::Down::new(),
            dialog_focus: cx.focus_handle(),
            _dialog_focus_in: None,
            conn: None,
            metrics: None,
            metrics_unsupported: false,
            _metrics: None,
            auto_reconnect: crate::reconnect::AutoReconnect::new(),
            _auto_reconnect_task: None,
            forward_memory: crate::forwards_ui::ForwardMemory::default(),
            saw_interactive_prompt: false,
            pool: None,
            temporary_profile: true,
            conn_mode: ConnMode::Independent(crate::conn_mode::OwnReason::Fresh),
            lock_gen: 0,
            share_attempt: 0,
            share_observer: None,
            active_share_key: None,
            shared_channels: 0,
            _share_watch: None,
            bound_window: None,
            visible: true,
        };
        v.rebind_window_subs(window, cx);
        v.state = State::Running;
        v
    }
    pub fn new(
        start: SshStart,
        saved: SavedSecrets,
        settings: TermSettings,
        theme: Arc<Theme>,
        pane_size: Option<gpui::Size<gpui::Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SshView {
        let files_mode = start.files;
        let notices = start
            .notices
            .iter()
            .map(|n| crate::ui::display::message_text(n))
            .collect();
        let temporary_profile = crate::app::is_temporary(cx);
        let pool = (!temporary_profile)
            .then(|| crate::app::services(cx).map(|s| s.ssh_pool().clone()))
            .flatten();
        let x11 = crate::x11::PaneX11::new(start.x11);
        let agent_fwd = crate::agent_fwd::PaneAgentFwd::new(start.agent_forwarding);
        let mut v = SshView {
            x11,
            x11_conn: None,
            ssh_conn: None,
            link: None,
            plain_override: false,
            pending_plain_override: false,
            forwards_offer: false,
            _link_tick: None,
            dropped_conn: None,
            kept: None,
            x11_waiting: false,
            agent_fwd,
            agent_fwd_conn: None,
            agent_fwd_waiting: false,
            forwarding_popover: ForwardingPopover::None,
            pane_size,
            restart_guard: Default::default(),
            start,
            settings,
            theme,
            state: State::Connecting,
            log: std::collections::VecDeque::new(),
            prompt: None,
            touch_waiting: None,
            touch_answered: None,
            term: None,
            _term_sub: None,
            observe: false,
            prod_firewall: false,
            prod_custom_rules: Arc::new(Vec::new()),
            notices,
            capture: Arc::new(Mutex::new(TypedCapture::default())),
            focus: cx.focus_handle(),
            _focus_in: None,
            _pump: None,
            _connect: None,
            ext: None,
            ext_line: None,
            first_saved: Some(saved),
            last_method: None,
            offer: None,
            quick_secret: None,
            kept_pw: Default::default(),
            pending_kept_pw: None,
            kept_applied: false,
            waiting_for: None,
            files_mode,
            files: None,
            files_route: None,
            retired_files_images: Vec::new(),
            host_window: None,
            pending_drop_uploads: Vec::new(),
            _files_sub: None,
            _watch: None,
            msg_tx: None,
            down_state: crate::session_down::Down::new(),
            dialog_focus: cx.focus_handle(),
            _dialog_focus_in: None,
            conn: None,
            metrics: None,
            metrics_unsupported: false,
            _metrics: None,
            auto_reconnect: crate::reconnect::AutoReconnect::new(),
            _auto_reconnect_task: None,
            forward_memory: crate::forwards_ui::ForwardMemory::default(),
            saw_interactive_prompt: false,
            pool,
            temporary_profile,
            conn_mode: ConnMode::Pooled,
            lock_gen: 0,
            share_attempt: 0,
            share_observer: None,
            active_share_key: None,
            shared_channels: 0,
            _share_watch: None,
            bound_window: None,
            visible: true,
        };
        v.rebind_window_subs(window, cx);
        let first = v.first_saved.take().unwrap_or_default();
        v.start_connect(first, StartKind::Fresh, window, cx);
        v
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn new_connected_for_test(
        start: SshStart,
        settings: TermSettings,
        theme: Arc<Theme>,
        connected: crate::session::Connected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SshView {
        let x11 = crate::x11::PaneX11::new(start.x11);
        let (tx, mut rx) = mpsc::unbounded();
        let mut v = SshView {
            x11,
            x11_conn: None,
            ssh_conn: None,
            link: None,
            plain_override: false,
            pending_plain_override: false,
            forwards_offer: false,
            _link_tick: None,
            dropped_conn: None,
            kept: None,
            x11_waiting: false,
            agent_fwd: crate::agent_fwd::PaneAgentFwd::new(start.agent_forwarding),
            agent_fwd_conn: None,
            agent_fwd_waiting: false,
            forwarding_popover: ForwardingPopover::None,
            pane_size: Some(gpui::size(gpui::px(640.0), gpui::px(400.0))),
            restart_guard: Default::default(),
            start,
            settings,
            theme,
            state: State::Connecting,
            log: std::collections::VecDeque::new(),
            prompt: None,
            touch_waiting: None,
            touch_answered: None,
            term: None,
            _term_sub: None,
            observe: false,
            prod_firewall: false,
            prod_custom_rules: Arc::new(Vec::new()),
            notices: Vec::new(),
            capture: Arc::new(Mutex::new(TypedCapture::default())),
            focus: cx.focus_handle(),
            _focus_in: None,
            _pump: None,
            _connect: None,
            ext: None,
            ext_line: None,
            first_saved: None,
            last_method: None,
            offer: None,
            quick_secret: None,
            kept_pw: Default::default(),
            pending_kept_pw: None,
            kept_applied: false,
            waiting_for: None,
            files_mode: false,
            files: None,
            files_route: None,
            retired_files_images: Vec::new(),
            host_window: None,
            pending_drop_uploads: Vec::new(),
            _files_sub: None,
            _watch: None,
            msg_tx: Some(tx),
            down_state: crate::session_down::Down::new(),
            dialog_focus: cx.focus_handle(),
            _dialog_focus_in: None,
            conn: None,
            metrics: None,
            metrics_unsupported: false,
            _metrics: None,
            auto_reconnect: crate::reconnect::AutoReconnect::new(),
            _auto_reconnect_task: None,
            forward_memory: crate::forwards_ui::ForwardMemory::default(),
            saw_interactive_prompt: false,
            pool: None,
            temporary_profile: true,
            conn_mode: ConnMode::Independent(crate::conn_mode::OwnReason::Fresh),
            lock_gen: 0,
            share_attempt: 0,
            share_observer: None,
            active_share_key: None,
            shared_channels: 0,
            _share_watch: None,
            bound_window: None,
            visible: true,
        };
        v.rebind_window_subs(window, cx);
        v._pump = Some(cx.spawn(async move |this, cx| {
            while let Some(m) = rx.next().await {
                if this.update(cx, |v, cx| v.on_msg(m, cx)).is_err() {
                    break;
                }
            }
        }));
        v.install_connected_terminal(connected, None, 80, 24, Vec::new(), cx);
        v
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn push_test_warning(&self, text: &str) {
        if let Some(tx) = &self.msg_tx {
            let _ = tx.unbounded_send(UiMsg::Progress(Progress::Warning(text.to_string())));
        }
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn log_len_for_test(&self) -> usize {
        self.log.len()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn bound_window_for_test(&self) -> Option<gpui::WindowId> {
        self.bound_window
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn term_for_test(&self) -> Option<Entity<TerminalView>> {
        self.term.clone()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn on_started_for_test(
        &mut self,
        opened: crate::resilient::Opened,
        cols: u16,
        rows: u16,
        cx: &mut Context<Self>,
    ) {
        self.on_started(opened, cols, rows, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn is_running_for_test(&self) -> bool {
        matches!(self.state, State::Running)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn is_closed_for_test(&self) -> bool {
        matches!(self.state, State::Closed)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn link_phase_for_test(&self) -> Option<LinkPhase> {
        self.link.as_ref().map(|l| l.phase.clone())
    }

    /// Register focus-in listeners on `window` (and re-register if moved to a different OS window).
    fn rebind_window_subs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bound_window = Some(window.window_handle().window_id());
        // A question raised while the tab was in the background (or under a dialog) has not been
        // seen yet: its quiet period counts from the moment the keyboard reaches the tab, or the
        // window's dialog that shows it.
        let restart_quiet =
            |this: &mut SshView, _window: &mut Window, _cx: &mut Context<SshView>| {
                if let Some(keys) = this.prompt.as_mut().and_then(|p| p.keys.as_mut()) {
                    keys.restart(std::time::Instant::now());
                }
            };
        let focus = self.focus.clone();
        self._focus_in = Some(cx.on_focus_in(&focus, window, restart_quiet));
        // The banner's letters too, when it moves into the window's dialog.
        let dialog = self.dialog_focus.clone();
        self._dialog_focus_in = Some(cx.on_focus_in(&dialog, window, move |this, window, cx| {
            restart_quiet(this, window, cx);
            this.down_state
                .banner_shown_again(this.down(), std::time::Instant::now());
        }));
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn new_files_for_test(
        start: SshStart,
        files_view: Entity<crate::files::FilesView>,
        cx: &mut Context<Self>,
    ) -> SshView {
        let t = &start.opts.target;
        let dest = Destination::new(&t.host, t.port, &t.user);
        let x11 = crate::x11::PaneX11::new(start.x11);
        SshView {
            x11,
            x11_conn: None,
            ssh_conn: None,
            link: None,
            plain_override: false,
            pending_plain_override: false,
            forwards_offer: false,
            _link_tick: None,
            dropped_conn: None,
            kept: None,
            x11_waiting: false,
            agent_fwd: crate::agent_fwd::PaneAgentFwd::new(start.agent_forwarding),
            agent_fwd_conn: None,
            agent_fwd_waiting: false,
            forwarding_popover: ForwardingPopover::None,
            pane_size: None,
            restart_guard: Default::default(),
            start,
            settings: TermSettings::default(),
            theme: Arc::new(Theme::default()),
            state: State::Running,
            log: std::collections::VecDeque::new(),
            prompt: None,
            touch_waiting: None,
            touch_answered: None,
            term: None,
            _term_sub: None,
            observe: false,
            prod_firewall: false,
            prod_custom_rules: Arc::new(Vec::new()),
            notices: Vec::new(),
            capture: Arc::new(Mutex::new(TypedCapture::default())),
            focus: cx.focus_handle(),
            _focus_in: None,
            _pump: None,
            _connect: None,
            ext: None,
            ext_line: None,
            first_saved: None,
            last_method: None,
            offer: None,
            quick_secret: None,
            kept_pw: Default::default(),
            pending_kept_pw: None,
            kept_applied: false,
            waiting_for: None,
            files_mode: true,
            files: Some((dest, files_view)),
            files_route: None,
            retired_files_images: Vec::new(),
            host_window: None,
            pending_drop_uploads: Vec::new(),
            _files_sub: None,
            _watch: None,
            msg_tx: None,
            down_state: crate::session_down::Down::new(),
            dialog_focus: cx.focus_handle(),
            _dialog_focus_in: None,
            conn: None,
            metrics: None,
            metrics_unsupported: false,
            _metrics: None,
            auto_reconnect: crate::reconnect::AutoReconnect::new(),
            _auto_reconnect_task: None,
            forward_memory: crate::forwards_ui::ForwardMemory::default(),
            saw_interactive_prompt: false,
            pool: None,
            temporary_profile: true,
            conn_mode: ConnMode::Independent(crate::conn_mode::OwnReason::Fresh),
            lock_gen: 0,
            share_attempt: 0,
            share_observer: None,
            active_share_key: None,
            shared_channels: 0,
            _share_watch: None,
            bound_window: None,
            visible: true,
        }
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn new_connecting_files_for_test(
        host: &str,
        user: &str,
        cx: &mut Context<Self>,
    ) -> SshView {
        let mut opts = ConnectOptions::default();
        opts.target.host = host.into();
        opts.target.port = 22;
        opts.target.user = user.into();
        let start = SshStart {
            label: host.into(),
            post_login: None,
            bookmark_id: None,
            opts,
            x11: crate::x11::Plan::QUICK,
            agent_forwarding: crate::agent_fwd::Plan::QUICK,
            destination: None,
            files: true,
            private: false,
            notices: Vec::new(),
            pending_history: None,
            typed_user: false,
            keyed_address: None,
            degraded_secrets: false,
            external: Default::default(),
            ext_unattended: false,
            force_new_connection: false,
            reuse_lease: None,
            retargets: Default::default(),
            resilient: None,
            plain: false,
        };
        let queue = nekoterm_core::ssh::sftp::TransferQueue::new(Default::default()).expect("q");
        let files_view = cx.new(|cx| FilesView::new(host.into(), queue, false, None, cx));
        let mut v = Self::new_files_for_test(start, files_view, cx);
        v.files = None;
        v.state = State::Connecting;
        v
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn new_with_prompt_for_test(
        host: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> SshView {
        let mut opts = ConnectOptions::default();
        opts.target.host = host.into();
        opts.target.user = "ops".into();
        let start = SshStart {
            label: host.into(),
            post_login: None,
            bookmark_id: None,
            opts,
            x11: crate::x11::Plan::QUICK,
            agent_forwarding: crate::agent_fwd::Plan::QUICK,
            destination: None,
            files: false,
            private: false,
            notices: Vec::new(),
            pending_history: None,
            typed_user: false,
            keyed_address: None,
            degraded_secrets: false,
            external: Default::default(),
            ext_unattended: false,
            force_new_connection: false,
            reuse_lease: None,
            retargets: Default::default(),
            resilient: None,
            plain: false,
        };
        let mut v = SshView {
            ssh_conn: None,
            link: None,
            plain_override: false,
            pending_plain_override: false,
            forwards_offer: false,
            _link_tick: None,
            dropped_conn: None,
            x11: crate::x11::PaneX11::new(crate::x11::Plan::QUICK),
            x11_conn: None,
            kept: None,
            x11_waiting: false,
            agent_fwd: crate::agent_fwd::PaneAgentFwd::new(start.agent_forwarding),
            agent_fwd_conn: None,
            agent_fwd_waiting: false,
            forwarding_popover: ForwardingPopover::None,
            pane_size: None,
            restart_guard: Default::default(),
            start,
            settings: TermSettings::default(),
            theme: Arc::new(crate::theme::Theme::default()),
            state: State::Authenticating,
            log: std::collections::VecDeque::new(),
            prompt: None,
            touch_waiting: None,
            touch_answered: None,
            term: None,
            _term_sub: None,
            observe: false,
            prod_firewall: false,
            prod_custom_rules: Arc::new(Vec::new()),
            notices: Vec::new(),
            capture: Arc::new(Mutex::new(TypedCapture::default())),
            focus: cx.focus_handle(),
            _focus_in: None,
            _pump: None,
            _connect: None,
            ext: None,
            ext_line: None,
            first_saved: None,
            last_method: None,
            offer: None,
            quick_secret: None,
            kept_pw: Default::default(),
            pending_kept_pw: None,
            kept_applied: false,
            waiting_for: None,
            files_mode: false,
            files: None,
            files_route: None,
            retired_files_images: Vec::new(),
            host_window: None,
            pending_drop_uploads: Vec::new(),
            _files_sub: None,
            _watch: None,
            msg_tx: None,
            down_state: crate::session_down::Down::new(),
            dialog_focus: cx.focus_handle(),
            _dialog_focus_in: None,
            conn: None,
            metrics: None,
            metrics_unsupported: false,
            _metrics: None,
            auto_reconnect: crate::reconnect::AutoReconnect::new(),
            _auto_reconnect_task: None,
            forward_memory: crate::forwards_ui::ForwardMemory::default(),
            saw_interactive_prompt: false,
            pool: None,
            temporary_profile: true,
            conn_mode: ConnMode::Independent(crate::conn_mode::OwnReason::Fresh),
            lock_gen: 0,
            share_attempt: 0,
            share_observer: None,
            active_share_key: None,
            shared_channels: 0,
            _share_watch: None,
            bound_window: None,
            visible: true,
        };
        v.rebind_window_subs(window, cx);
        let (reply, _rx) = futures::channel::oneshot::channel();
        v.make_prompt(
            PromptReq::Password {
                req: nekoterm_core::ssh::PasswordRequest {
                    hop: nekoterm_core::ssh::Hop {
                        host: host.into(),
                        port: 22,
                        user: "ops".into(),
                        index: 0,
                        total: 1,
                    },
                    attempt: 1,
                    refused_before: None,
                },
                reply,
            },
            cx,
        );
        v
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn attach_term_and_establish_for_test(
        &mut self,
        term: Entity<TerminalView>,
        cx: &mut Context<Self>,
    ) {
        self.prompt = None;
        self.state = State::Running;
        self._term_sub = Some(cx.subscribe(&term, |_this, _v, ev, cx| match ev {
            ViewEvent::ScrollChanged => cx.emit(SshEvent::ScrollChanged),
            ViewEvent::ModeChanged => cx.emit(SshEvent::ModeChanged),
            ViewEvent::GridResized => cx.emit(SshEvent::GridResized),
            ViewEvent::InbandTransferChanged => cx.emit(SshEvent::TransfersChanged),
            _ => {}
        }));
        self.term = Some(term);
        cx.emit(SshEvent::Established);
        cx.notify();
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn show_resource_bar_for_test(&mut self, cx: &mut Context<Self>) {
        self.start.private = false;
        self.settings.ssh_resource_bar = true;
        self.metrics = Some(nekoterm_core::ssh::metrics::ServerMetrics {
            cpu_pct: Some(12.0),
            mem_used_mb: 1024,
            mem_total_mb: 4096,
            load_1m: 0.5,
            disk_used_pct: Some(30),
        });
        cx.notify();
    }

    /// A modal prompt (password, passphrase, host key, keyboard-interactive) is showing in this
    /// tab and owns the keyboard.
    pub fn has_prompt(&self) -> bool {
        self.prompt.is_some() || self.edit_open()
    }

    pub fn bookmark_id(&self) -> Option<&str> {
        crate::session_down::bookmark_if_unedited(
            self.down_state.edited(),
            self.start.bookmark_id.as_deref(),
        )
    }

    /// The host and port this pane is connected (or being connected) to now: what "Edit and retry"
    /// pointed it at, whatever bookmark it was opened from. A session colour is told apart by it.
    pub fn endpoint(&self) -> (String, u16) {
        let t = &self.start.opts.target;
        (t.host.clone(), t.port)
    }

    /// Human-readable destination (`user@host[:port]` or `host[:port]`) for status display.
    pub fn target_display(&self) -> String {
        let t = &self.start.opts.target;
        let mut s = if t.ask_user || t.user.is_empty() {
            t.host.clone()
        } else {
            format!("{}@{}", t.user, t.host)
        };
        if t.port != 22 {
            s.push_str(&format!(":{}", t.port));
        }
        s
    }

    /// This view is a Files (SFTP) pane, not a shell.
    pub fn is_files_pane(&self) -> bool {
        self.files_mode
    }

    pub fn is_failed_or_ended(&self) -> bool {
        matches!(self.state, State::Failed(_) | State::Ended(_))
    }

    /// The connection this pane dropped with, while it is down (`reconnect_group`).
    pub(crate) fn dropped_connection(&self) -> Option<u64> {
        self.dropped_conn.filter(|_| self.is_failed_or_ended())
    }

    /// May a group reconnect this pane for another one: a terminal pane that is down, not private
    /// and not retargeted by "Edit and retry".
    pub(crate) fn joins_group_reconnect(&self) -> bool {
        crate::reconnect_group::may_follow(
            self.is_failed_or_ended(),
            self.files_mode,
            self.start.private,
            self.down_state.edited(),
            self.reconnecting(),
        )
    }

    /// The bookmark by which this pane joins the group reconnect of its tab. None when it keeps a
    /// connection of its own: another pane's Reconnect must not log it in again.
    pub(crate) fn group_bookmark(&self) -> Option<&str> {
        self.bookmark_id()
            .filter(|_| self.conn_mode == ConnMode::Pooled && !self.is_independent())
    }

    /// The banner line of a pane that waits for another one: "Reconnecting when <name> is back".
    pub(crate) fn set_waiting_for(&mut self, who: Option<String>, cx: &mut Context<Self>) {
        self.waiting_for = who.map(|w| {
            (
                w,
                std::time::Instant::now() + crate::reconnect_group::STAGE_LIFETIME,
            )
        });
        cx.notify();
    }

    /// What panes must share to be asked the same questions (`reconnect_group::group_key`).
    pub(crate) fn group_key(&self) -> String {
        let t = &self.start.opts.target;
        crate::reconnect_group::group_key(self.bookmark_id(), &t.host, t.port, &t.user)
    }

    /// A pane that dropped with `leader`'s connection reconnects over the connection the leader
    /// has just signed in on (no new login, no new questions). Without one it connects on its own.
    pub(crate) fn reconnect_over(
        &mut self,
        leader: &Entity<SshView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sharing = crate::app::settings(cx).ssh_connection_sharing;
        let mat = SavedSecrets::default().auth_material_for_bookmark(None);
        self.start.reuse_lease =
            leader
                .read(cx)
                .active_lease_for_split(&self.start.opts, &mat, sharing);
        self.mark_reconnect();
        self.restart_same_with_mode(SavedSecrets::default(), false, window, cx);
    }

    /// Ask the root to connect again. The root loads the saved secrets (asking for an unlock
    /// when the vault is locked) and calls [`SshView::restart`]; the tab keeps none.
    pub fn request_reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.on_manual_reconnect(cx);
        self.trigger_reconnect(false, window, cx);
    }

    /// Manual reconnect (button / `R` / Enter / `Action::Reconnect` / sidebar): stop any timer and
    /// reset the attempt counter so a fresh cycle is available once connected again.
    ///
    /// The browser's waiting link is NOT settled here: a manual reconnect keeps the edit sessions
    /// and the next step is a restart (the link becomes Connecting and the sessions resume), the
    /// root's question (`reconnect_question_open` settles the link), or a closed pane (the close
    /// path keeps the files). Every restart caller (`SshView::restart` / `restart_same`) runs
    /// right after this. A cancelled unlock prompt
    /// settles it through `abort_auto_reconnect`. Known gap, listed in the tracker: a bookmark
    /// that changed type ends a manual reconnect without telling the pane.
    pub fn on_manual_reconnect(&mut self, cx: &mut Context<Self>) {
        self.pending_plain_override = false;
        self.auto_reconnect.on_manual_reconnect();
        self._auto_reconnect_task = None;
        cx.notify();
    }

    pub fn is_auto_reconnect_attempting(&self) -> bool {
        self.auto_reconnect.is_attempting()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn is_auto_reconnect_counting_down(&self) -> bool {
        self.auto_reconnect.is_counting_down()
    }

    /// Test hook: retarget this tab as "Edit and retry" does, without starting the new attempt.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn retarget_for_test(&mut self, user: &str, host: &str, port: u16) {
        self.cancel_connect_for_test();
        self.down_state.retarget(Some(&mut self.auto_reconnect));
        self.start.retarget(&disconnect::Target {
            host: host.into(),
            port,
            user: user.into(),
        });
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn cancel_connect_for_test(&mut self) {
        self.touch_waiting = None;
        self._connect = None;
        self._pump = None;
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn test_arm_countdown(&mut self) -> u64 {
        self.cancel_connect_for_test();
        self.auto_reconnect.on_connected();
        self.set_state(State::Failed(Reason::ConnectionLost("drop".into())));
        let (g, _) = self
            .auto_reconnect
            .on_disconnect(
                Transport::Ssh,
                &Reason::ConnectionLost("drop".into()),
                true,
                false,
                std::time::Instant::now(),
            )
            .expect("arm");
        g
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn test_enter_attempting(&mut self) {
        let g = self.test_arm_countdown();
        let future = std::time::Instant::now() + std::time::Duration::from_secs(60);
        assert!(self.auto_reconnect.take_due(g, future));
    }

    fn trigger_reconnect(&mut self, auto: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_reconnect_with(auto, false, window, cx);
    }

    fn trigger_reconnect_with(
        &mut self,
        auto: bool,
        plain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.down_state.edited() {
            // An edited tab retries what was edited, with no saved secret (the root would reload the
            // bookmark's own target).
            if plain {
                self.pending_plain_override = true;
            }
            self.restart_same(SavedSecrets::default(), window, cx);
            return;
        }
        self.down_state.asked = Some(std::time::Instant::now());
        cx.emit(SshEvent::ReconnectRequested { auto, plain });
        self.repaint_after(disconnect::RECONNECT_WAIT, cx);
        cx.notify();
    }

    /// The ONE way to end an automatic reconnect (cancel, give up, a form or a closing pane):
    /// the timer, the state machine and the browser's waiting link end together, so edit
    /// sessions never wait for a reconnect that is not coming. A bare cancel of the state machine
    /// anywhere else is refused by a test (`auto_reconnect_is_only_cancelled_through_one_helper`).
    pub fn cancel_auto_reconnect(&mut self, cx: &mut Context<Self>) {
        self.auto_reconnect.cancel();
        self._auto_reconnect_task = None;
        self.files_reconnect_ended(cx);
        cx.notify();
    }

    fn maybe_schedule_auto_reconnect(&mut self, reason: &Reason, cx: &mut Context<Self>) {
        let enabled = crate::reconnect::enabled(&crate::app::settings(cx));
        let now = std::time::Instant::now();
        if self.link.is_some() || self.start.resilient.is_some() && !self.files_mode {
            self._auto_reconnect_task = None;
            return;
        }
        let Some((generation, delay)) = self.auto_reconnect.on_disconnect(
            Transport::Ssh,
            reason,
            enabled,
            self.start.private,
            now,
        ) else {
            self._auto_reconnect_task = None;
            return;
        };
        self._auto_reconnect_task = Some(crate::reconnect::spawn_countdown(
            generation,
            now + delay,
            cx,
        ));
    }

    /// Repaint once after `d` (a note or a wait that runs out).
    fn repaint_after(&self, d: std::time::Duration, cx: &mut Context<Self>) {
        crate::session_down::repaint_after(d, cx);
    }

    /// The root put a question to the user before it would reconnect (the bookmark changed since the tab
    /// opened): the dialog is modal, so the wait ends here and a cancelled question gives the banner back
    /// at once instead of after [`disconnect::RECONNECT_WAIT`].
    pub fn reconnect_question_open(&mut self, cx: &mut Context<Self>) {
        self.down_state.asked = None;
        // Pending or not (a manual reconnect that this question stops has none): a browser that
        // waits for a reconnect goes down with it.
        self.cancel_auto_reconnect(cx);
        cx.notify();
    }

    /// The banner letters are inert while a reconnect asked of the root has not started.
    fn reconnecting(&self) -> bool {
        disconnect::reconnect_pending(self.down_state.asked, std::time::Instant::now())
    }

    /// Connect again with `start` (re-planned from the bookmark by the root) and the secrets
    /// for this one attempt, which are dropped when the attempt ends.
    pub fn restart(
        &mut self,
        start: SshStart,
        saved: SavedSecrets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.restart_allowed() {
            return;
        }
        let target_changed = ssh_target_changed(&self.start, self.down_state.edited(), &start);
        self.start = start;
        self.start_connect(saved, StartKind::Reconnect { target_changed }, window, cx);
    }

    /// The Reconnect action asked for a new session in place of this one.
    pub fn mark_reconnect(&mut self) {
        self.restart_guard.request();
    }

    fn clear_share_state(&mut self) {
        if self.forwarding_popover == ForwardingPopover::Shared {
            self.forwarding_popover = ForwardingPopover::None;
        }
        self.share_observer = None;
        self.active_share_key = None;
        self.shared_channels = 0;
        self._share_watch = None;
    }

    /// Detach this pane's live transport from future pool lookups without disturbing siblings.
    pub fn detach_from_pool(&mut self) {
        if let Some(obs) = self.share_observer.take() {
            obs.detach();
        }
        self.clear_share_state();
    }

    /// What a new session beside this one (a split) asks for.
    pub fn wanted_kind(&self) -> Option<crate::resilient::Kind> {
        if self.plain_override {
            return None;
        }
        self.start.resilient.as_ref().map(|p| p.kind)
    }

    /// The kind of Mosh or Eternal Terminal session this tab runs, if it runs one.
    pub fn resilient_kind(&self) -> Option<crate::resilient::Kind> {
        self.link.as_ref().map(|l| l.kind)
    }

    /// Why this tab has no port forwards, when it is a Mosh or Eternal Terminal session.
    pub fn no_forwards_reason(&self) -> Option<&'static str> {
        self.link.as_ref().map(|l| match l.kind {
            crate::resilient::Kind::Mosh => "not in a Mosh session",
            crate::resilient::Kind::Et => "not in an Eternal Terminal session",
        })
    }

    /// This tab was made plain SSH although its bookmark names another transport: a split of it is too.
    pub fn is_plain_override(&self) -> bool {
        self.plain_override || self.start.plain
    }

    /// True if this pane has committed or is currently requesting a plain-SSH reconnect.
    pub fn wants_plain_reconnect(&self) -> bool {
        self.plain_override || self.pending_plain_override || self.start.plain
    }

    pub(crate) fn set_pending_plain_override(&mut self, pending: bool) {
        self.pending_plain_override = pending;
    }

    /// True if this pane is running an explicitly independent connection that must not pool or
    /// lend to sibling Files panes.
    pub fn is_independent(&self) -> bool {
        // `edited` and `force_new_connection` are read live: an "Edit and retry" that was not
        // allowed to restart yet has changed them without a new attempt deciding the mode.
        self.conn_mode.files_dial_own()
            || self.down_state.edited()
            || self.start.force_new_connection
    }

    /// Borrow a lease on this running pane's live SSH transport for an SFTP Files view whose
    /// transport options match identically (ignoring X11 and startup forwards).
    /// Return a live lease for a plain split of this SSH pane when sharing is enabled and the
    /// split targets the exact same transport (no X11/agent forwarding). Used so splitting a live
    /// Quick Connect pane multiplexes on its connection without pooling independent Quick Connect
    /// tabs across the app.
    pub fn active_lease_for_split(
        &self,
        split_opts: &ConnectOptions,
        split_auth: &AuthMaterial,
        sharing_enabled: bool,
    ) -> Option<SharedSshLease> {
        if !sharing_enabled
            || !self.conn_mode.lends_to_split()
            || split_opts.forward_x11
            || !matches!(self.state, State::Running)
        {
            return None;
        }
        let obs = self.share_observer.as_ref()?;
        let split_key = SshShareKey::from_options(split_opts, split_auth)?;
        let active_key = self.active_share_key.clone().or_else(|| {
            if self.start.bookmark_id.is_none() && !self.start.opts.target.ask_user {
                let mat = SavedSecrets::default().auth_material_for_bookmark(None);
                SshShareKey::from_options(&self.start.opts, &mat)
            } else {
                None
            }
        })?;
        if active_key != split_key {
            return None;
        }
        obs.try_lease()
    }

    pub fn active_lease_for_files(
        &self,
        files_opts: &ConnectOptions,
        files_auth: &AuthMaterial,
        sharing_enabled: bool,
    ) -> Option<SharedSshLease> {
        if !sharing_enabled
            || !self.conn_mode.lends_to_files()
            || !matches!(self.state, State::Running)
        {
            return None;
        }
        let obs = self.share_observer.as_ref()?;
        let mut cand_opts = files_opts.clone();
        crate::connect::mapping::force_x11_off(&mut cand_opts);
        crate::connect::mapping::force_agent_forward_off(&mut cand_opts);
        let files_key = SshShareKey::from_options(&cand_opts, files_auth)?;
        let active_key = self.active_share_key.clone().or_else(|| {
            if self.start.bookmark_id.is_none() && !self.start.opts.target.ask_user {
                let mat = SavedSecrets::default().auth_material_for_bookmark(None);
                SshShareKey::from_options(&self.start.opts, &mat)
            } else {
                None
            }
        })?;
        if !active_key.matches_for_sftp(&files_key) {
            return None;
        }
        obs.try_lease()
    }

    /// A tab that ended or failed may be restarted; a live one only by a request made for it.
    fn restart_allowed(&self) -> bool {
        self.restart_guard.allows(self.is_failed_or_ended())
    }

    /// Connect again with the same options (a quick-connect tab, which has no saved secrets).
    pub fn restart_same(
        &mut self,
        saved: SavedSecrets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restart_same_with_mode(saved, false, window, cx);
    }

    /// Connect again with the same options, optionally forcing a fresh independent connection.
    pub fn restart_same_with_mode(
        &mut self,
        saved: SavedSecrets,
        fresh: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.restart_allowed() {
            return;
        }
        if fresh {
            self.start.force_new_connection = true;
        }
        self.start_connect(saved, StartKind::RestartSame, window, cx);
    }

    /// Every focus handle this tab can hold (for the root to tell "focus is in this tab").
    pub fn handles(&self, cx: &App) -> Vec<FocusHandle> {
        let mut v = vec![self.focus.clone(), self.dialog_focus.clone()];
        if let Some(t) = &self.term {
            v.extend(t.read(cx).handles(cx));
        }
        if let Some((_, f)) = &self.files {
            v.extend(f.read(cx).handles(cx));
        }
        if let Some(p) = &self.prompt {
            v.extend(p.fields.iter().map(|f| f.read(cx).focus_handle(cx)));
            if p.keep_method.is_some() {
                v.push(p.keep_focus.clone());
            }
        }
        if let Some(e) = &self.down_state.edit {
            v.extend(e.handles(cx));
        }
        v
    }

    /// Drop everything secret the tab holds besides a prompt the user is typing into
    /// (called when the vault is locked).
    pub fn clear_secrets(&mut self, cx: &mut Context<Self>) {
        self.lock_gen = self.lock_gen.wrapping_add(1);
        self.drop_offer(cx);
        self.quick_secret = None;
        // A kept password is not vault material, but a locked vault means "forget my secrets".
        self.kept_pw.forget();
        self.pending_kept_pw = None;
        if let Some(obs) = self.share_observer.take() {
            obs.forbid_lending();
        }
        self.clear_share_state();
        if let Ok(mut c) = self.capture.lock() {
            drop(c.take());
        }
        self.cancel_auto_reconnect(cx);
        cx.emit(SshEvent::TitleChanged);
        cx.notify();
    }

    /// Remove the offer (if any) and tell the root, so a queued save and the Unlock dialog opened
    /// for it do not outlive it.
    fn drop_offer(&mut self, cx: &mut Context<Self>) {
        if self.offer.take().is_some() {
            cx.emit(SshEvent::OfferGone);
            cx.notify();
        }
    }

    /// Hold the password of a quick-connect login (a lease: gone when the vault locks) until the
    /// offer lifetime has passed, bound to `dest` so a later retarget can never offer it elsewhere.
    fn keep_quick_secret(&mut self, dest: Destination, secret: Secret, cx: &mut Context<Self>) {
        let Some(svc) = crate::app::services(cx) else {
            return;
        };
        let lease = svc.store().lease(svc.store().lock_token(), secret);
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(offer_lifetime()).await;
            let _ = this.update(cx, |v, _| v.quick_secret = None);
        });
        self.quick_secret = Some((dest, lease, timer));
    }

    /// The user saved a bookmark for the place this quick-connect tab went to: the tab belongs to
    /// it from now on (reconnects count as its uses), and a password typed for this login is offered
    /// for the vault through the ordinary "Save password" bar, for exactly this host, port and user.
    pub fn adopt_bookmark(&mut self, id: String, saved: Destination, cx: &mut Context<Self>) {
        if self.start.bookmark_id.is_some() || self.down_state.edited() || self.start.private {
            return;
        }
        let login = self.current_target();
        self.start.bookmark_id = Some(id.clone());
        let pin_key = self.current_pin_host_key();
        if let Some((_, f)) = &self.files {
            f.update(cx, |f, cx| f.set_pin_host_key(pin_key, cx));
        }
        let quick = self
            .quick_secret
            .take()
            .and_then(|(dest, lease, _)| lease.with(|s| s.clone()).map(|secret| (dest, secret)));
        // The password was typed for `dest`: it is offered only when the saved bookmark matches
        // both the current login and the exact destination the password authenticated against.
        if offer_matches_login(&saved, &login) {
            self.start.destination = Some(login.clone());
            if self.active_share_key.is_some() {
                let auth_material = SavedSecrets::default().auth_material_for_bookmark(Some(&id));
                let mut opts = self.start.opts.clone();
                opts.target.ask_user = false;
                self.active_share_key = SshShareKey::from_options(&opts, &auth_material);
            }
            if let Some((secret_dest, secret)) = quick
                && offer_matches_login(&saved, &secret_dest)
            {
                self.set_offer(secret, secret_dest, cx);
            }
        }
        cx.notify();
    }

    /// Is there an offer at all (alive or not)?
    pub fn has_offer(&self) -> bool {
        self.offer.is_some()
    }

    fn set_offer(&mut self, secret: Secret, dest: Destination, cx: &mut Context<Self>) {
        let Some(svc) = crate::app::services(cx) else {
            return;
        };
        let lease = svc.store().lease(svc.store().lock_token(), secret);
        self.offer = Some(SaveOffer {
            secret: lease,
            dest,
            state: OfferState::Showing,
            details_open: false,
            _timer: self.offer_timer(cx),
        });
        cx.notify();
    }

    /// One countdown. When it fires while a save is under way the offer is kept and the countdown
    /// starts over, so the unlock dialog never loses the offer to the clock.
    fn offer_timer(&self, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(offer_lifetime()).await;
                let Ok(done) = this.update(cx, |v, cx| {
                    let saving = v
                        .offer
                        .as_ref()
                        .is_some_and(|o| o.state != OfferState::Showing);
                    if offer_expires(saving) {
                        v.drop_offer(cx);
                    }
                    v.offer.is_none()
                }) else {
                    return;
                };
                if done {
                    return;
                }
            }
        })
    }

    /// The offer, if it is still alive (the vault has not been locked since it was made).
    fn live_offer(&self) -> Option<&SaveOffer> {
        self.offer.as_ref().filter(|o| o.secret.is_live())
    }

    /// Bookmark and destination of the open offer (the root withdraws it when the bookmark moves).
    pub fn offer_target(&self) -> Option<(String, Destination)> {
        let o = self.live_offer()?;
        Some((self.start.bookmark_id.clone()?, o.dest.clone()))
    }

    /// Ask the root to save the offered password. Safe to call again after an unlock.
    pub fn accept_offer(&mut self, cx: &mut Context<Self>) {
        let Some(o) = self.offer.as_mut() else { return };
        let Some(secret) = o.secret.with(|s| s.clone()) else {
            self.drop_offer(cx);
            return;
        };
        o.state = OfferState::Saving;
        let dest = o.dest.clone();
        cx.emit(SshEvent::SavePassword { secret, dest });
        cx.notify();
    }

    pub fn offer_result(&mut self, r: OfferResult, cx: &mut Context<Self>) {
        match r {
            OfferResult::Saved | OfferResult::Moved | OfferResult::Unavailable => {
                self.drop_offer(cx)
            }
            OfferResult::WaitingForUnlock => {
                if let Some(o) = self.offer.as_mut() {
                    o.state = OfferState::WaitingForUnlock;
                }
            }
            OfferResult::Failed | OfferResult::UnlockCancelled => {
                // Back to a plain offer with a full countdown: the clock was paused while the save
                // or the unlock dialog was open, and it must not resume in the middle of a cycle.
                let timer = self.offer_timer(cx);
                if let Some(o) = self.offer.as_mut() {
                    o.state = OfferState::Showing;
                    o._timer = timer;
                }
            }
        }
        cx.notify();
    }

    fn dismiss_offer(&mut self, cx: &mut Context<Self>) {
        self.drop_offer(cx);
    }

    /// New font, theme, scrollback and cursor settings for this tab.
    pub fn apply(
        &mut self,
        settings: &TermSettings,
        theme: Arc<Theme>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings = settings.clone();
        self.theme = theme.clone();
        if let Some(t) = &self.term {
            let s = settings.clone();
            t.update(cx, |t, cx| t.apply(&s, theme, window, cx));
        }
        self.sync_metrics_poller(cx);
        cx.notify();
    }

    /// Live SSH connection handle for `KeygenDialog`'s `"Install on active SSH host..."` button.
    pub fn active_connection(&self) -> Option<(String, std::sync::Weak<SshConnection>)> {
        if !matches!(self.state, State::Running) || self.files_mode {
            return None;
        }
        let weak = self.conn.clone()?;
        let live = weak.upgrade()?;
        if live.is_closed() {
            return None;
        }
        Some((self.start.label.clone(), weak))
    }

    /// Update whether this SSH pane is currently visible on screen. Hidden panes pause their
    /// `/proc` metrics poller while keeping the last cached reading.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        self.sync_metrics_poller(cx);
    }

    fn want_metrics_poller(&self) -> bool {
        self.visible
            && self.settings.ssh_resource_bar
            && matches!(self.state, State::Running)
            && !self.files_mode
            && !self.start.private
            && !self.metrics_unsupported
            && self
                .conn
                .as_ref()
                .and_then(|w| w.upgrade())
                .is_some_and(|c| !c.is_closed())
    }

    fn sync_metrics_poller(&mut self, cx: &mut Context<Self>) {
        let want = self.want_metrics_poller();
        if !want {
            self._metrics = None;
            if !self.settings.ssh_resource_bar {
                self.metrics = None;
            }
            return;
        }
        if self._metrics.is_some() {
            return;
        }
        let Some(conn) = self.conn.clone() else {
            return;
        };
        let Some(tx) = self.msg_tx.clone() else {
            return;
        };
        let spawned = runtime::spawn(async move {
            use nekoterm_core::ssh::metrics::{self, CpuSample};
            let mut prev_cpu: Option<CpuSample> = None;
            let mut consecutive_failures = 0u32;
            loop {
                let Some(live) = conn.upgrade() else {
                    break;
                };
                if live.is_closed() {
                    break;
                }
                match metrics::probe_connection(&live, prev_cpu).await {
                    Ok(reading) => {
                        consecutive_failures = 0;
                        prev_cpu = Some(reading.cpu_sample);
                        if tx.unbounded_send(UiMsg::Metrics(reading.metrics)).is_err() {
                            break;
                        }
                    }
                    Err(ref e) => match next_metric_failure_count(consecutive_failures, e) {
                        Some(next) => consecutive_failures = next,
                        None => {
                            let _ = tx.unbounded_send(UiMsg::MetricsUnsupported);
                            break;
                        }
                    },
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
        });
        if let Ok(h) = spawned {
            self._metrics = Some(AbortOnDrop(h));
        }
        let _ = cx;
    }

    /// The logging settings for the next session of this tab (a reconnect). The running log stays.
    pub fn set_log_spec(&mut self, spec: Option<crate::streams::logging::LogSpec>) {
        self.settings.log = spec;
    }

    fn push_log(&mut self, l: LogLine) {
        if self.log.len() >= MAX_LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(l);
    }

    fn log_ours(&mut self, text: impl Into<String>) {
        self.push_log(LogLine {
            text: text.into(),
            kind: LogKind::Ours,
        });
    }

    pub fn terminal_view(&self) -> Option<Entity<TerminalView>> {
        self.shown_term().cloned()
    }

    pub fn is_observe(&self) -> bool {
        self.observe
    }

    pub fn set_observe(&mut self, on: bool, cx: &mut Context<Self>) {
        self.observe = on;
        if let Some(tv) = &self.term {
            tv.update(cx, |v, cx| v.set_observe(on, cx));
        }
        cx.notify();
    }

    pub fn set_prod_firewall(
        &mut self,
        active: bool,
        custom_rules: Arc<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        self.prod_firewall = active;
        self.prod_custom_rules = custom_rules.clone();
        if let Some(tv) = &self.term {
            tv.update(cx, |v, _| v.set_prod_firewall(active, custom_rules));
        }
    }

    pub fn title(&self, cx: &App) -> String {
        use crate::ui::display::title_text;
        if self.files_mode {
            return match &self.files {
                Some((_, f)) => f.read(cx).title(),
                None => format!("Files \u{2014} {}", title_text(&self.start.label, "ssh")),
            };
        }
        match self.shown_term() {
            Some(t) => t.read(cx).title.clone(),
            None => title_text(&self.start.label, "ssh"),
        }
    }

    /// This tab was retargeted by "Edit and retry": it is connected somewhere else than the
    /// bookmark or address it was opened from.
    pub fn is_edited(&self) -> bool {
        self.down_state.edited()
    }

    /// What this tab was last pointed at, as a label ("user@host"). Differs from the label it was
    /// opened with only after an edited retry.
    pub fn current_label(&self) -> String {
        self.start.label.clone()
    }

    /// The user name was typed in this pane (the target did not say who to log in as): the tab is
    /// named "user@host" from then on.
    pub fn has_typed_user(&self) -> bool {
        self.start.typed_user
    }

    /// The typed user name and the host and port it logged in to, for a split to the same host
    /// (`SshStart::reuse_typed_user`). None when no name was typed here.
    pub fn typed_user(&self) -> Option<(&str, &str, u16)> {
        let t = &self.start.opts.target;
        self.start
            .typed_user
            .then_some((t.user.as_str(), t.host.as_str(), t.port))
    }

    /// See [`SshStart::keyed_address`].
    pub fn keyed_address(&self) -> Option<&str> {
        self.start.keyed_address.as_deref()
    }

    /// What this pane connects with.
    pub fn options(&self) -> &ConnectOptions {
        &self.start.opts
    }

    /// This view is a Files pane (it keeps that kind through reconnects).
    pub fn is_files(&self) -> bool {
        self.files_mode
    }

    /// Where this pane goes, when that is known: not while it still has to ask which user to log
    /// in as. What a saved, labelled place is matched against (`env_source`).
    pub fn known_destination(&self) -> Option<Destination> {
        let t = &self.start.opts.target;
        (!t.ask_user && !t.user.is_empty()).then(|| self.current_target())
    }

    /// Current canonical SSH connection destination (`user@host:port`).
    pub fn current_destination(&self) -> Destination {
        self.current_target()
    }

    fn current_target(&self) -> Destination {
        let t = &self.start.opts.target;
        Destination::new(&t.host, t.port, &t.user)
    }

    /// Which host this pane is for, as the Files toggle compares hosts: its bookmark (unless
    /// retargeted via "Edit and retry"), or else its connection target (user, host, port).
    pub fn host_key(&self) -> crate::files_toggle::HostKey {
        host_key_for(&self.start, self.down_state.edited())
    }

    /// Zero-allocation check whether `self.host_key() == *expected`.
    pub fn host_key_matches(&self, expected: &crate::files_toggle::HostKey) -> bool {
        let edited = self.down_state.edited();
        match (&self.start.bookmark_id, expected) {
            (Some(b), crate::files_toggle::HostKey::Bookmark(eb)) if !edited => b == eb,
            (
                None,
                crate::files_toggle::HostKey::Target {
                    user,
                    host,
                    port,
                    private,
                },
            ) => {
                self.start.opts.target.user == *user
                    && self.start.opts.target.host == *host
                    && self.start.opts.target.port == *port
                    && self.start.private == *private
            }
            (
                Some(_),
                crate::files_toggle::HostKey::Target {
                    user,
                    host,
                    port,
                    private,
                },
            ) if edited => {
                self.start.opts.target.user == *user
                    && self.start.opts.target.host == *host
                    && self.start.opts.target.port == *port
                    && self.start.private == *private
            }
            _ => false,
        }
    }

    /// What this pane is connected as now (see [`ConnectionIdentity`]).
    pub fn connection_identity(&self) -> ConnectionIdentity {
        self.start.connection_identity()
    }

    /// Every way this pane's server is written, for an export that leaves the host out.
    pub(crate) fn flight_hosts(&self) -> Vec<String> {
        let t = &self.start.opts.target;
        let mut out = vec![t.host.clone(), self.start.label.clone()];
        out.extend(self.start.opts.jumps.iter().map(|j| j.host.clone()));
        out.extend(self.flight_peer_ip());
        out
    }

    /// The address the server answered on, when this side connected to it itself.
    pub(crate) fn flight_peer_ip(&self) -> Option<String> {
        if let Some(l) = &self.link {
            return Some(l.addr.ip().to_string());
        }
        let live = self.ssh_conn.as_ref()?;
        let conn = live.conn.upgrade_ssh_connection()?;
        conn.peer_ip().map(|ip| ip.to_string())
    }

    /// Whether `connection` (`user@host:port`) is this pane's server.
    pub(crate) fn flight_connection_matches(&self, connection: &str) -> bool {
        let t = &self.start.opts.target;
        let want = crate::files::edit::connection_text("", &t.host, t.port);
        let want = want.rsplit_once('@').map_or(want.as_str(), |(_, w)| w);
        connection
            .rsplit_once('@')
            .map_or(connection, |(_, h)| h)
            .eq_ignore_ascii_case(want)
    }

    pub(crate) fn files_destination(&self) -> Option<Destination> {
        self.files
            .as_ref()
            .map(|(d, _)| d.clone())
            .or_else(|| self.files_mode.then(|| self.current_target()))
    }

    pub(crate) fn is_private(&self) -> bool {
        self.start.private
    }

    pub(crate) fn current_pin_host_key(&self) -> Option<String> {
        if self.start.private {
            None
        } else {
            crate::files::pins::pin_host_key_for(&self.host_key())
        }
    }

    /// The window this pane now lives in (told by the root when it adopts or moves the pane). The
    /// file browser inside, now or made later by `attach_files`, waits for that window's dialogs.
    pub fn set_host_window(&mut self, id: gpui::WindowId, cx: &mut Context<Self>) {
        self.host_window = Some(id);
        if let Some((_, f)) = &self.files {
            f.update(cx, |f, _| f.set_host_window(id));
        }
    }

    /// Drain any GPU preview textures collected from a previously dropped `FilesView`.
    pub fn drop_retired_files_images(&mut self, window: &mut Window) {
        for img in self.retired_files_images.drain(..) {
            let _ = window.drop_image(img);
        }
    }

    pub fn files_view(&self) -> Option<Entity<crate::files::FilesView>> {
        self.files.as_ref().map(|(_, f)| f.clone())
    }

    /// The road of the session the browser is attached to (see `route_identity`).
    pub(crate) fn files_route(&self) -> Option<crate::route_identity::RouteIdentity> {
        self.files_route.clone()
    }

    /// True if any terminal-drop uploads are still queued on this view waiting for SFTP attach.
    pub fn has_pending_drop_uploads(&self) -> bool {
        !self.pending_drop_uploads.is_empty()
    }

    /// Close decision for this SSH view's SFTP file browser and any drop uploads still queued
    /// while the SFTP connection is coming up.
    pub fn close_decision(&self, cx: &App) -> crate::files::board::CloseDecision {
        let base = self
            .files
            .as_ref()
            .map(|(_, f)| f.read(cx).close_decision())
            .unwrap_or(crate::files::board::CloseDecision::Close);
        base.with_extra_queued(self.pending_drop_uploads.len())
    }

    /// The latest unmodified working directory reported by the SSH terminal (untrusted OSC 7 / 9;9).
    pub fn terminal_reported_cwd(&self, cx: &App) -> Option<String> {
        self.term.as_ref()?.read(cx).reported_cwd()
    }

    /// The reported folder with the host the report named (untrusted).
    pub fn terminal_reported_dir(&self, cx: &App) -> Option<(Option<String>, String)> {
        self.term.as_ref()?.read(cx).reported_dir()
    }

    /// Queue confirmed terminal-drop file upload(s) on this Files-mode view. Starts immediately if
    /// SFTP is already attached, or queues until `attach_files` runs.
    ///
    /// Refuses the upload (with a notice) if this view's target no longer matches `expected_dest`
    /// or if the per-view queue cap is reached.
    pub fn queue_drop_upload(
        &mut self,
        expected_dest: Destination,
        target_dir: Option<String>,
        paths: Vec<PathBuf>,
        route: crate::transfer_strip::StripRoute,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.files_mode || paths.is_empty() {
            return false;
        }
        if self.current_target() != expected_dest {
            cx.emit(SshEvent::Notice(
                "Upload cancelled: the connection target changed before upload started.".into(),
            ));
            return false;
        }
        if let Some((files_dest, f)) = &self.files {
            if *files_dest != expected_dest {
                cx.emit(SshEvent::Notice(
                    "Upload cancelled: the connection target changed before upload started.".into(),
                ));
                return false;
            }
            let remote = target_dir.map(nekoterm_core::ssh::sftp::RemotePath::from);
            return f.update(cx, |f, cx| {
                f.queue_or_upload_paths(remote, paths, route, cx)
            });
        }
        if matches!(self.state, State::Connecting | State::Authenticating) {
            if self.pending_drop_uploads.len() >= crate::drop_escape::MAX_PENDING_DROP_UPLOADS {
                cx.emit(SshEvent::Notice(
                    "Too many uploads are already queued for this connection.".into(),
                ));
                return false;
            }
            self.pending_drop_uploads.push(PendingSshDropUpload {
                expected_dest,
                target_dir,
                paths,
                route,
            });
            return true;
        }
        cx.emit(SshEvent::Notice(
            "The file transfer connection is down; nothing was uploaded.".into(),
        ));
        false
    }

    /// Queue confirmed terminal-drop upload(s) on a Files-mode view whose reconnect is about to
    /// be requested (including an async bookmark reconnect).
    pub fn queue_drop_upload_for_reconnect(
        &mut self,
        expected_dest: Destination,
        target_dir: Option<String>,
        paths: Vec<PathBuf>,
        route: crate::transfer_strip::StripRoute,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.files_mode || paths.is_empty() {
            return false;
        }
        if self.current_target() != expected_dest {
            cx.emit(SshEvent::Notice(
                "Upload cancelled: the connection target changed before upload started.".into(),
            ));
            return false;
        }
        if self.pending_drop_uploads.len() >= crate::drop_escape::MAX_PENDING_DROP_UPLOADS {
            cx.emit(SshEvent::Notice(
                "Too many uploads are already queued for this connection.".into(),
            ));
            return false;
        }
        self.pending_drop_uploads.push(PendingSshDropUpload {
            expected_dest,
            target_dir,
            paths,
            route,
        });
        true
    }

    /// Drop any uploads waiting for this Files-mode view to connect, notifying the user once.
    pub fn cancel_pending_drop_uploads(&mut self, cx: &mut Context<Self>) {
        if !self.pending_drop_uploads.is_empty() {
            self.pending_drop_uploads.clear();
            cx.emit(SshEvent::Notice(
                "Connection ended before the queued upload could start.".into(),
            ));
        }
    }

    /// The options this view connects with (for opening a Files pane next to a quick-connect tab).
    pub fn start_for_files(&self, sharing_enabled: bool) -> SshStart {
        let mut s = start_for_files_of(
            &self.start,
            self.down_state.edited(),
            self.conn_mode.files_dial_own(),
        );
        if !s.private && !s.force_new_connection && !s.degraded_secrets {
            let auth = SavedSecrets::default().auth_material_for_bookmark(self.bookmark_id());
            let auth = s.external.tag_material(auth, self.bookmark_id());
            s.reuse_lease = self.active_lease_for_files(&s.opts, &auth, sharing_enabled);
        }
        s
    }

    /// The pane's size changed (layout change); a later (re)start begins with it.
    pub fn set_pane_size(&mut self, size: gpui::Size<gpui::Pixels>, cx: &mut Context<Self>) {
        if self.pane_size != Some(size) {
            self.pane_size = Some(size);
            // Whether a question fits the pane may have changed.
            cx.notify();
        }
    }

    fn content_size(&self, window: &Window, cx: &App) -> gpui::Size<gpui::Pixels> {
        self.pane_size
            .or_else(|| cx.try_global::<crate::app::ContentArea>().map(|c| c.0))
            .unwrap_or_else(|| {
                let vp = window.viewport_size();
                gpui::size(
                    vp.width,
                    (vp.height - px(crate::ui::tabs::TAB_BAR_HEIGHT)).max(px(1.0)),
                )
            })
    }

    fn set_state(&mut self, next: State) {
        clear_touch_for_state(&mut self.touch_waiting, &next);
        self.state = next;
    }

    fn start_connect(
        &mut self,
        saved: SavedSecrets,
        kind: StartKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.touch_waiting = None;
        self.pending_kept_pw = None;
        let new_target = matches!(
            kind,
            StartKind::Edited
                | StartKind::Reconnect {
                    target_changed: true
                }
        );
        self.stop_agent_fwd_on_end();
        self.agent_fwd_conn = None;
        self.dropped_conn = None;
        self.forwarding_popover = ForwardingPopover::None;
        self.restart_guard.new_attempt();
        self._auto_reconnect_task = None;
        // The one reset of the down period (and of the auto-reconnect history with it).
        self.down_state
            .reset_for(kind, Some(&mut self.auto_reconnect));
        self.saw_interactive_prompt = false;
        // Dropping the previous terminal/connection releases everything it held. A file browser
        // stays (its listing, selection and transfer queue outlive a reconnect) and is told.
        // Its text is kept for the new session (nothing is kept from a session that never printed),
        // unless the target or privacy changed.
        if new_target {
            self.kept = None;
        } else if let Some(old) = self.term.as_ref().and_then(|t| t.read(cx).carry()) {
            self.kept = Some(old);
        }
        if let Some(old_term) = &self.term {
            old_term.update(cx, |v, cx| {
                let _ = v.cancel_inband_for_close(cx);
                v.drop_gpu_images(window);
            });
        }
        self.term = None;
        self._term_sub = None;
        self._watch = None;
        self.conn = None;
        self.link = None;
        self.forwards_offer = false;
        self._link_tick = None;
        if std::mem::take(&mut self.pending_plain_override) || self.start.plain {
            self.plain_override = true;
        }
        if self.plain_override {
            self.start.resilient = None;
        }
        let resilient = (!self.files_mode)
            .then(|| self.start.resilient.clone())
            .flatten();
        self.metrics = None;
        self.metrics_unsupported = false;
        self._metrics = None;
        let target = self.current_target();
        let dropped_pending =
            drop_mismatched_pending_uploads(&mut self.pending_drop_uploads, &target);
        let mut dropped_files_pending = false;
        if let Some((files_dest, f)) = &self.files {
            if *files_dest != target {
                // Target changed (e.g. "Edit and retry" or bookmark retarget): drop the old
                // browser so its Slot and TransferQueue can never upload to or delete on the new host.
                dropped_files_pending = f.read(cx).has_pending_uploads();
                f.update(cx, |f, _| f.drop_gpu_images(window));
                let note = f.update(cx, |f, _| {
                    f.keep_unsent_before_drop(
                        "The connection target changed: stopped local editing.",
                    )
                });
                if let Some(note) = note {
                    cx.emit(SshEvent::Notice(note));
                }
                self.files = None;
                self._files_sub = None;
            } else {
                let pin_key = self.current_pin_host_key();
                f.update(cx, |f, cx| {
                    f.set_pin_host_key(pin_key, cx);
                    f.set_link(crate::files::Link::Connecting, cx);
                });
            }
        }
        if dropped_pending > 0 || dropped_files_pending {
            cx.emit(SshEvent::Notice(
                "Queued upload was cancelled because the connection target changed.".into(),
            ));
        }
        if let Some(mut p) = self.prompt.take() {
            p.finish(false, cx);
        }
        self.log.clear();
        self.set_state(State::Connecting);
        self.last_method = None;
        self.drop_offer(cx);
        self.quick_secret = None;
        // Fresh capture per attempt so an asynchronously aborting prior connect task can never
        // deposit its typed secret into the new attempt's capture slot.
        self.capture = Arc::new(Mutex::new(TypedCapture::default()));
        self.notices = self
            .start
            .notices
            .iter()
            .map(|n| crate::ui::display::message_text(n))
            .collect();
        if let Some(p) = &resilient
            && let Some(n) = crate::resilient::dropped_notice(
                p.kind,
                self.start.x11.mode != nekoterm_store::model::X11Mode::Off,
                self.start.agent_forwarding.enabled,
            )
        {
            self.notices.push(n);
        }
        let content = self.content_size(window, cx);
        let (cols, rows) = estimate_grid_for(
            window,
            &self.settings.font,
            self.settings.font_size,
            content,
        );
        let mut opts = self.start.opts.clone();
        opts.cols = cols;
        opts.rows = rows;
        if resilient.is_some() {
            opts.forwards.clear();
        }
        // X11: the plan says what is asked for; whether it is forwarded depends on a local display
        // (decided now), and trusted or restricted on the host key (decided after connecting).
        // A Files pane opens no shell, so its connection never forwards X11, whatever the bookmark
        // says: the plan is off (no forwarder, no chip, no trusted question).
        self.halt_x11_on_end();
        // A Mosh or Eternal Terminal session has no SSH connection to forward over.
        let no_forwarding = self.files_mode || resilient.is_some();
        let plan = x11_plan_for(no_forwarding, self.start.x11);
        self.x11 = crate::x11::PaneX11::new(plan);
        self.x11_conn = None;
        self.stop_and_clear_forwards();
        if new_target {
            // Forwards lost on the old target say nothing about the new one.
            self.forward_memory.forget();
        }
        // The roster drops this pane until it is connected again.
        cx.emit(SshEvent::TitleChanged);
        self.x11_waiting = false;
        self.x11.display = crate::x11::display_name();
        // No host key yet and nothing remembered: restricted goes ahead, trusted will ask.
        let before = crate::x11::decide(
            plan.mode,
            crate::x11::platform_reason(),
            self.x11.display.is_some(),
            &[],
            None,
        );
        let forward = matches!(
            before,
            crate::x11::Decision::Restricted | crate::x11::Decision::Ask
        );
        self.x11.outcome = match before {
            crate::x11::Decision::Off => crate::x11::Outcome::Off,
            crate::x11::Decision::NoDisplay => crate::x11::Outcome::NoDisplay,
            crate::x11::Decision::Unsupported(why) => crate::x11::Outcome::Unsupported(why),
            _ => crate::x11::Outcome::Restricted,
        };
        // Restricted until the host key is known; only `x11_set_trusted` (after the answer) changes it.
        opts.forward_x11 = forward;
        opts.forward_x11_trusted = false;
        let want_trusted = before == crate::x11::Decision::Ask;

        // SSH agent forwarding: never forwarded unless enabled by bookmark and confirmed after the
        // host key is verified. Files panes never forward agent.
        let agent_plan = agent_fwd_plan_for(no_forwarding, self.start.agent_forwarding);
        self.agent_fwd = crate::agent_fwd::PaneAgentFwd::new(agent_plan);
        self.agent_fwd_conn = None;
        self.agent_fwd_waiting = false;
        opts.forward_agent = false;
        let agent_endpoint = if agent_plan.enabled {
            let ep_res = crate::agent_fwd::endpoint_available(opts.target.agent_socket.as_deref());
            match crate::agent_fwd::decide(agent_plan.enabled, ep_res.is_ok(), &[], None) {
                crate::agent_fwd::Decision::Ask | crate::agent_fwd::Decision::Allowed => {
                    if let Ok(ep) = ep_res {
                        self.agent_fwd.endpoint = Some(ep.clone());
                        Some(ep)
                    } else {
                        None
                    }
                }
                crate::agent_fwd::Decision::NoAgent => {
                    self.agent_fwd.outcome = crate::agent_fwd::Outcome::NoAgent;
                    self.agent_fwd.no_agent_reason = ep_res.err();
                    None
                }
                crate::agent_fwd::Decision::Off => None,
            }
        } else {
            None
        };

        let host_label = format!("{}:{}", opts.target.host, opts.target.port);
        let server_host = crate::ui::display::title_text(&opts.target.host, "the host");
        let title = self.start.label.clone();
        let agent_title = title.clone();
        let agent_host_label = host_label.clone();
        let post_login = self.start.post_login.clone();
        let files_mode = self.files_mode;
        let detect_inband = self.settings.inband_transfers;
        let tmux_mode = self.settings.tmux_cc_mode;
        let (tx, mut rx) = mpsc::unbounded::<UiMsg>();
        self.msg_tx = Some(tx.clone());
        let sharing_enabled = crate::app::settings(cx).ssh_connection_sharing;
        let pool = self.pool.clone();
        let reuse_lease = self.start.reuse_lease.take();
        // A Files pane that borrows a forwarding tab's connection is on a connection that carries a
        // grant, though it forwards nothing itself: it must not hand it on to a split.
        let borrowed_forwarding = reuse_lease
            .as_ref()
            .is_some_and(|l| l.conn().carries_forwarding());
        let force_new = std::mem::take(&mut self.start.force_new_connection)
            || matches!(
                self.conn_mode,
                ConnMode::Independent(crate::conn_mode::OwnReason::Fresh)
            );
        if force_new || self.down_state.edited() {
            self.detach_from_pool();
        } else {
            self.clear_share_state();
        }
        let attempt_lock_gen = self.lock_gen;
        self.share_attempt = self.share_attempt.wrapping_add(1);
        let attempt = self.share_attempt;
        let pool_epoch = pool.as_ref().map(|p| p.epoch());
        let temporary_profile = self.temporary_profile;
        let private_session = self.start.private;
        let degraded_secrets = self.start.degraded_secrets;
        let auth_material = self.start.external.tag_material(
            saved.auth_material_for_bookmark(self.bookmark_id()),
            self.bookmark_id(),
        );
        let ext_tx = tx.clone();
        self.ext_line = None;
        let unattended = std::mem::take(&mut self.start.ext_unattended);
        self.ext = crate::app::services(cx)
            .and_then(|svc| {
                Attempt::new(&svc, &self.start.external, unattended, move |e| {
                    let _ = ext_tx.unbounded_send(UiMsg::Ext(e));
                })
            })
            .map(|a| {
                let cancel = a.canceller();
                (a, cancel)
            });
        let ext_attempt = self.ext.as_ref().map(|(a, _)| a.clone());
        let saved_stale = saved.is_stale();
        // The password kept for this tab answers the question for this very destination. Added
        // after the sharing identity above is made, so keeping it changes nothing about who shares.
        let mut saved = saved;
        let target_hop = self.start.opts.jumps.len();
        let login = self.current_target();
        self.kept_applied = if self.password_from_manager(target_hop) {
            // The manager is asked first, each time: one typed before the bookmark got its
            // reference must not stand in for it.
            self.kept_pw.forget();
            false
        } else {
            self.kept_pw.apply(&login, target_hop, &mut saved)
        };
        self.waiting_for = None;
        let has_agent_fwd = agent_endpoint.is_some();
        // Decided once for this attempt; every later question about sharing reads it.
        let mode = ConnMode::decide(&ModeInputs {
            sharing_enabled,
            temporary_profile,
            private_session,
            degraded_secrets,
            fresh: force_new,
            edited: self.down_state.edited(),
            stale_secrets: saved_stale,
            forwarding: attempt_forwards(files_mode, forward || has_agent_fwd, borrowed_forwarding),
        });
        self.conn_mode = mode;
        let allow_lending = mode.lends_to_files();
        // A Files pane may borrow a forwarding tab's connection; a plain split only a plain one.
        let reuse_ok = if files_mode {
            mode.lends_to_files()
        } else {
            mode.lends_to_split()
        };
        // A split or Files pane opened from this tab takes the tab's own connection: not news.
        let borrowed_from_own_tab =
            reuse_ok && reuse_lease.as_ref().is_some_and(|l| !l.is_closed());
        // Automatic cross-tab connection pooling applies to saved bookmarks so opening an
        // unbookmarked Quick Connect tab never silently reuses another tab's session or stalls
        // behind an unanswered background host-key prompt. Splits and Files opened from a live
        // Quick Connect pane still multiplex via explicit `reuse_lease` below.
        let can_pool = mode.pools(self.bookmark_id().is_some());
        let initial_share_key = if allow_lending {
            SshShareKey::from_options(&opts, &auth_material)
        } else {
            None
        };
        let capture_check = self.capture.clone();
        let inner: Arc<dyn Prompter> = Arc::new(GuiPrompter { tx: tx.clone() });
        let prompter = Arc::new(
            SavedSecretsPrompter::new(
                inner,
                saved,
                self.capture.clone(),
                crate::connect::prompter::password_hops(&opts),
            )
            .with_external(ext_attempt),
        );
        let spawned = runtime::spawn(async move {
            let acquire_lease = async {
                if reuse_ok
                    && let Some(lease) = reuse_lease
                    && !lease.is_closed()
                {
                    let key = initial_share_key.clone().or_else(|| lease.key().cloned());
                    return Ok::<_, SshError>((lease, true, key));
                }
                if can_pool && let (Some(pool), Some(key)) = (&pool, initial_share_key.clone()) {
                    let opts_c = opts.clone();
                    let prompter_c = prompter.clone();
                    let tx_wait = tx.clone();
                    let capture_pred = capture_check.clone();
                    let acq = pool
                        .acquire_or_connect_with_wait_if(
                            key.clone(),
                            move || async move { SshConnection::connect(&opts_c, prompter_c).await },
                            || {
                                let _ = tx_wait.unbounded_send(UiMsg::Status(
                                    "Waiting for an in-progress SSH connection...".into(),
                                ));
                            },
                            move |_| !saved_password_was_refused(&capture_pred),
                        )
                        .await?;
                    // If a saved password was refused and the user authenticated with a different
                    // interactive password, `should_pool` kept the connection unpooled.
                    let saved_refused = acq.status == AcquireStatus::Connected
                        && saved_password_was_refused(&capture_check);
                    if saved_refused || !acq.lease.is_pooled() {
                        return Ok((acq.lease, false, None));
                    }
                    let reused = acq.status == AcquireStatus::Reused;
                    return Ok((acq.lease, reused, Some(key)));
                }
                let conn = Arc::new(SshConnection::connect(&opts, prompter.clone()).await?);
                // If quick-connect asked for a username interactively (`ask_user`), compute the
                // resolved key so subsequent splits/Files from this pane can reuse the lease
                // (and register in the pool only when `can_pool` is enabled). Clear `share_key` if
                // a saved password was refused so nothing lends under the stale credential key.
                let refused = saved_password_was_refused(&capture_check);
                let mut share_key = if refused { None } else { initial_share_key };
                if allow_lending
                    && !refused
                    && opts.target.ask_user
                    && opts.jumps.iter().all(|j| !j.ask_user)
                {
                    let mut resolved = opts.clone();
                    resolved.target.user = conn.user().to_string();
                    resolved.target.ask_user = false;
                    if let Some(key) = SshShareKey::from_options(&resolved, &auth_material) {
                        if can_pool
                            && let Some(pool) = &pool
                            && let Some(expected_epoch) = pool_epoch
                        {
                            let lease = pool.register_if_epoch(expected_epoch, key.clone(), conn);
                            let key_out = lease.is_pooled().then_some(key);
                            return Ok((lease, false, key_out));
                        }
                        share_key = Some(key);
                    }
                }
                Ok((SharedSshLease::unpooled(conn), false, share_key))
            };
            if files_mode {
                let r = async {
                    let (lease, reused, share_key) = acquire_lease.await?;
                    // Counted as a user of the connection from here, before its channel opens: a
                    // neighbour closing meanwhile must not find itself the last one.
                    let early = lease.conn().hold_for_pane();
                    let early_id = lease.conn().id();
                    let opts_retry = opts.clone();
                    let prompter_retry = prompter.clone();
                    let (
                        (conn, sftp, loss_rx, conn_id, host_key_fp, host_key_known),
                        reused,
                        share_key,
                        observer,
                        count_rx,
                        failures,
                    ) = open_with_stale_retry(
                        lease,
                        reused,
                        share_key,
                        allow_lending,
                        |l| async move {
                            let conn = l.conn().clone();
                            let loss_rx = l.subscribe_loss();
                            let conn_id = conn.id();
                            let host_key_fp = conn.host_key_fingerprint().map(str::to_string);
                            let host_key_known = conn.host_key_was_known();
                            let sftp = l
                                .into_open_sftp(SftpOptions::default())
                                .await
                                .map_err(map_sftp_error)?;
                            Ok((conn, sftp, loss_rx, conn_id, host_key_fp, host_key_known))
                        },
                        || async move {
                            Ok(Arc::new(
                                SshConnection::connect(&opts_retry, prompter_retry).await?,
                            ))
                        },
                    )
                    .await?;
                    let hold = keep_hold(early, early_id, conn_id, || conn.hold_for_pane());
                    let weak_conn = Arc::downgrade(&conn);
                    drop(conn);
                    let _ = tx.unbounded_send(UiMsg::ShareReady(Box::new(ShareReadyInfo {
                        key: share_key,
                        observer,
                        count_rx,
                        reused: crate::share_chip::told_reused(reused, borrowed_from_own_tab),
                        lock_gen: attempt_lock_gen,
                        attempt,
                        pool_epoch,
                    })));
                    Ok::<_, SshError>((
                        Box::new(FilesReady {
                            conn: weak_conn,
                            sftp,
                            loss_rx,
                            hold,
                            host_key_fingerprint: host_key_fp,
                            host_key_was_known: host_key_known,
                        }),
                        failures,
                    ))
                }
                .await;
                let _ = tx.unbounded_send(match r {
                    Ok((ready, f)) => UiMsg::FilesConnected(Ok(ready), f),
                    Err(e) => UiMsg::FilesConnected(Err(e), Vec::new()),
                });
                return;
            }
            if let Some(plan) = resilient {
                use crate::resilient::{OpenError, Request, open};
                let r = async {
                    let (lease, reused, _) = acquire_lease.await.map_err(OpenError::Ssh)?;
                    let _ = tx.unbounded_send(UiMsg::Status(format!(
                        "Starting {} on {server_host}...",
                        crate::resilient::name(plan.kind)
                    )));
                    let request = || Request {
                        plan: &plan,
                        opts: &opts,
                        post_login: post_login.as_deref(),
                        detect_inband,
                        tmux_mode,
                    };
                    match open(lease, request()).await {
                        // A borrowed connection that had gone away: once more on a new one.
                        Err(OpenError::Ssh(e)) if reused && !matches!(e, SshError::Cancelled) => {
                            let conn = SshConnection::connect(&opts, prompter.clone())
                                .await
                                .map_err(OpenError::Ssh)?;
                            open(SharedSshLease::unpooled(Arc::new(conn)), request()).await
                        }
                        r => r,
                    }
                }
                .await;
                let _ = tx.unbounded_send(match r {
                    Ok(opened) => UiMsg::Started(Ok(Box::new(opened)), cols, rows),
                    Err(OpenError::Other(reason)) => UiMsg::Started(Err(reason), cols, rows),
                    Err(OpenError::Ssh(e)) => UiMsg::Connected(Err(e), cols, rows, Vec::new()),
                });
                return;
            }
            let r = async {
                let (lease, reused, share_key) = acquire_lease.await?;
                // Counted as a user of the connection before its channel opens (see the Files path).
                let early = lease.conn().hold_for_pane();
                let early_id = lease.conn().id();
                if forward {
                    let conn = lease.conn().clone();
                    // Subscribed before the shell opens, so the request itself is seen.
                    let events = conn.x11_events();
                    let outcome = if want_trusted {
                        match conn.host_key_fingerprint() {
                            // Trusted is never used without a host key to bind the answer to.
                            None => crate::x11::Outcome::RestrictedThisTime,
                            Some(key) => {
                                let (reply, answer) = oneshot::channel();
                                let ask = crate::x11::AskRequest {
                                    key: key.to_string(),
                                    title,
                                    label: host_label,
                                    reply: crate::x11::AskReply::new(reply),
                                };
                                if tx.unbounded_send(UiMsg::X11Ask(ask)).is_err() {
                                    return Err(SshError::Cancelled);
                                }
                                match answer.await {
                                    Ok(crate::x11::Answer::TrustedRemembered)
                                    | Ok(crate::x11::Answer::TrustedAllowed)
                                        if !conn.x11_set_trusted(true) =>
                                    {
                                        // Too late to change the mode (cannot happen before the
                                        // first shell): stay restricted.
                                        crate::x11::Outcome::RestrictedThisTime
                                    }
                                    Ok(crate::x11::Answer::TrustedRemembered) => {
                                        crate::x11::Outcome::TrustedRemembered
                                    }
                                    Ok(crate::x11::Answer::TrustedAllowed) => {
                                        crate::x11::Outcome::TrustedAllowed
                                    }
                                    Ok(crate::x11::Answer::RestrictedThisTime) => {
                                        crate::x11::Outcome::RestrictedThisTime
                                    }
                                    Ok(crate::x11::Answer::Cancel) | Err(_) => {
                                        return Err(SshError::Cancelled);
                                    }
                                }
                            }
                        }
                    } else {
                        crate::x11::Outcome::Restricted
                    };
                    let _ = tx.unbounded_send(UiMsg::X11Decided(outcome, Arc::downgrade(&conn)));
                    if let Some(events) = events {
                        spawn_x11_pump(Arc::downgrade(&conn), events, tx.clone());
                    }
                }
                if let Some(endpoint) = agent_endpoint {
                    let conn = lease.conn().clone();
                    // Before any Files pane can borrow it: from here on this connection is one that
                    // carries (or is about to carry) the agent.
                    conn.reserve_forwarding();
                    let events = conn.agent_forward_events();
                    let outcome = match conn.host_key_fingerprint() {
                        // Never enable agent forwarding without a verified host key to bind to.
                        None => crate::agent_fwd::Outcome::Skipped,
                        Some(key) => {
                            let (reply, answer) = oneshot::channel();
                            let ask = crate::agent_fwd::AskRequest {
                                key: key.to_string(),
                                title: agent_title,
                                label: agent_host_label,
                                endpoint,
                                reply: crate::agent_fwd::AskReply::new(reply),
                            };
                            if tx.unbounded_send(UiMsg::AgentFwdAsk(ask)).is_err() {
                                return Err(SshError::Cancelled);
                            }
                            match answer.await {
                                // `enable_agent_forward` is refused only on a connection the pool shares or
                                // after Stop. A forwarding tab never pools (`ConnMode`) and never reuses a
                                // lease, so the shared case cannot reach here; if it ever did, the outcome is
                                // `Skipped` and the tab shows forwarding as skipped, never as on.
                                Ok(crate::agent_fwd::Answer::Remembered) => {
                                    if conn.enable_agent_forward() {
                                        crate::agent_fwd::Outcome::Remembered
                                    } else {
                                        crate::agent_fwd::Outcome::Skipped
                                    }
                                }
                                Ok(crate::agent_fwd::Answer::AllowOnce) => {
                                    if conn.enable_agent_forward() {
                                        crate::agent_fwd::Outcome::AllowOnce
                                    } else {
                                        crate::agent_fwd::Outcome::Skipped
                                    }
                                }
                                Ok(crate::agent_fwd::Answer::RememberForHost) => {
                                    if conn.enable_agent_forward() {
                                        crate::agent_fwd::Outcome::RememberForHost
                                    } else {
                                        crate::agent_fwd::Outcome::Skipped
                                    }
                                }
                                Ok(crate::agent_fwd::Answer::SkipForwarding) => {
                                    crate::agent_fwd::Outcome::Skipped
                                }
                                Ok(crate::agent_fwd::Answer::Cancel) | Err(_) => {
                                    return Err(SshError::Cancelled);
                                }
                            }
                        }
                    };
                    let status = conn.agent_forward_status();
                    let _ = tx.unbounded_send(UiMsg::AgentFwdDecided(
                        outcome,
                        Arc::downgrade(&conn),
                        Box::new(status),
                    ));
                    if outcome.is_forwarding() {
                        spawn_agent_fwd_pump(Arc::downgrade(&conn), events, tx.clone());
                    }
                }
                let shell_opts = ShellOptions {
                    pty: true,
                    term: opts.term.clone(),
                    cols,
                    rows,
                    env: opts.env.clone(),
                    command: opts.startup_command.clone(),
                };
                let opts_retry = opts.clone();
                let prompter_retry = prompter.clone();
                let ((conn, c), reused, share_key, observer, count_rx, failures) =
                    open_with_stale_retry(
                        lease,
                        reused,
                        share_key,
                        allow_lending,
                        |l| {
                            let shell_opts = shell_opts.clone();
                            async move {
                                let conn = l.conn().clone();
                                let c = ssh_session::open_leased(
                                    l,
                                    &shell_opts,
                                    detect_inband,
                                    tmux_mode,
                                )
                                .await?;
                                Ok((conn, c))
                            }
                        },
                        || async move {
                            Ok(Arc::new(
                                SshConnection::connect(&opts_retry, prompter_retry).await?,
                            ))
                        },
                    )
                    .await?;
                let hold = keep_hold(early, early_id, conn.id(), || conn.hold_for_pane());
                let _ = tx.unbounded_send(UiMsg::ShareReady(Box::new(ShareReadyInfo {
                    key: share_key,
                    observer,
                    count_rx,
                    reused: crate::share_chip::told_reused(reused, borrowed_from_own_tab),
                    lock_gen: attempt_lock_gen,
                    attempt,
                    pool_epoch,
                })));
                if let Some(p) = &post_login {
                    c.session.write(p.as_bytes());
                }
                Ok::<_, SshError>(((c, Arc::downgrade(&conn), hold), failures))
            }
            .await;
            let msg = match r {
                Ok((pair, f)) => UiMsg::Connected(Ok(pair), cols, rows, f),
                Err(e) => UiMsg::Connected(Err(e), cols, rows, Vec::new()),
            };
            let _ = tx.unbounded_send(msg);
        });
        match spawned {
            Ok(h) => self._connect = Some(AbortOnDrop(h)),
            Err(e) => {
                self.set_state(State::Failed(Reason::Other(e.to_string())));
                self.cancel_pending_drop_uploads(cx);
                cx.emit(SshEvent::ConnectFailed);
            }
        }
        self._pump = Some(cx.spawn(async move |this, cx| {
            while let Some(m) = rx.next().await {
                if this.update(cx, |v, cx| v.on_msg(m, cx)).is_err() {
                    break;
                }
            }
        }));
        cx.emit(SshEvent::WantsFocus);
        cx.notify();
    }

    fn make_prompt(&mut self, req: PromptReq, cx: &mut Context<Self>) {
        // An interactive prompt is mutually exclusive with a pending security-key touch banner.
        self.touch_waiting = None;
        // The kept password went out and the server asks again: it was refused, so forget it.
        let refused = self.capture.lock().is_ok_and(|c| c.saved_password_refused);
        self.kept_pw.forget_if_refused(refused);
        #[cfg(feature = "test-hooks")]
        {
            let kind = match &req {
                PromptReq::Password { .. } => "password",
                PromptReq::Passphrase { .. } => "passphrase",
                PromptReq::Kbd { .. } => "kbd_interactive",
                PromptReq::Unknown { .. } => "host_key",
                PromptReq::Changed { .. } => "host_key_changed",
                PromptReq::User { .. } => "username",
            };
            eprintln!("E2E_EVENT ssh_prompt kind={kind}");
        }
        if matches!(
            req,
            PromptReq::Password { .. }
                | PromptReq::Passphrase { .. }
                | PromptReq::Kbd { .. }
                | PromptReq::User { .. }
        ) {
            self.saw_interactive_prompt = true;
        }
        // A host key (new, or changed) is a two-button question, Trust and Cancel: no text field.
        let host_key = match &req {
            PromptReq::Unknown { info, .. } => Some(host_key_question(false, info.session_only)),
            PromptReq::Changed { info, .. } => Some(host_key_question(true, info.session_only)),
            _ => None,
        };
        let n = match &req {
            _ if host_key.is_some() => 0,
            PromptReq::Kbd { req, .. } => req.prompts.len().max(1),
            _ => 1,
        };
        let mut fields = Vec::new();
        let mut subs = Vec::new();
        for i in 0..n {
            let masked = field_masked(&req, i);
            let f = cx.new(|cx| {
                let t = TextField::new(shared_id(i), cx);
                let t = match &req {
                    // The local account name is the hint: Enter on an empty box takes it.
                    PromptReq::User { req, .. } => t.placeholder(req.suggestion.clone()),
                    _ => t,
                };
                if masked { t.masked() } else { t }
            });
            subs.push(
                cx.subscribe(&f, move |this, _f, ev: &FieldEvent, cx| match ev {
                    FieldEvent::Submit => this.submit_prompt(cx),
                    FieldEvent::Cancel => this.cancel_prompt(cx),
                    FieldEvent::Changed => {
                        if let Some(p) = this.prompt.as_mut() {
                            p.note = None;
                        }
                    }
                }),
            );
            fields.push(f);
        }
        let lookup = self.lookup_line_for(&req);
        if lookup.is_some() {
            // Said with this question, and nowhere else.
            self.ext_line = None;
        }
        let keep_method = keep_offered_method(&req).filter(|_| {
            // A password manager's entry answers this question: nothing typed is kept for it.
            !self.password_from_manager(self.start.opts.jumps.len())
        });
        self.prompt = Some(Prompt {
            lookup,
            keep_method,
            id: QuestionId::alloc(),
            req: Some(req),
            fields,
            cur: 0,
            note: None,
            keep: false,
            keep_focus: cx.focus_handle(),
            keys: host_key.map(|q| YesNoKeys::new(std::time::Instant::now(), q.style)),
            keychain: crate::lasting_status::keychain_reason(),
            _subs: subs,
        });
        // Ask for the keyboard; the root gives it to the prompt's field only if this is the
        // active tab and no dialog is open. A prompt in a background tab shows a marker on the tab.
        cx.emit(SshEvent::WantsFocus);
        cx.emit(SshEvent::TitleChanged);
        cx.notify();
    }

    fn submit_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.prompt.as_mut() else {
            return;
        };
        let mut chosen = None;
        if let Some(PromptReq::User { req, .. }) = &p.req {
            let text = p
                .fields
                .first()
                .map(|f| f.read(cx).text().to_string())
                .unwrap_or_default();
            match user_answer(&text, &req.suggestion) {
                Ok(name) => chosen = Some(name),
                Err(why) => {
                    p.note = Some(why.into());
                    cx.notify();
                    return;
                }
            }
        }
        let more =
            matches!(&p.req, Some(PromptReq::Kbd { req, .. }) if p.cur + 1 < req.prompts.len());
        if more {
            p.cur += 1;
            #[cfg(feature = "test-hooks")]
            eprintln!("E2E_EVENT ssh_prompt kind=kbd_interactive");
            cx.emit(SshEvent::WantsFocus);
        } else {
            // The check box of a password question: stage what was typed along with the auth
            // method it answered, and commit it into `kept_pw` only after auth succeeds via that
            // method (unchecked "Keep" always forgets any prior kept password on connect).
            let keep_answer = p.keep_method.map(|method| {
                let typed = zeroize::Zeroizing::new(
                    p.fields
                        .first()
                        .map(|f| f.read(cx).text().to_string())
                        .unwrap_or_default(),
                );
                (
                    method,
                    (p.keep && !typed.is_empty()).then(|| Secret::new(typed.as_str())),
                )
            });
            self.down_state.answered = Some(p.id);
            p.finish(true, cx);
            self.prompt = None;
            // The next question is about what was typed here.
            self.ext_line = None;
            if let Some((method, typed)) = keep_answer {
                let dest = self.current_target();
                self.pending_kept_pw = Some((dest, method, typed));
            }
            if let Some(name) = chosen {
                self.user_chosen(&name, cx);
            }
            cx.emit(SshEvent::WantsFocus);
        }
        cx.emit(SshEvent::TitleChanged);
        cx.notify();
    }

    /// The user name was typed in the tab: this connection (and a reconnect of the tab) is for that
    /// user, the tab is named for it, and a quick-connect history entry held back for it is released.
    fn user_chosen(&mut self, name: &str, cx: &mut Context<Self>) {
        self.start.set_user(name);
        if let Some(w) = self.start.pending_history.take() {
            cx.emit(SshEvent::HistoryEntry(w.with_user(name)));
        }
    }

    /// A key or click answered a host-key question (Trust or Cancel).
    fn answer_yes_no(&mut self, v: Verdict, cx: &mut Context<Self>) {
        match v {
            Verdict::Yes | Verdict::No => {
                if let Some(mut p) = self.prompt.take() {
                    self.down_state.answered = Some(p.id);
                    p.finish(v == Verdict::Yes, cx);
                }
                cx.emit(SshEvent::WantsFocus);
                cx.emit(SshEvent::TitleChanged);
            }
            Verdict::TooSoon => {
                if let Some(p) = self.prompt.as_mut() {
                    p.note = Some(
                        "Wait a moment, then answer: a key pressed while you were typing must not accept a host."
                            .into(),
                    );
                }
            }
            Verdict::Ignored => {}
        }
        cx.notify();
    }

    /// The user cancelled the question (Esc; for a host key, Cancel is the same as Esc).
    fn cancel_prompt(&mut self, cx: &mut Context<Self>) {
        self.pending_kept_pw = None;
        if let Some(mut p) = self.prompt.take() {
            self.down_state.answered = Some(p.id);
            p.finish(false, cx);
        }
        cx.emit(SshEvent::WantsFocus);
        cx.emit(SshEvent::TitleChanged);
        cx.notify();
    }

    /// Install the connected `TerminalView` and optional `LiveConn`, wiring pane events.
    fn install_connected_terminal(
        &mut self,
        connected: crate::session::Connected,
        conn: Option<LiveConn>,
        cols: u16,
        rows: u16,
        failures: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(mut p) = self.prompt.take() {
            p.finish(false, cx);
        }
        // Normally empty (a connect starts by clearing it); if not, the old one lets go properly.
        self.stop_and_clear_forwards();
        self.ssh_conn = conn;
        self.build_terminal(connected, cols, rows, cx);
        self.mark_connected(failures, cx);
    }

    /// The terminal of a new session and its events.
    fn build_terminal(
        &mut self,
        connected: crate::session::Connected,
        cols: u16,
        rows: u16,
        cx: &mut Context<Self>,
    ) {
        let (settings, theme, title) = (
            self.settings.clone(),
            self.theme.clone(),
            self.start.label.clone(),
        );
        let carry = self.kept.take();
        let view = cx.new(|cx| {
            let mut tv = TerminalView::from_connected_with(
                settings, theme, title, connected, carry, cols, rows, cx,
            );
            let private = self.start.private;
            let host_key = if private {
                String::new()
            } else {
                self.current_pin_host_key().unwrap_or_default()
            };
            let host_label = self.start.label.clone();
            tv.set_inband_ledger_context(private, host_key, host_label);
            tv.set_drop_target(DropTargetKind::SshRemote);
            tv.set_observe(self.observe, cx);
            tv.set_prod_firewall(self.prod_firewall, self.prod_custom_rules.clone());
            tv
        });
        self._term_sub = Some(cx.subscribe(&view, |this, _v, ev, cx| match ev {
            ViewEvent::TitleChanged => cx.emit(SshEvent::TitleChanged),
            ViewEvent::Typed(t) => cx.emit(SshEvent::Typed(t.clone())),
            ViewEvent::ContextMenu(r) => cx.emit(SshEvent::ContextMenu(r.clone())),
            ViewEvent::OpenLink(u) => cx.emit(SshEvent::OpenLink(u.clone())),
            ViewEvent::OpenFileLink(_) => {}
            ViewEvent::Bell => cx.emit(SshEvent::Bell),
            // A local shell's: this view reports its own sessions.
            ViewEvent::Restarted => {}
            ViewEvent::Link(phase) => this.on_link(phase.clone(), cx),
            ViewEvent::PasteRequested {
                text,
                hidden,
                broadcast,
            } => cx.emit(SshEvent::PasteRequested {
                text: text.clone(),
                hidden: *hidden,
                broadcast: *broadcast,
            }),
            ViewEvent::Notice(n) => {
                crate::ui::display::push_notice(&mut this.notices, n);
                cx.notify();
            }
            ViewEvent::Ended(end) => this.on_end(end.clone(), cx),
            ViewEvent::Activity { bell } => cx.emit(SshEvent::Activity { bell: *bell }),
            ViewEvent::TriggerAlert(name, more) => {
                cx.emit(SshEvent::TriggerAlert(name.clone(), *more))
            }
            ViewEvent::Notification { title, body } => cx.emit(SshEvent::Notification {
                title: title.clone(),
                body: body.clone(),
            }),
            ViewEvent::SearchAllTabs { query, opts } => cx.emit(SshEvent::SearchAllTabs {
                query: query.clone(),
                opts: *opts,
            }),
            ViewEvent::ClipboardWrite(text) => cx.emit(SshEvent::ClipboardWrite(text.clone())),
            ViewEvent::ClipboardDropped(text) => cx.emit(SshEvent::ClipboardDropped(text.clone())),
            ViewEvent::ScrollChanged => cx.emit(SshEvent::ScrollChanged),
            ViewEvent::ModeChanged => cx.emit(SshEvent::ModeChanged),
            ViewEvent::GridResized => cx.emit(SshEvent::GridResized),
            ViewEvent::InbandTransferChanged => cx.emit(SshEvent::TransfersChanged),
            ViewEvent::Pointed => cx.emit(SshEvent::Pointed),
            ViewEvent::RemoteDrop { origin, text } => {
                if matches!(this.state, State::Running) && !this.files_mode && this.prompt.is_none()
                {
                    cx.emit(SshEvent::RemoteDrop {
                        origin: origin.clone(),
                        text: text.clone(),
                    });
                }
            }
            ViewEvent::ExternalDrop(paths) => {
                if matches!(this.state, State::Running) && !this.files_mode && this.prompt.is_none()
                {
                    let reported_cwd = this.terminal_reported_cwd(cx);
                    cx.emit(SshEvent::ExternalDrop {
                        paths: paths.clone(),
                        reported_cwd,
                    });
                }
            }
            ViewEvent::FirewallBlocked {
                line,
                hit,
                submit,
                session_token,
            } => cx.emit(SshEvent::FirewallBlocked {
                line: line.clone(),
                hit: hit.clone(),
                submit: submit.clone(),
                session_token: *session_token,
            }),
            ViewEvent::BroadcastSubmit {
                submit,
                hidden,
                session_token,
            } => cx.emit(SshEvent::BroadcastSubmit {
                submit: submit.clone(),
                hidden: *hidden,
                session_token: *session_token,
            }),
            ViewEvent::FlightMark {
                session_token,
                mark,
            } => cx.emit(SshEvent::FlightMark {
                session_token: *session_token,
                mark: mark.clone(),
            }),
            ViewEvent::FleetMark {
                session_token,
                event,
            } => cx.emit(SshEvent::FleetMark {
                session_token: *session_token,
                event: event.clone(),
            }),
            ViewEvent::Tmux(msg) => cx.emit(SshEvent::Tmux(msg.clone())),
        }));
        self.term = Some(view);
    }

    /// The session is up: what follows a successful login.
    fn mark_connected(&mut self, failures: Vec<String>, cx: &mut Context<Self>) {
        self.set_state(State::Running);
        self.sync_metrics_poller(cx);
        self.saw_interactive_prompt = false;
        // A Mosh or ET session reconnects itself; a tab of one is never retried on a timer.
        if self.link.is_none() {
            self.auto_reconnect.on_connected();
        }
        self._auto_reconnect_task = None;
        for f in failures {
            if let Some(f) = crate::ui::display::push_notice(&mut self.notices, &f) {
                cx.emit(SshEvent::Notice(f));
            }
        }
        self.note_lost_forwards(cx);
        let typed = self
            .capture
            .lock()
            .map(|mut c| c.take())
            .unwrap_or_default();
        self.kept_pw.forget_if_refused(typed.saved_password_refused);
        if let Some((dest, method, typed_pw)) = self.pending_kept_pw.take() {
            match typed_pw {
                None => self.kept_pw.answered(dest, None),
                Some(pw) if self.last_method == Some(method) => {
                    self.kept_pw.answered(dest, Some(pw));
                }
                Some(_) => {}
            }
        }
        if typed.saved_password_refused {
            let n = match typed.refused_manager {
                Some(m) => format!(
                    "The password from {m} was refused by the server; the one you typed was used."
                ),
                None => "The saved password was refused by the server; the one you typed was used."
                    .to_string(),
            };
            if let Some(n) = crate::ui::display::push_notice(&mut self.notices, &n) {
                cx.emit(SshEvent::Notice(n));
            }
        }
        // A quick connect has no bookmark yet: keep the password that logged in for a short while,
        // in case the user saves one from the "Save as bookmark" bar (then it is offered for the vault).
        let quick_pw = keeps_quick_password(
            self.start.bookmark_id.is_some() || self.down_state.edited(),
            self.start.private,
            self.start.opts.jumps.len(),
            self.last_method,
            typed.offer_via(),
        )
        .then(|| typed.password.clone())
        .flatten();
        // Offer to save only the password of the attempt that logged in: the latest method
        // the core announced must be the one the password was typed for (a wrong password followed by a key or agent
        // login is never offered), and the capture holds the last answer typed.
        if should_offer_save(
            self.bookmark_id().is_some(),
            self.last_method,
            typed.offer_via(),
        ) && let Some(pw) = typed.password
            && let Some(dest) = self.start.destination.clone()
        {
            self.set_offer(pw, dest, cx);
        }
        if let Some(pw) = quick_pw {
            let dest = self.current_target();
            self.keep_quick_secret(dest, pw, cx);
        }
        cx.emit(SshEvent::WantsFocus);
        cx.emit(SshEvent::Established);
        #[cfg(feature = "test-hooks")]
        eprintln!("E2E_EVENT ssh_state=connected");
        cx.emit(SshEvent::TitleChanged);
        cx.notify();
    }

    /// The server started: attach, and wait for its first answer with the login log still on screen.
    fn on_started(
        &mut self,
        opened: crate::resilient::Opened,
        cols: u16,
        rows: u16,
        cx: &mut Context<Self>,
    ) {
        let Some(plan) = self.start.resilient.clone() else {
            return;
        };
        self.ext_line = None;
        if let Some(mut p) = self.prompt.take() {
            p.finish(false, cx);
        }
        self.link = Some(Link {
            kind: plan.kind,
            addr: opened.addr,
            phase: LinkPhase::AwaitingFirstContact {
                since: std::time::Instant::now(),
            },
            contact: false,
            typed: opened.typed,
            #[cfg(feature = "test-hooks")]
            unanswered_logged: false,
        });
        let opts = &self.start.opts;
        if (!opts.jumps.is_empty() || opts.proxy.is_some())
            && plan
                .options
                .session_address
                .as_deref()
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .is_none()
        {
            let n = crate::resilient::jump_notice(plan.kind, &opts.target.host);
            if let Some(n) = crate::ui::display::push_notice(&mut self.notices, &n) {
                cx.emit(SshEvent::Notice(n));
            }
        }
        self.log_ours(format!(
            "Waiting for the {} server to answer...",
            crate::resilient::name(plan.kind)
        ));
        self.build_terminal(opened.connected, cols, rows, cx);
        self.set_state(State::Connecting);
        self.sync_link_tick(cx);
        cx.emit(SshEvent::WantsFocus);
        cx.emit(SshEvent::TitleChanged);
        cx.notify();
    }

    /// The engine says where the link is.
    fn on_link(&mut self, phase: LinkPhase, cx: &mut Context<Self>) {
        let Some(link) = self.link.as_mut() else {
            return;
        };
        let answered = matches!(
            phase,
            LinkPhase::Connected | LinkPhase::NoContact { .. } | LinkPhase::Reconnecting { .. }
        );
        link.phase = phase;
        if !link.contact && answered {
            link.contact = true;
            let typed = link.typed.take();
            if let (Some(typed), Some(term)) = (typed, self.term.clone()) {
                term.update(cx, |v, _| v.send_first_input(typed.as_bytes()));
            }
            self.forwards_offer = !self.start.opts.forwards.is_empty();
            self.mark_connected(Vec::new(), cx);
        }
        self.sync_link_tick(cx);
        cx.notify();
    }

    /// Redraw each second while the status line counts.
    fn sync_link_tick(&mut self, cx: &mut Context<Self>) {
        let wanted = match self.state {
            State::Running => self.link.as_ref().is_some_and(|l| {
                crate::resilient::status_line(&l.phase, std::time::Instant::now()).is_some()
            }),
            State::Connecting => self.waits_for_first_mosh_answer(),
            _ => false,
        };
        if !wanted {
            self._link_tick = None;
        } else if self._link_tick.is_none() {
            self._link_tick = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(1))
                        .await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn waits_for_first_mosh_answer(&self) -> bool {
        self.link
            .as_ref()
            .is_some_and(|l| l.kind == crate::resilient::Kind::Mosh && !l.contact)
    }

    /// Why a Mosh tab is still waiting, once it has waited long enough to say so.
    fn unanswered_so_far(&self, now: std::time::Instant) -> Option<Reason> {
        if !matches!(self.state, State::Connecting) || !self.waits_for_first_mosh_answer() {
            return None;
        }
        let link = self.link.as_ref()?;
        let LinkPhase::AwaitingFirstContact { since } = link.phase else {
            return None;
        };
        (now.saturating_duration_since(since) >= crate::resilient::NO_ANSWER_AFTER).then(|| {
            self.no_contact_reason(
                link,
                &SessionEnd::Failed("the server never answered".into()),
            )
        })
    }

    fn no_contact_reason(&self, link: &Link, end: &SessionEnd) -> Reason {
        let ports = self
            .start
            .resilient
            .as_ref()
            .and_then(|p| p.options.udp_ports)
            .unwrap_or(nekoterm_store::model::DEFAULT_MOSH_PORTS);
        crate::resilient::no_contact_reason(
            link.kind,
            &self.start.opts.target.host,
            link.addr,
            end,
            ports,
        )
    }

    /// Give up the waiting session and start again, as plain SSH or as it was.
    fn retry_unanswered(&mut self, plain: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_connect(cx);
        if plain {
            self.connect_plain(window, cx);
        } else {
            self.start_new_session(window, cx);
        }
    }

    /// The Mosh or ET session did not come up. The SSH login itself succeeded.
    fn fail_start(&mut self, reason: Reason, cx: &mut Context<Self>) {
        if let Some(mut p) = self.prompt.take() {
            p.finish(false, cx);
        }
        self.term = None;
        self._term_sub = None;
        self.link = None;
        self.ext_line = None;
        self.pending_kept_pw = None;
        self._link_tick = None;
        self.set_state(State::Failed(reason));
        if let Ok(mut c) = self.capture.lock() {
            drop(c.take());
        }
        self.cancel_auto_reconnect(cx);
        self.cancel_pending_drop_uploads(cx);
        #[cfg(feature = "test-hooks")]
        eprintln!("E2E_EVENT ssh_state=failed");
        cx.emit(SshEvent::ConnectFailed);
        cx.emit(SshEvent::WantsFocus);
        cx.emit(SshEvent::TitleChanged);
        cx.notify();
    }

    /// The terminal, once it may be seen: not before a Mosh or ET server answered.
    fn shown_term(&self) -> Option<&Entity<TerminalView>> {
        if self.link.as_ref().is_some_and(|l| !l.contact) {
            None
        } else {
            self.term.as_ref()
        }
    }

    /// How this tab's session is transported.
    fn transport(&self) -> Transport {
        self.link.as_ref().map_or(Transport::Ssh, |l| {
            crate::resilient::disconnect_transport(l.kind)
        })
    }

    /// Why a session that ended did.
    fn end_reason(&self, end: &SessionEnd) -> Reason {
        match (&self.link, end) {
            (Some(l), SessionEnd::Failed(why)) => Reason::Session {
                headline: format!("The {} session ended.", crate::resilient::name(l.kind)),
                explain: Vec::new(),
                server: Some(why.clone()),
            },
            _ => Reason::from_end(self.transport(), end, true),
        }
    }

    /// "Connect with plain SSH" on the banner of a session that did not start: this tab stays plain SSH
    /// once the reconnect actually starts (a cancelled unlock dialog leaves the banner and transport intact).
    fn connect_plain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.down() {
            return;
        }
        self.on_manual_reconnect(cx);
        self.pending_plain_override = true;
        self.down_state.answer_banner(self.down());
        self.trigger_reconnect_with(false, true, window, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn retry_unanswered_for_test(
        &mut self,
        plain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.retry_unanswered(plain, window, cx);
    }

    /// "Start a new session" on the status line: the old one is closed when the new attempt starts.
    fn start_new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mark_reconnect();
        self.request_reconnect(window, cx);
    }

    /// What a tab with a Mosh or ET session shows above its terminal or login log.
    fn link_strips(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let link = self.link.as_ref()?;
        let now = std::time::Instant::now();
        let unanswered = self.unanswered_so_far(now);
        if unanswered.is_none() && !matches!(self.state, State::Running) {
            return None;
        }
        let bar = || {
            div()
                .flex_none()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .bg(hsla(pal.panel))
                .border_b_1()
                .border_color(hsla(pal.border))
                .text_size(px(T_BODY))
                .text_color(hsla(pal.text))
        };
        if let Some(reason) = unanswered {
            let mut words = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(reason.headline());
            for line in reason.explain() {
                words = words.child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(pal.text_dim))
                        .child(line),
                );
            }
            let button = |id: &'static str, label, plain: bool| {
                crate::ui::widgets::button(
                    id,
                    label,
                    crate::ui::widgets::ButtonKind::Secondary,
                    true,
                    pal,
                    cx.listener(move |this, _e, window, cx| {
                        this.retry_unanswered(plain, window, cx)
                    }),
                )
                .debug_selector(move || id.to_string())
            };
            return Some(
                bar()
                    .id("link-unanswered")
                    .debug_selector(|| "link-unanswered".to_string())
                    .child(words)
                    .child(button("link-try-again", "Try again", false))
                    .child(button("link-plain-ssh", "Connect with plain SSH", true))
                    .into_any_element(),
            );
        }
        let status = crate::resilient::status_line(&link.phase, now).map(|line| {
            let mut row = bar()
                .id("link-status")
                .debug_selector(|| "link-status".to_string())
                .child(div().flex_1().min_w_0().child(line));
            if crate::resilient::offers_new_session(link.kind, &link.phase, now) {
                row = row.child(crate::ui::widgets::button(
                    "link-new-session",
                    "Start a new session",
                    crate::ui::widgets::ButtonKind::Secondary,
                    true,
                    pal,
                    cx.listener(|this, _e, window, cx| this.start_new_session(window, cx)),
                ));
            }
            row
        });
        let forwards = self.forwards_offer.then(|| {
            bar()
                .id("link-forwards")
                .child(div().flex_1().min_w_0().child(format!(
                    "The saved port forwards are not started in this {} session.",
                    crate::resilient::name(link.kind)
                )))
                .child(crate::ui::widgets::button(
                    "link-open-forwards",
                    "Open forwards over SSH",
                    crate::ui::widgets::ButtonKind::Secondary,
                    true,
                    pal,
                    cx.listener(|this, _e, _w, cx| {
                        this.forwards_offer = false;
                        cx.emit(SshEvent::OpenPlain(Box::new(this.plain_start())));
                        cx.notify();
                    }),
                ))
                .child(crate::ui::widgets::button(
                    "link-forwards-dismiss",
                    "Dismiss",
                    crate::ui::widgets::ButtonKind::Ghost,
                    true,
                    pal,
                    cx.listener(|this, _e, _w, cx| {
                        this.forwards_offer = false;
                        cx.notify();
                    }),
                ))
        });
        if status.is_none() && forwards.is_none() {
            return None;
        }
        Some(
            div()
                .flex_none()
                .w_full()
                .flex()
                .flex_col()
                .children(status)
                .children(forwards)
                .into_any_element(),
        )
    }

    /// This tab's start as plain SSH, for a tab of its own.
    fn plain_start(&self) -> SshStart {
        let mut start = self.start.clone();
        start.resilient = None;
        start.plain = true;
        start.reuse_lease = None;
        start
    }

    fn on_msg(&mut self, m: UiMsg, cx: &mut Context<Self>) {
        match m {
            UiMsg::Progress(p) => {
                // The agent finished waiting (touched, refused or timed out): the touch question
                // was answered at the key, so a window dialog for it closes without a toast (the
                // pane's log says how it went).
                if matches!(p, Progress::SecurityKeyDone { .. })
                    && let Some(touch) = self.touch_id()
                {
                    self.touch_answered = Some(touch);
                }
                apply_touch_progress(&mut self.touch_waiting, &p);
                if progress_is_interactive(&p) {
                    // Treat physical touch prompts like interactive prompts so auto-reconnect
                    // does not loop re-triggering security key / Windows Hello dialogs when
                    // the user is away.
                    self.saw_interactive_prompt = true;
                }
                match p {
                    Progress::Connecting {
                        host,
                        port,
                        hop,
                        hops,
                    } => {
                        self.log_ours(if hops > 1 {
                            format!("Connecting to {host}:{port} (hop {} of {hops})...", hop + 1)
                        } else {
                            format!("Connecting to {host}:{port}...")
                        });
                        self.set_state(State::Connecting);
                    }
                    Progress::Handshake { host } => {
                        self.log_ours(format!("Negotiating encryption with {host}..."))
                    }
                    Progress::Authenticating { user, method } => {
                        self.last_method = Some(method);
                        self.log_ours(format!("Authenticating as {user} ({method})..."));
                        self.set_state(State::Authenticating);
                    }
                    // Server-controlled text: capped, labelled with its source, drawn apart from our own lines.
                    Progress::Banner { hop, text } => {
                        let label = hop.describe();
                        for l in text.lines().take(BANNER_LINES_PER_MESSAGE) {
                            self.push_log(LogLine {
                                text: l.to_string(),
                                kind: LogKind::Server(label.clone()),
                            });
                        }
                    }
                    Progress::Warning(w) => self.push_log(LogLine {
                        text: w,
                        kind: LogKind::Warning,
                    }),
                    // The log is replaced by the terminal once connected: the note must also reach
                    // the pane notice (a toast) to stay readable.
                    Progress::HostKeyAdded(w) => {
                        self.push_log(LogLine {
                            text: w.clone(),
                            kind: LogKind::Warning,
                        });
                        cx.emit(SshEvent::Notice(w));
                    }
                    Progress::SecurityKeyTouch {
                        hop,
                        key_type,
                        fingerprint,
                        comment,
                    } => {
                        for line in touch_log_lines(&hop, &key_type, &fingerprint, &comment) {
                            self.log_ours(line);
                        }
                        self.set_state(State::Authenticating);
                    }
                    Progress::SecurityKeyDone { .. } => {}
                    Progress::SecurityKeyQueued { hop } => {
                        self.log_ours(queued_log_line(&hop));
                        self.set_state(State::Authenticating);
                    }
                    Progress::PartialSuccess { .. } => {
                        self.log_ours("Accepted. The server wants another login method too.")
                    }
                    Progress::Connected => self.log_ours("Connected."),
                }
                cx.notify();
            }
            UiMsg::Status(line) => {
                self.log_ours(line);
                cx.notify();
            }
            UiMsg::Ext(event) => self.on_ext(event, cx),
            UiMsg::Prompt(req) => self.make_prompt(req, cx),
            UiMsg::X11Ask(ask) => {
                self.x11_waiting = false;
                self.log_ours("Waiting for your answer about trusted X11 forwarding...");
                cx.emit(SshEvent::X11Ask(ask));
                cx.notify();
            }
            UiMsg::X11Decided(outcome, conn) => {
                self.x11.outcome = outcome;
                let weak: std::sync::Weak<dyn crate::x11::HaltForwarding + Send + Sync> = conn;
                self.x11_conn = Some(weak);
                cx.notify();
            }
            UiMsg::X11Status(st) => {
                self.x11.status = Some(*st);
                cx.notify();
            }
            UiMsg::AgentFwdAsk(ask) => {
                self.agent_fwd_waiting = false;
                self.log_ours("Waiting for your answer about SSH agent forwarding...");
                cx.emit(SshEvent::AgentFwdAsk(ask));
                cx.notify();
            }
            UiMsg::AgentFwdDecided(outcome, conn, st) => {
                self.agent_fwd.outcome = outcome;
                self.agent_fwd_conn = Some(conn);
                self.agent_fwd.status = Some(*st);
                cx.notify();
            }
            UiMsg::AgentFwdStatus(st) => {
                self.agent_fwd.status = Some(*st);
                cx.notify();
            }
            UiMsg::ShareReady(info) => {
                self.apply_share_ready(*info, cx);
            }
            UiMsg::Started(Ok(opened), cols, rows) => self.on_started(*opened, cols, rows, cx),
            UiMsg::Started(Err(reason), ..) => self.fail_start(*reason, cx),
            UiMsg::Connected(Ok((connected, conn, hold)), cols, rows, failures) => {
                self.ext_line = None;
                self.conn = Some(conn.clone());
                self.install_connected_terminal(
                    connected,
                    Some(LiveConn::with_hold(Arc::new(WeakSshConn::new(conn)), hold)),
                    cols,
                    rows,
                    failures,
                    cx,
                );
            }
            UiMsg::FilesConnected(Ok(ready), failures) => {
                let FilesReady {
                    conn,
                    sftp,
                    loss_rx,
                    hold,
                    host_key_fingerprint,
                    host_key_was_known,
                } = *ready;
                self.ext_line = None;
                if let Some(mut p) = self.prompt.take() {
                    p.finish(false, cx);
                }
                // A browser that could not start has set `Failed`: that is not turned into `Running`.
                if !self.attach_files(
                    loss_rx,
                    sftp,
                    &conn
                        .upgrade()
                        .map(|c| c.user().to_string())
                        .unwrap_or_else(|| self.start.opts.target.user.clone()),
                    host_key_fingerprint.as_deref(),
                    host_key_was_known,
                    cx,
                ) {
                    if let Some(obs) = self.share_observer.take() {
                        obs.forbid_lending();
                    }
                    self.clear_share_state();
                    self.stop_and_clear_forwards();
                    release_connection(Some(LiveConn::with_hold(
                        Arc::new(WeakSshConn::new(conn)),
                        hold,
                    )));
                    if let Ok(mut c) = self.capture.lock() {
                        drop(c.take());
                    }
                    self.pending_kept_pw = None;
                    cx.emit(SshEvent::TitleChanged);
                    cx.notify();
                    return;
                }
                self.stop_and_clear_forwards();
                self.ssh_conn = Some(LiveConn::with_hold(Arc::new(WeakSshConn::new(conn)), hold));
                self.set_state(State::Running);
                self.saw_interactive_prompt = false;
                self.auto_reconnect.on_connected();
                self._auto_reconnect_task = None;
                for f in failures {
                    if let Some(f) = crate::ui::display::push_notice(&mut self.notices, &f) {
                        cx.emit(SshEvent::Notice(f));
                    }
                }
                self.note_lost_forwards(cx);
                let typed = self
                    .capture
                    .lock()
                    .map(|mut c| c.take())
                    .unwrap_or_default();
                self.kept_pw.forget_if_refused(typed.saved_password_refused);
                if let Some((dest, method, typed_pw)) = self.pending_kept_pw.take() {
                    match typed_pw {
                        None => self.kept_pw.answered(dest, None),
                        Some(pw) if self.last_method == Some(method) => {
                            self.kept_pw.answered(dest, Some(pw));
                        }
                        Some(_) => {}
                    }
                }
                if should_offer_save(
                    self.bookmark_id().is_some(),
                    self.last_method,
                    typed.offer_via(),
                ) && let Some(pw) = typed.password
                    && let Some(dest) = self.start.destination.clone()
                {
                    self.set_offer(pw, dest, cx);
                }
                cx.emit(SshEvent::WantsFocus);
                cx.emit(SshEvent::Established);
                #[cfg(feature = "test-hooks")]
                eprintln!("E2E_EVENT ssh_state=connected");
                cx.emit(SshEvent::TitleChanged);
                cx.notify();
            }
            UiMsg::FilesConnected(Err(e), _) => {
                self.on_msg(UiMsg::Connected(Err(e), 0, 0, Vec::new()), cx)
            }
            UiMsg::Lost(why) => {
                // The banner already says "connection lost".
                let why = why
                    .strip_prefix("connection lost: ")
                    .map_or(why.clone(), str::to_string);
                if matches!(self.state, State::Running) && self.files_mode {
                    self.clear_share_state();
                    self.stop_and_clear_forwards();
                    let reason = Reason::ConnectionLost(why.clone());
                    self.set_state(State::Ended(SessionEnd::Lost(why.clone())));
                    #[cfg(feature = "test-hooks")]
                    eprintln!("E2E_EVENT ssh_state=ended");
                    // The schedule first: the browser is told whether a reconnect is coming.
                    self.maybe_schedule_auto_reconnect(&reason, cx);
                    self.files_down(&why, cx);
                    cx.emit(SshEvent::WantsFocus);
                    cx.emit(SshEvent::Disconnected);
                    cx.emit(SshEvent::TitleChanged);
                    cx.notify();
                }
            }
            UiMsg::Connected(Err(e), _, _, _) => {
                self.conn = None;
                self._metrics = None;
                self.metrics = None;
                self.pending_kept_pw = None;
                let prompt_was_open = self.prompt.is_some();
                if let Some(mut p) = self.prompt.take() {
                    p.finish(false, cx);
                }
                self.halt_x11_on_end();
                self.clear_share_state();
                self.stop_and_clear_forwards();
                let reason = Reason::from_ssh(&e);
                // The server refused the kept password on the way to this failure: forget it.
                let refused = self.capture.lock().is_ok_and(|c| c.saved_password_refused);
                self.kept_pw.forget_if_refused(refused);
                let target = self.start.opts.jumps.len();
                if let Some((a, _)) = &self.ext {
                    a.login_failed(&e, target);
                }
                // Nobody was asked after a lookup that gave nothing: say why it failed, and do
                // not try again on a timer.
                let lookup_failure = self
                    .ext
                    .as_ref()
                    .filter(|(a, _)| a.unattended())
                    .and_then(|(a, _)| a.failure_for(&e, target));
                // No question said why: a toast does, also for a tab in the background. Not when
                // the user cancelled, nor for a lookup that is not why an attempt with nobody
                // there ended.
                let asks = !self.ext.as_ref().is_some_and(|(a, _)| a.unattended());
                if let Some((_, text)) = self.ext_line.take()
                    && (lookup_failure.is_some() || (asks && !matches!(e, SshError::Cancelled)))
                {
                    cx.emit(SshEvent::Notice(text));
                }
                let (reason, why) = match (&lookup_failure, e) {
                    (Some(text), _) => (Reason::Other(text.clone()), text.clone()),
                    (None, SshError::Cancelled) => (reason, "cancelled".to_string()),
                    (None, other) => (reason, other.to_string()),
                };
                self.set_state(State::Failed(reason.clone()));
                #[cfg(feature = "test-hooks")]
                eprintln!("E2E_EVENT ssh_state=failed");
                // Item 3: the kept password went out in this attempt and the server turned the
                // login down: never send it silently again.
                self.kept_pw.forget_after_attempt(
                    self.kept_applied,
                    matches!(reason, Reason::AuthRejected),
                );
                cx.emit(SshEvent::ConnectFailed);
                if let Ok(mut c) = self.capture.lock() {
                    drop(c.take());
                }
                if prompt_was_open || self.saw_interactive_prompt || lookup_failure.is_some() {
                    self.saw_interactive_prompt = false;
                    self.cancel_auto_reconnect(cx);
                } else {
                    self.maybe_schedule_auto_reconnect(&reason, cx);
                }
                // After the schedule: the browser learns whether a reconnect is still coming.
                if self.files_mode {
                    self.files_down(&why, cx);
                }
                cx.emit(SshEvent::WantsFocus);
                cx.emit(SshEvent::TitleChanged);
                cx.notify();
            }
            UiMsg::Metrics(m) => {
                self.metrics = Some(m);
                cx.notify();
            }
            UiMsg::MetricsUnsupported => {
                self.metrics_unsupported = true;
                self.metrics = None;
                self._metrics = None;
                cx.notify();
            }
        }
    }

    /// Whether `hop`'s password comes from a password manager.
    fn password_from_manager(&self, hop: usize) -> bool {
        let refs = &self.start.external;
        refs.get(Use::Password(hop)).is_some()
    }

    fn on_ext(&mut self, event: ExtEvent, cx: &mut Context<Self>) {
        match event {
            ExtEvent::Queued(manager) => self.log_ours(format!(
                "Waiting for a turn at {manager}: other connections are asking it..."
            )),
            ExtEvent::Waiting(manager) => self.log_ours(format!("Waiting for {manager}...")),
            ExtEvent::Started | ExtEvent::Done => {}
            ExtEvent::Failed(use_, text) | ExtEvent::Refused(use_, text) => {
                self.push_log(LogLine {
                    text: text.clone(),
                    kind: LogKind::Warning,
                });
                // The question that follows says it. Without one, the end of the attempt does.
                match self.state {
                    State::Connecting | State::Authenticating => {
                        self.ext_line = Some((use_, text));
                    }
                    State::Failed(_) => cx.emit(SshEvent::Notice(text)),
                    State::Running | State::Ended(_) | State::Closed => {}
                }
            }
        }
        cx.notify();
    }

    /// The lookup note that belongs to this question.
    fn lookup_line_for(&self, req: &PromptReq) -> Option<String> {
        let (use_, text) = self.ext_line.as_ref()?;
        let asks = match req {
            PromptReq::Password { req, .. } => Use::Password(req.hop.index),
            PromptReq::Passphrase { req, .. } => Use::Passphrase(req.hop.index),
            PromptReq::Kbd { req, .. }
                if crate::connect::prompter::is_single_password_prompt(req) =>
            {
                Use::Password(req.hop.index)
            }
            _ => return None,
        };
        (asks == *use_).then(|| text.clone())
    }

    fn apply_share_ready(&mut self, info: ShareReadyInfo, cx: &mut Context<Self>) {
        let ShareReadyInfo {
            key,
            observer,
            mut count_rx,
            reused,
            lock_gen,
            attempt,
            pool_epoch,
        } = info;
        if attempt != self.share_attempt {
            // A late message from an earlier attempt: its connection is not this tab's now, and
            // this attempt's share state is not its to touch.
            if let Some(obs) = observer {
                obs.forbid_lending();
            }
            return;
        }
        // Said where it is seen: the log shows only while connecting, so the notice bar carries it,
        // once per attempt (a new attempt starts with its own notices).
        // Not in a file browser: its notice bar would sit over the path row of a narrow panel.
        let current_epoch = self.pool.as_ref().map(|p| p.epoch());
        if lock_gen != self.lock_gen
            || current_epoch != pool_epoch
            || !crate::app::settings(cx).ssh_connection_sharing
            || !self.conn_mode.lends_to_files()
            || self.down_state.edited()
        {
            if let Some(obs) = observer {
                obs.forbid_lending();
            }
            self.clear_share_state();
            cx.notify();
            return;
        }
        // The share is accepted. Once per connection: a new pane or split on it does not repeat
        // the notice, and a fresh connection under the same key (the old one ended) starts over.
        if let Some(k) = &key {
            let told = &mut cx.default_global::<crate::share_chip::ReuseToldGlobal>().0;
            if !reused {
                told.forget(k);
            } else if !self.is_files()
                && let Some(n) = told.notice(true, k.clone())
            {
                self.log_ours("Reusing shared SSH connection.");
                if let Some(n) = crate::ui::display::push_notice(&mut self.notices, n) {
                    // Nothing to act on, and the Shared chip stays: it goes by itself.
                    cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(crate::share_chip::REUSE_NOTICE_FOR)
                            .await;
                        let _ = this.update(cx, |this, cx| {
                            if let Some(i) = this.notices.iter().position(|x| *x == n) {
                                this.notices.remove(i);
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }
        }
        let watch_key = key.clone();
        let count = *count_rx.borrow_and_update();
        self.active_share_key = key;
        self.share_observer = observer;
        self.shared_channels = count;
        self._share_watch = Some(cx.spawn(async move |this, cx| {
            while count_rx.changed().await.is_ok() {
                let next = *count_rx.borrow_and_update();
                if this
                    .update(cx, |v, cx| {
                        if v.shared_channels != next {
                            v.shared_channels = next;
                            if next <= 1 && v.forwarding_popover == ForwardingPopover::Shared {
                                v.forwarding_popover = ForwardingPopover::None;
                            }
                            cx.emit(SshEvent::TitleChanged);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
                if next == 0 {
                    break;
                }
            }
            // The connection ended: its next joiner is told it was reused again.
            if let Some(k) = watch_key {
                let _ = cx.update(|app| {
                    app.default_global::<crate::share_chip::ReuseToldGlobal>()
                        .0
                        .forget(&k)
                });
            }
        }));
        cx.emit(SshEvent::TitleChanged);
        cx.notify();
    }

    /// The bookmark's name, for the note beside a kept edit and the refusal of a second edit of
    /// the same file (read off the UI thread; read again each time the browser attaches, so a
    /// rename in between shows: audit 5 A5).
    fn refresh_files_origin_bookmark(&self, files: Entity<FilesView>, cx: &mut Context<Self>) {
        let (Some(bid), Some(svc)) = (self.start.bookmark_id.clone(), crate::app::services(cx))
        else {
            return;
        };
        cx.spawn(async move |_this, cx| {
            let name = cx
                .background_executor()
                .spawn(async move { svc.store().get_bookmark(&bid).ok().map(|b| b.title) })
                .await;
            // A name that could not be read leaves the one known.
            if name.is_some() {
                let _ = files.update(cx, |f, _| f.set_origin_bookmark(name));
            }
        })
        .detach();
    }

    /// Forget the connection, and stop its tunnels when this pane is the last one on it (the
    /// connection counts its panes; a vault lock or a UI list cannot make this wrong, and a pane that
    /// is not the last leaves the tunnels to the ones that remain).
    fn stop_and_clear_forwards(&mut self) {
        // What the connection carries dies with it when this is the last pane on it: remember
        // it, and the next connection says which of it the bookmark did not bring back.
        if let Some(live) = self.ssh_conn.as_ref().filter(|c| c.is_last_user()) {
            let carried = crate::forwards_ui::session_only_specs(&live.conn.forwards(), &[]);
            self.forward_memory.record_lost(carried);
        }
        release_connection(self.ssh_conn.take());
    }

    fn on_end(&mut self, end: SessionEnd, cx: &mut Context<Self>) {
        if matches!(self.state, State::Ended(_) | State::Closed) {
            return;
        }
        self.touch_waiting = None;
        // Over before the server answered: the attempt failed.
        if let Some(l) = self.link.as_ref().filter(|l| !l.contact)
            && end != SessionEnd::ClosedLocally
        {
            let reason = self.no_contact_reason(l, &end);
            self.fail_start(reason, cx);
            return;
        }
        self._link_tick = None;
        self.halt_x11_on_end();
        // Which connection this pane dropped with, before it is let go (B1-6).
        self.dropped_conn = self
            .ssh_conn
            .as_ref()
            .map(|c| c.conn.conn_id())
            .filter(|id| *id != 0);
        self.stop_and_clear_forwards();
        self.conn = None;
        self._metrics = None;
        self.stop_agent_fwd_on_end();
        self.clear_share_state();
        // Always: the roster drops this pane, and the other tabs' chips follow.
        cx.emit(SshEvent::TitleChanged);
        // A Mosh server says only that the session is over, also when the shell ran to its end.
        let mosh_ended = end == SessionEnd::ClosedByRemote
            && self
                .link
                .as_ref()
                .is_some_and(|l| l.kind == crate::resilient::Kind::Mosh);
        if end.is_clean() || mosh_ended {
            self.forward_memory.forget();
            self.cancel_auto_reconnect(cx);
            self.set_state(State::Closed);
            #[cfg(feature = "test-hooks")]
            eprintln!("E2E_EVENT ssh_state=closed");
            cx.emit(SshEvent::Close);
        } else {
            let reason = self.end_reason(&end);
            let retryable = crate::reconnect::is_retryable_end(self.transport(), &end, &reason);
            self.set_state(State::Ended(end));
            #[cfg(feature = "test-hooks")]
            eprintln!("E2E_EVENT ssh_state=ended");
            cx.emit(SshEvent::Disconnected);
            if retryable {
                self.maybe_schedule_auto_reconnect(&reason, cx);
            } else {
                self.cancel_auto_reconnect(cx);
            }
        }
        cx.notify();
    }

    /// The browser inside learns that its connection is gone (or never came).
    fn files_down(&mut self, why: &str, cx: &mut Context<Self>) {
        self.cancel_pending_drop_uploads(cx);
        let pending = self.auto_reconnect.is_pending();
        if let Some((_, f)) = &self.files {
            let link = crate::files::Link::lost(why.to_string(), pending);
            f.update(cx, |f, cx| f.set_link(link, cx));
        }
    }

    /// The automatic reconnect ended without a connection (cancelled, declined, or the attempts
    /// are used up): a browser that was waiting for it goes down, and its edit sessions stop,
    /// keeping every file the server does not have.
    fn files_reconnect_ended(&mut self, cx: &mut Context<Self>) {
        if self.auto_reconnect.is_pending() {
            return;
        }
        if let Some((_, f)) = &self.files {
            f.update(cx, |f, cx| {
                if let Some(link) = f.link_state().without_reconnect() {
                    f.set_link(link, cx);
                }
            });
        }
    }

    /// A connection with an SFTP session is up: show it in the browser (made on the first one, or
    /// replaced if the target changed) and watch the connection so that its loss is noticed.
    /// False when the browser could not be made (the state is then `Failed`).
    fn attach_files(
        &mut self,
        mut loss_rx: tokio::sync::watch::Receiver<Option<SshError>>,
        sftp: SftpClient,
        live_user: &str,
        host_key_fingerprint: Option<&str>,
        host_key_was_known: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let target = self.current_target();
        if self.files.as_ref().is_some_and(|(dest, _)| *dest != target) {
            if let Some((_, f)) = self.files.take() {
                let imgs = f.update(cx, |f, _| f.take_gpu_images());
                self.retired_files_images.extend(imgs);
                let note = f.update(cx, |f, _| {
                    f.keep_unsent_before_drop(
                        "The connection target changed: stopped local editing.",
                    )
                });
                if let Some(note) = note {
                    cx.emit(SshEvent::Notice(note));
                }
            }
            self._files_sub = None;
        }
        // The same target over another road (a different jump chain, proxy or host key) is not
        // the machine the browser was attached to: its queued uploads and deletes must not run
        // on it. The browser and its queue are dropped (the browser's close cancels the transfers
        // and records them as cancelled in the ledger, where they stay for a deliberate resume),
        // and the user is told why.
        let route = crate::route_identity::RouteIdentity::of_options(
            &self.start.opts,
            host_key_fingerprint,
            host_key_was_known,
        );
        if let Some((_, f)) = &self.files {
            let change = match &self.files_route {
                Some(old) => crate::route_identity::route_change(old, &route),
                None => crate::route_identity::RouteChange {
                    jumps: true,
                    proxy: true,
                    host_key: true,
                },
            };
            if change.any() {
                let had_work =
                    f.read(cx).has_unfinished_work() || !self.pending_drop_uploads.is_empty();
                let imgs = f.update(cx, |f, _| f.take_gpu_images());
                self.retired_files_images.extend(imgs);
                let note = f.update(cx, |f, _| {
                    f.keep_unsent_before_drop(
                        "The connection route changed: stopped local editing.",
                    )
                });
                if let Some(note) = note {
                    cx.emit(SshEvent::Notice(note));
                }
                self.files = None;
                self._files_sub = None;
                self.pending_drop_uploads.clear();
                if had_work {
                    cx.emit(SshEvent::Notice(
                        crate::route_identity::route_changed_notice(change, !self.start.private),
                    ));
                }
            }
        }
        let flight_route = route.clone();
        self.files_route = Some(route);
        if self.files.is_none() {
            let host = self.start.opts.target.host.clone();
            let made = nekoterm_core::ssh::sftp::TransferQueue::new(Default::default());
            match made {
                Ok(queue) => {
                    let private = self.start.private;
                    let pin_host_key = self.current_pin_host_key();
                    let view = cx.new(|cx| FilesView::new(host, queue, private, pin_host_key, cx));
                    if let Some(id) = self.host_window {
                        view.update(cx, |f, _| f.set_host_window(id));
                    }

                    self._files_sub = Some(cx.subscribe(&view, |_this, _v, ev, cx| match ev {
                        FilesEvent::App(r) => cx.emit(SshEvent::App(r.clone())),
                        FilesEvent::Leave => cx.emit(SshEvent::LeaveFiles),
                        FilesEvent::Menu(m) => cx.emit(SshEvent::FilesMenu(m.clone())),
                        FilesEvent::TitleChanged | FilesEvent::Attention => {
                            cx.emit(SshEvent::TitleChanged)
                        }
                        FilesEvent::TransfersChanged => cx.emit(SshEvent::TransfersChanged),
                        FilesEvent::LocalChanged(p) => {
                            cx.emit(SshEvent::FilesLocalChanged(p.clone()))
                        }
                        FilesEvent::CopyToServer(req) => {
                            cx.emit(SshEvent::FilesCopyToServer(req.clone()))
                        }
                        FilesEvent::Flight(r) => cx.emit(SshEvent::FlightFile(r.clone())),
                    }));
                    self.files = Some((target, view));
                }
                Err(e) => {
                    self.set_state(State::Failed(Reason::Other(format!(
                        "the file browser could not start: {e}"
                    ))));
                    self.cancel_pending_drop_uploads(cx);
                    cx.emit(SshEvent::ConnectFailed);
                    return false;
                }
            }
        }
        // The bookmark may have been renamed since the browser was made: read its name again.
        if let Some((_, f)) = &self.files {
            self.refresh_files_origin_bookmark(f.clone(), cx);
        }
        let pin_key = self.current_pin_host_key();
        let t = &self.start.opts.target;
        // The user the server accepted (the typed one may have been empty or asked for later).
        let live_target = crate::files::edit::connection_text(live_user, &t.host, t.port);
        if let Some((files_dest, f)) = &self.files {
            let dest = files_dest.clone();
            let dropped = drop_mismatched_pending_uploads(&mut self.pending_drop_uploads, &dest);
            let queued = std::mem::take(&mut self.pending_drop_uploads);
            f.update(cx, |f, cx| {
                f.set_pin_host_key(pin_key, cx);
                f.set_origin_connection(live_target);
                f.set_flight_route(flight_route);
                f.attach(sftp, cx);
                for item in queued {
                    let remote = item
                        .target_dir
                        .map(nekoterm_core::ssh::sftp::RemotePath::from);
                    f.queue_or_upload_paths(remote, item.paths, item.route, cx);
                }
            });
            if dropped > 0 {
                cx.emit(SshEvent::Notice(
                    "Queued upload was cancelled because the connection target changed.".into(),
                ));
            }
        }
        if let Some(tx) = self.msg_tx.clone() {
            self._watch = runtime::spawn(async move {
                loop {
                    if let Some(e) = loss_rx.borrow().clone() {
                        let _ = tx.unbounded_send(UiMsg::Lost(e.to_string()));
                        return;
                    }
                    if loss_rx.changed().await.is_err() {
                        let _ = tx.unbounded_send(UiMsg::Lost("connection closed".into()));
                        return;
                    }
                }
            })
            .ok()
            .map(AbortOnDrop);
        }
        true
    }

    fn cancel_connect(&mut self, cx: &mut Context<Self>) {
        // Cancelling while the agent waits for a touch is the user's answer to that question.
        if let Some(touch) = self.touch_id() {
            self.touch_answered = Some(touch);
        }
        self.touch_waiting = None;
        self.pending_kept_pw = None;
        self.stop_agent_fwd_on_end();
        self.agent_fwd_conn = None;
        self.forwarding_popover = ForwardingPopover::None;
        self.cancel_auto_reconnect(cx);
        if let Some(mut p) = self.prompt.take() {
            p.finish(false, cx);
        }
        self.stop_and_clear_forwards();
        self._connect = None;
        self._pump = None;
        self.ext = None;
        self.halt_x11_on_end();
        self.clear_share_state();
        // A session still waiting for its server is closed with the attempt.
        self._link_tick = None;
        if self.link.take().is_some_and(|l| !l.contact) {
            self.term = None;
            self._term_sub = None;
        }
        if let Ok(mut c) = self.capture.lock() {
            drop(c.take());
        }
        self.capture = Arc::new(Mutex::new(TypedCapture::default()));
        if self.files_mode {
            self.files_down("cancelled", cx);
        }
        self.set_state(State::Failed(Reason::Cancelled));
        #[cfg(feature = "test-hooks")]
        eprintln!("E2E_EVENT ssh_state=failed");
        cx.emit(SshEvent::ConnectFailed);
        cx.emit(SshEvent::WantsFocus);
        cx.emit(SshEvent::TitleChanged);
        cx.notify();
    }

    /// Keys for the reconnect / cancel states, ahead of the terminal. (Prompt keys are handled
    /// by the prompt's own fields.)
    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        if let Some(p) = self.prompt.as_mut() {
            // A Yes / No question reads its own keys (a text prompt has a field that does).
            if let Some(keys) = p.keys.as_mut() {
                let plain = !m.control && !m.alt && !m.platform;
                let v = keys.key(&ks.key, plain, std::time::Instant::now());
                cx.stop_propagation();
                self.answer_yes_no(v, cx);
            }
            return;
        }
        // The edit form's fields take every key while it is open.
        if self.edit_open() {
            return;
        }
        // Banner letters, Enter-to-reconnect, Escape-to-cancel, and bringing back a set-aside
        // banner only apply while the keyboard belongs to this layer (not while a modal, menu,
        // palette, or quick-connect bar is open).
        let accepts = if self.files_mode {
            crate::ui::focus::files_view_accepts_input(window, cx)
        } else {
            crate::ui::focus::terminal_accepts_input(window, cx)
        };
        if !accepts {
            return;
        }
        // The find bar owns the keys while its field has the keyboard: Alt+R and Alt+C are its
        // switches and Enter its "next", never the banner's.
        if let Some(t) = &self.term
            && !disconnect::banner_takes_keys(t.read(cx).find_has_focus(window, cx))
        {
            return;
        }
        // A banner set aside ("not now") is not on screen: a key acts on nothing and brings it back
        // (review F2).
        if self.down()
            && crate::pane_question::pane_key(self.down_state.banner_aside, &ks.key)
                == crate::pane_question::PaneKey::BringBack
        {
            cx.stop_propagation();
            self.bring_banner_back(cx);
            return;
        }
        if self.down()
            && self.auto_reconnect.is_counting_down()
            && ks.key == "escape"
            && !m.control
            && !m.alt
            && !m.platform
            && !m.shift
        {
            cx.stop_propagation();
            self.cancel_auto_reconnect(cx);
            return;
        }
        // The banner's letters and Enter, only while the session is down and the keyboard is in the panes.
        let counts = if self.down() {
            self.press_gate(cx)
        } else {
            false
        };
        if disconnect::letters_active(self.down(), self.edit_open(), self.reconnecting()) {
            let mods = Mods {
                control: m.control,
                alt: m.alt,
                platform: m.platform,
            };
            match disconnect::key_outcome(&ks.key, mods, ev.is_held) {
                KeyOutcome::Run(a) => {
                    cx.stop_propagation();
                    if counts {
                        self.run_action(a, Some(ks.key.chars().next().unwrap_or(' ')), window, cx);
                    }
                    return;
                }
                KeyOutcome::Swallow => {
                    cx.stop_propagation();
                    return;
                }
                KeyOutcome::Pass => {}
            }
        }
        match (&self.state, ks.key.as_str()) {
            (State::Ended(_) | State::Failed(_), "enter")
                if accepts
                    && disconnect::enter_reconnects(
                        "enter",
                        m.shift,
                        Mods {
                            control: m.control,
                            alt: m.alt,
                            platform: m.platform,
                        },
                        ev.is_held,
                    ) =>
            {
                cx.stop_propagation();
                if counts && !self.reconnecting() {
                    self.request_reconnect(window, cx);
                }
            }
            (State::Connecting | State::Authenticating, "escape")
                if accepts
                    && self.shown_term().is_none()
                    && !m.control
                    && !m.alt
                    && !m.platform =>
            {
                cx.stop_propagation();
                self.cancel_connect(cx);
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------ drawing

    fn text(&self, s: impl Into<gpui::SharedString>, color: nekoterm_store::Color) -> gpui::Div {
        div()
            .font_family(self.settings.font.family.clone())
            .text_size(px(self.settings.font_size))
            .text_color(hsla(color))
            .child(s.into())
    }

    fn touch_callout(&self, touch: &TouchPromptState, pal: &Palette) -> gpui::Stateful<gpui::Div> {
        let mut box_el = div()
            .id("ssh-security-key-touch")
            .mt(px(8.0))
            .p(px(12.0))
            .rounded(px(R_CARD))
            .bg(hsla(pal.panel))
            .border_1()
            .border_color(hsla(pal.accent))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .text_size(px(T_BODY))
                    .text_color(hsla(pal.accent_fg))
                    .child(touch.callout_text()),
            );
        if !touch.comment.is_empty() {
            box_el = box_el.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(pal.text_dim))
                    .child(format!("Key comment (from SSH agent): {}", touch.comment)),
            );
        }
        box_el
    }

    /// What a question says, in the order it is drawn (`prompt_card`) and measured
    /// (`prompt_shape`).
    ///
    /// NekoTerm's own questions (password, key passphrase, host keys) carry a blue "NekoTerm"
    /// badge, a thin border, and name the hop that is asking. A keyboard-interactive round is
    /// the *server* talking: it gets a yellow "SERVER" badge, a thick yellow border and a
    /// warning, every server line is prefixed with `| ` and its prompt with `> `, and the server's
    /// name is never used as the title. Nothing the server writes can look like our own dialogs.
    fn prompt_text(
        req: Option<&PromptReq>,
        cur: usize,
        keychain: Option<&str>,
        lookup: Option<&str>,
        pal: &Palette,
    ) -> PromptText {
        let mut lines: Vec<(String, nekoterm_store::Color)> = Vec::new();
        let mut title = String::new();
        let mut hint = String::from("Enter to confirm, Esc to cancel");
        let mut server_hop: Option<String> = None;
        let mut danger = false;
        // Why no saved password was offered (a lasting status of the session, not a one-time note).
        let keychain_line = |lines: &mut Vec<(String, nekoterm_store::Color)>| {
            if let Some(l) = crate::lasting_status::keychain_prompt_line(keychain) {
                lines.push((l, pal.warn));
            }
        };
        let lookup_line = |lines: &mut Vec<(String, nekoterm_store::Color)>| {
            if let Some(l) = lookup {
                lines.push((l.to_string(), pal.warn));
            }
        };
        match req {
            Some(PromptReq::Password { req, .. }) => {
                title = format!(
                    "Password for {}@{}",
                    crate::ui::display::display_text(&req.hop.user, 80),
                    req.hop.describe()
                );
                if req.attempt > 1 {
                    lines.push((
                        format!("Wrong password, try again ({} of 3)", req.attempt),
                        pal.danger,
                    ));
                } else if let Some(asked) = &req.refused_before {
                    // What was typed for an earlier round was refused: this question would
                    // otherwise look like the first one never registered.
                    lines.push((refused_line(asked).to_string(), pal.danger));
                }
                lookup_line(&mut lines);
                keychain_line(&mut lines);
            }
            Some(PromptReq::Passphrase { req, .. }) => {
                title = format!("Key passphrase, asked by {}", req.hop.describe());
                lines.push((format!("Key file: {}", req.key_path.display()), pal.text));
                if req.attempt > 1 {
                    lines.push((
                        format!("Wrong passphrase, try again ({} of 3)", req.attempt),
                        pal.danger,
                    ));
                }
                lookup_line(&mut lines);
                keychain_line(&mut lines);
            }
            Some(PromptReq::Kbd { req, .. }) => {
                server_hop = Some(req.hop.describe());
                if !req.name.is_empty() {
                    lines.push((format!("| {}", req.name), pal.server_text));
                }
                lines.extend(
                    req.instructions
                        .lines()
                        .map(|l| (format!("| {l}"), pal.server_text)),
                );
                hint = "Enter to send your answer to the server, Esc to cancel".into();
                if crate::connect::prompter::is_single_password_prompt(req) {
                    lookup_line(&mut lines);
                    keychain_line(&mut lines);
                }
            }
            Some(PromptReq::Unknown { info, .. }) => {
                title = format!("Unknown host {}", info.hop.describe());
                lines.push((host_question::NEW_INTRO.to_string(), pal.text));
                lines.push((
                    format!("{} {}", info.key_type, info.fingerprint),
                    pal.accent_fg,
                ));
                for o in &info.other_known_types {
                    lines.push((
                        format!("Warning: a different key type is already known: {o}"),
                        pal.danger,
                    ));
                }
                lines.push((host_question::NEW_ADVICE.to_string(), pal.text));
                lines.push((host_question::NEW_NO_PASSWORD.to_string(), pal.text));
                lines.push((
                    if host_key_question(false, info.session_only).tab_only {
                        host_question::NEW_TAB_ONLY
                    } else {
                        host_question::NEW_REMEMBER
                    }
                    .into(),
                    pal.text,
                ));
                hint = host_question::NEW_HINT.into();
            }
            Some(PromptReq::User { req, .. }) => {
                title = format!("User name for {}:", req.hop.describe());
                hint = format!(
                    "Enter to continue (empty means {}), Esc to cancel",
                    req.suggestion
                );
            }
            Some(PromptReq::Changed { info, .. }) => {
                danger = true;
                title = format!("WARNING: the key of {} has changed", info.hop.describe());
                lines.push((host_question::CHANGED_INTRO.to_string(), pal.danger));
                lines.push((
                    format!(
                        "New fingerprint ({}): {}",
                        info.key_type, info.new_fingerprint
                    ),
                    pal.accent_fg,
                ));
                for (line, ty, fp) in &info.known {
                    let how = if info.pattern_lines.contains(line) {
                        " (wildcard entry, will not be edited)"
                    } else {
                        ""
                    };
                    lines.push((
                        format!("Saved earlier (line {line}): {ty} {fp}{how}"),
                        pal.text,
                    ));
                }
                lines.push((host_question::CHANGED_ADVICE.to_string(), pal.text));
                if info.session_only {
                    lines.push((
                        "If you trust it, that holds for this tab only and is not remembered."
                            .into(),
                        pal.text,
                    ));
                } else if info.pattern_lines.is_empty() {
                    lines.push((
                        "If you trust it, the new key replaces the saved one.".into(),
                        pal.text,
                    ));
                } else {
                    lines.push(("A wildcard line cannot be replaced automatically: trusting adds a separate entry for this host.".into(), pal.warn));
                }
                hint = host_question::CHANGED_HINT.into();
            }
            None => {}
        }
        let label = match req {
            Some(PromptReq::Kbd { req, .. }) => format!(
                "> {}",
                req.prompts.get(cur).map(|q| q.text.as_str()).unwrap_or("")
            ),
            Some(PromptReq::Password { .. }) => "Password".into(),
            Some(PromptReq::Passphrase { .. }) => "Passphrase".into(),
            Some(PromptReq::User { .. }) => "User name".into(),
            _ => "Your answer".into(),
        };
        PromptText {
            title,
            lines,
            hint,
            label,
            server_hop,
            danger,
        }
    }

    /// The layout of a question, for the fit rule (`pane_question`): the rows `prompt_card` draws,
    /// from the question's own text. Nothing typed into its field is read.
    fn prompt_shape(&self, p: &Prompt, pal: &Palette) -> Shape {
        prompt_shape_of(
            p.req.as_ref(),
            p.cur,
            p.fields.get(p.cur).is_some(),
            p.note.as_deref(),
            p.keys.is_some(),
            (p.keychain.as_deref(), p.lookup.as_deref()),
            pal,
        )
    }

    /// The question's box: drawn centred in the pane (`prompt_box`) or in the window's dialog when
    /// the pane is too small for it (`window_body`). Its buttons act only on the question they were
    /// drawn for (`pane_question::routes`).
    fn prompt_card(&self, p: &Prompt, pal: &Palette, cx: &mut Context<Self>) -> gpui::Div {
        let (shell, items, actions) = self.prompt_card_parts(p, pal, cx);
        shell.children(items).children(actions)
    }

    /// The question's box in parts: the box itself (no children), what it says (the header, the
    /// text, the field, the hint) and its buttons. The window's dialog scrolls the text and keeps
    /// the buttons in view (`modal::fitted_body`).
    fn prompt_card_parts(
        &self,
        p: &Prompt,
        pal: &Palette,
        cx: &mut Context<Self>,
    ) -> (gpui::Div, Vec<AnyElement>, Option<AnyElement>) {
        let t = Self::prompt_text(
            p.req.as_ref(),
            p.cur,
            p.keychain.as_deref(),
            p.lookup.as_deref(),
            pal,
        );
        let id = p.id;
        let server = t.server_hop.is_some();
        let border = if t.danger {
            pal.danger
        } else if server {
            pal.server_frame
        } else {
            pal.badge_blue
        };
        let mut col = div()
            .flex()
            .flex_col()
            .gap_1()
            .p_4()
            .w(px(640.0))
            .max_w_full()
            .float_frame(pal, R_CARD)
            .border_color(hsla(border));
        if server {
            col = col.border_2();
        }
        let header = match &t.server_hop {
            Some(h) => div()
                .flex()
                .gap_2()
                .items_center()
                .child(badge("SERVER", pal.server_frame, pal.server_badge_text))
                .child(self.text(format!("{h} asks:"), pal.server_text)),
            None => div()
                .flex()
                .gap_2()
                .items_center()
                .child(badge("NekoTerm", pal.badge_blue, pal.badge_blue_text))
                .child(self.text(t.title, pal.text)),
        };
        let mut items: Vec<AnyElement> = vec![header.into_any_element()];
        if server {
            items.push(
                self.text(
                    "The text below is written by the server, not by NekoTerm.",
                    pal.text_dim,
                )
                .into_any_element(),
            );
        }
        for (l, c) in t.lines {
            items.push(self.text(l, c).into_any_element());
        }
        let field = p.fields.get(p.cur).cloned();
        if let Some(f) = field {
            items.push(
                self.text(t.label, if server { pal.server_text } else { pal.text })
                    .into_any_element(),
            );
            items.push(f.into_any_element());
        }
        if let Some(n) = &p.note {
            items.push(self.text(n.clone(), pal.warn).into_any_element());
        }
        let hint = self.text(t.hint, pal.text_dim);
        if p.keep_method.is_some() {
            items.push(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_4()
                    .child(
                        checkbox(
                            "ssh-keep-password",
                            crate::kept_password::LABEL,
                            p.keep,
                            true,
                            pal,
                            cx.listener(move |this, _e, _w, cx| {
                                if let Some(p) = this.prompt.as_mut().filter(|p| p.id == id) {
                                    p.keep = !p.keep;
                                    cx.notify();
                                }
                            }),
                        )
                        .track_focus(&p.keep_focus),
                    )
                    .child(hint)
                    .into_any_element(),
            );
        } else {
            items.push(hint.into_any_element());
        }
        let changed = matches!(p.req, Some(PromptReq::Changed { .. }));
        let actions = if p.keys.is_some() {
            // Cancel first and Primary: it is the default, what Enter does.
            Some(
                div()
                    .flex()
                    .gap_2()
                    .child(crate::ui::widgets::button(
                        "host-no",
                        host_question::CANCEL_LABEL,
                        crate::ui::widgets::ButtonKind::Primary,
                        true,
                        pal,
                        cx.listener(move |this, _e, _w, cx| {
                            if this.prompt_id() == Some(id) {
                                this.answer_yes_no(Verdict::No, cx)
                            }
                        }),
                    ))
                    .child(crate::ui::widgets::button(
                        "host-yes",
                        if changed {
                            host_question::TRUST_CHANGED_LABEL
                        } else {
                            host_question::TRUST_LABEL
                        },
                        if changed {
                            crate::ui::widgets::ButtonKind::Danger
                        } else {
                            crate::ui::widgets::ButtonKind::Secondary
                        },
                        true,
                        pal,
                        cx.listener(move |this, e: &gpui::ClickEvent, _w, cx| {
                            // Enter or Space on the focused button is a keyboard click: it
                            // never trusts a changed key (only the pointer does).
                            let style = if changed {
                                host_question::AnswerStyle::ClickOnly
                            } else {
                                host_question::AnswerStyle::KeyOrClick
                            };
                            if !host_question::click_trusts(style, e.is_keyboard()) {
                                return;
                            }
                            let v = this
                                .prompt
                                .as_ref()
                                .filter(|p| p.id == id)
                                .and_then(|p| p.keys.as_ref())
                                .map(|k| k.click_yes(std::time::Instant::now()));
                            if let Some(v) = v {
                                this.answer_yes_no(v, cx);
                            }
                        }),
                    ))
                    .into_any_element(),
            )
        } else {
            None
        };
        (col, items, actions)
    }

    /// The question inside the pane, centred over it.
    fn prompt_box(
        &self,
        p: &Prompt,
        pal: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_keyboard = crate::ui::focus::prompt_has_keyboard(window, cx);
        let col = self.prompt_card(p, pal, cx);
        let mut stack = div().flex().flex_col().gap_2().w(px(640.0)).max_w_full();
        if has_keyboard {
            stack = stack.child(col);
        } else {
            // The prompt is still waiting, but the keyboard is on another layer: say so on the prompt
            // itself (the box is dimmed, a full-strength strip names the way back, and a click on either
            // brings the keyboard back) instead of leaving a missing caret as the only sign.
            stack = stack
                .cursor_pointer()
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|_this, _e, _w, cx| cx.emit(SshEvent::ClaimKeyboard)),
                )
                .child(col.opacity(0.6))
                .child(
                    div()
                        .px_3()
                        .py_1()
                        .rounded(px(R_CONTROL))
                        .bg(hsla(pal.accent))
                        .text_color(hsla(pal.accent_text))
                        .child(self.text(
                            "The keyboard is not here. Press Esc or click here to answer.",
                            pal.accent_text,
                        )),
                );
        }
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .flex()
            .items_center()
            .justify_center()
            .child(stack)
            .into_any_element()
    }

    /// The compact mark a pane shows in place of a question it is too small for: what it waits
    /// for, and that a click brings the question up (in the window's dialog).
    fn question_mark(&self, kind: Kind, pal: &Palette, cx: &mut Context<Self>) -> AnyElement {
        crate::banner::question_mark(kind, pal, cx, |this, _w, cx| {
            if this.down_state.banner_aside {
                this.bring_banner_back(cx);
            } else {
                cx.emit(SshEvent::ClaimKeyboard);
            }
        })
    }

    /// The session is down (ended, or never came up): the disconnect banner is showing and its
    /// letters are live. Derived from the state, never a flag of its own.
    fn down(&self) -> bool {
        self.state.is_down()
    }

    /// The edit form is open: only while down, so a new attempt can never leave a form behind.
    fn edit_open(&self) -> bool {
        self.down_state.edit_open(self.down())
    }

    /// Why the session is down, if it is.
    fn reason(&self) -> Option<Reason> {
        match &self.state {
            State::Ended(end) => Some(self.end_reason(end)),
            State::Failed(r) => Some(r.clone()),
            _ => None,
        }
    }

    /// Feed a key to the quiet rule (every key while down, held ones too). True when it counts as a
    /// deliberate press; a too-soon one raises the note.
    fn press_gate(&mut self, cx: &mut Context<Self>) -> bool {
        self.down_state.press_gate(self.down(), cx)
    }

    /// `key`: the letter that asked for it (the form takes its echo back out), `None` for a click.
    fn run_action(
        &mut self,
        a: Action,
        key: Option<char>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !disconnect::letters_active(self.down(), self.edit_open(), self.reconnecting()) {
            return;
        }
        match a {
            Action::Reconnect => {
                self.down_state.answer_banner(self.down());
                self.request_reconnect(window, cx)
            }
            Action::Edit => self.open_edit(key.unwrap_or('e'), window, cx),
            Action::Close => {
                self.cancel_auto_reconnect(cx);
                self.down_state.answer_banner(self.down());
                cx.emit(SshEvent::Close)
            }
        }
    }

    fn open_edit(&mut self, opener: char, window: &mut Window, cx: &mut Context<Self>) {
        if !self.down() {
            return;
        }
        self.cancel_auto_reconnect(cx);
        self.down_state.banner_aside = false;
        let t = &self.start.opts.target;
        let initial = [t.host.clone(), t.port.to_string(), t.user.clone()];
        self.down_state.edit = Some(EditForm::open(
            FormKind::Ssh,
            &initial,
            opener,
            |this: &mut SshView, ev, window, cx| this.on_edit_event(ev, window, cx),
            window,
            cx,
        ));
        cx.emit(SshEvent::WantsFocus);
        cx.notify();
    }

    fn on_edit_event(&mut self, ev: &FieldEvent, window: &mut Window, cx: &mut Context<Self>) {
        match self.down_state.handle_edit_event(self.down(), ev, cx) {
            EditAction::Submit => self.submit_edit(window, cx),
            EditAction::Cancel => self.close_edit(cx),
            EditAction::None => {}
        }
    }

    fn close_edit(&mut self, cx: &mut Context<Self>) {
        if self.down_state.close_edit(self.down()) {
            cx.emit(SshEvent::WantsFocus);
            cx.notify();
        }
    }

    fn submit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.down_state.validate_edit(self.down(), cx) {
            Some(Ok(t)) => self.retry_edited(t, window, cx),
            Some(Err(_)) => cx.notify(),
            None => {}
        }
    }

    /// Connect again to an edited host, port and user, in this same tab. A one-off: the bookmark is
    /// not changed. What the edit keeps and clears is [`SshStart::retarget`].
    fn retry_edited(&mut self, t: disconnect::Target, window: &mut Window, cx: &mut Context<Self>) {
        if !self.down() {
            return;
        }
        self.down_state.answer_banner(self.down());
        self._auto_reconnect_task = None;
        // The tab is an edited one from now on, even if the restart below is refused; the rest of the
        // down period (banner, question, form) ends only when a start actually happens.
        self.down_state.retarget(Some(&mut self.auto_reconnect));
        self.start.retarget(&t);
        // Another host: what the old one carried is not this pane's to say anything about.
        self.forward_memory.forget();
        cx.emit(SshEvent::TitleChanged);
        // The log of this attempt describes the edited host.
        if let Some(l) = self.settings.log.as_mut() {
            l.host = t.host.clone();
            l.title = self.start.label.clone();
        }
        self.kept = None;
        if self.restart_allowed() {
            self.start_connect(SavedSecrets::default(), StartKind::Edited, window, cx);
        }
    }

    fn on_banner_click(&mut self, c: Click, window: &mut Window, cx: &mut Context<Self>) {
        match c {
            Click::Act(a) => self.run_action(a, None, window, cx),
            Click::PlainSsh => self.connect_plain(window, cx),
            Click::CancelAutoReconnect => self.cancel_auto_reconnect(cx),
            Click::Submit => self.submit_edit(window, cx),
            Click::Back => self.close_edit(cx),
            Click::ToggleDetails => {
                self.down_state.details_open = !self.down_state.details_open;
                cx.notify();
            }
            // Only an RDP pane offers a certificate review.
            Click::TrustCertificate | Click::CloseReview => {}
        }
    }

    /// Bring a banner set aside with "not now" back (to the window's dialog when the pane is too
    /// small and focused).
    fn bring_banner_back(&mut self, cx: &mut Context<Self>) {
        self.down_state
            .bring_banner_back(self.down(), std::time::Instant::now());
        cx.emit(SshEvent::ClaimKeyboard);
        cx.notify();
    }

    /// The banner's question id while the session is down (one per down period).
    fn banner_id(&self) -> Option<QuestionId> {
        self.down_state.banner_id(self.down())
    }

    /// What the banner shows, handed to `f` (the drawing or the fit rule).
    fn with_banner<R>(&self, f: impl FnOnce(DownBanner<'_>) -> R) -> Option<R> {
        let reason = self.reason()?;
        let shown = reason.shown();
        let form = self.down_state.edit.as_ref().filter(|_| self.edit_open());
        let hint = disconnect::form_hint(self.start.bookmark_id.is_some(), self.start.private);
        let mut notes = Vec::new();
        let mut more = Vec::new();
        if self
            .down_state
            .gate
            .as_ref()
            .is_some_and(|g| g.note_visible(std::time::Instant::now()))
        {
            notes.push(disconnect::TOO_SOON.to_string());
        }
        if let Some(msg) = self.auto_reconnect.stopped_message() {
            more.push(msg.to_string());
        }
        if let Some((who, until)) = &self.waiting_for
            && std::time::Instant::now() < *until
        {
            notes.push(crate::reconnect_group::waiting_line(who));
        }
        let t = &self.start.opts.target;
        // A session that did not start: trying again, or plain SSH (nothing falls back by itself).
        let no_start = matches!(self.state, State::Failed(Reason::Session { .. }))
            && self.start.resilient.is_some()
            && !self.files_mode;
        Some(f(DownBanner {
            shown: &shown,
            try_again: no_start,
            plain_ssh: no_start,
            notes,
            more,
            reconnect_to: disconnect::target_label(&t.host, t.port),
            pending: self.reconnecting(),
            wait: None,
            auto_reconnect: self.auto_reconnect.countdown(std::time::Instant::now()),
            form,
            hint,
            cert: None,
            review_open: false,
            open_pins: false,
            details_open: self.down_state.details_open,
        }))
    }

    fn banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = self.theme.clone();
        let (family, size) = (self.settings.font.family.clone(), self.settings.font_size);
        self.with_banner(|m| {
            crate::banner::down_banner(
                &theme,
                family,
                size,
                m,
                cx,
                |this: &mut SshView, c, window, cx| this.on_banner_click(c, window, cx),
            )
        })
    }

    // ------------------------------------------------- the question in the window (rc.5 #2)

    /// The open prompt's id.
    fn prompt_id(&self) -> Option<QuestionId> {
        self.prompt.as_ref().map(|p| p.id)
    }

    /// The open security-key touch question's id (`touch_question`).
    fn touch_id(&self) -> Option<QuestionId> {
        touch_question(
            self.touch_waiting.as_ref(),
            self.prompt.is_some(),
            self.down(),
        )
    }

    /// The question this pane asks now, and whether the pane is big enough to show it
    /// (`pane_question`). A prompt comes first; then a security-key touch the agent waits for; the
    /// banner while the session is down.
    pub fn question(&self, cx: &App) -> Option<Question> {
        let pal = palette::current(cx);
        let touch = self
            .touch_id()
            .and(self.touch_waiting.as_ref())
            .map(|t| (t.id, t.shape()));
        let (id, kind, shape, set_aside) = match (&self.prompt, touch) {
            (Some(p), _) => (p.id, p.kind()?, self.prompt_shape(p, &pal), false),
            (None, Some((id, shape))) => (id, Kind::SecurityKeyTouch, shape, false),
            (None, None) => {
                let id = self.banner_id()?;
                let shape = self.with_banner(|m| crate::banner::down_banner_shape(&m))?;
                // The edit form is always a window: a banner holds no text field.
                let kind = if self.edit_open() {
                    Kind::EditRetry
                } else {
                    Kind::Disconnected
                };
                (
                    id,
                    kind,
                    shape,
                    self.down_state.banner_aside && !self.edit_open(),
                )
            }
        };
        let fits = kind != Kind::EditRetry
            && self.pane_size.is_none_or(|s| {
                crate::pane_question::fits(
                    &shape,
                    self.settings.font_size,
                    f32::from(s.width),
                    f32::from(s.height),
                )
            });
        Some(Question {
            id,
            kind,
            fits,
            set_aside,
        })
    }

    /// The handle the window's dialog tracks (see `dialog_focus`).
    pub fn dialog_focus(&self) -> FocusHandle {
        self.dialog_focus.clone()
    }

    /// Where the keyboard goes while the question is in the window: the question's field, else the
    /// dialog itself (a Yes / No question, the banner's letters).
    pub fn question_focus(&self, cx: &App) -> FocusHandle {
        if let Some(f) = self.prompt.as_ref().and_then(|p| p.fields.get(p.cur)) {
            return f.read(cx).focus_handle(cx);
        }
        self.down_state
            .banner_question_focus(self.down(), &self.dialog_focus, cx)
    }

    /// Every handle that belongs to the question in the window (its fields and the dialog).
    pub fn question_handles(&self, cx: &App) -> Vec<FocusHandle> {
        let mut v = self
            .down_state
            .banner_question_handles(self.down(), &self.dialog_focus, cx);
        if let Some(p) = &self.prompt {
            v.extend(p.fields.iter().map(|f| f.read(cx).focus_handle(cx)));
            if p.keep_method.is_some() {
                v.push(p.keep_focus.clone());
            }
        }
        v
    }

    /// What this pane records as answered: the last prompt or banner the user answered or
    /// cancelled here, and apart from it the last touch question that ended.
    pub fn answered(&self) -> crate::pane_question::Answered {
        crate::pane_question::Answered {
            question: self.down_state.answered,
            touch: self.touch_answered,
        }
    }

    /// The body of the window's dialog for question `id`: the same box (or banner) the pane draws,
    /// with the same fields. None when `id` is not this pane's open question any more.
    pub fn window_body(&mut self, id: QuestionId, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pal = palette::current(cx);
        if let Some(p) = &self.prompt {
            if p.id != id {
                return None;
            }
            for f in &p.fields {
                f.update(cx, |f, _| f.set_palette(pal));
            }
            // The text scrolls and the buttons stay in view when the window is short.
            let (shell, items, actions) = self.prompt_card_parts(p, &pal, cx);
            return Some(
                crate::ui::modal::fitted_body(
                    shell.w_full().shadow_none(),
                    "pane-question-scroll",
                    items,
                    actions,
                )
                .into_any_element(),
            );
        }
        if let Some(touch_id) = self.touch_id() {
            let touch = self.touch_waiting.as_ref().filter(|_| touch_id == id)?;
            return Some(self.touch_callout(touch, &pal).w_full().into_any_element());
        }
        if self.banner_id() != Some(id) {
            return None;
        }
        self.down_state
            .banner_shown(self.down(), std::time::Instant::now());
        let theme = self.theme.clone();
        let (family, size) = (self.settings.font.family.clone(), self.settings.font_size);
        self.with_banner(|m| {
            crate::banner::window_banner_body(
                id,
                &theme,
                family,
                size,
                m,
                cx,
                SshView::banner_id,
                SshView::on_banner_click,
            )
        })
    }

    /// A key pressed in the window's dialog for question `id` (before the field, if any, sees it).
    /// Esc is the question's own cancel or No (`pane_question::Kind::esc`); a Yes / No question and
    /// the banner read their keys here; anything else goes on to the field. A key for a question
    /// that is not open any more does nothing.
    pub fn window_key(
        &mut self,
        id: QuestionId,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        let plain = !m.control && !m.alt && !m.platform;
        let esc = ks.key == "escape" && plain && !m.shift;
        if let Some(p) = self.prompt.as_mut() {
            if !crate::pane_question::routes(id, Some(p.id)) {
                cx.stop_propagation();
                return;
            }
            if let Some(keys) = p.keys.as_mut() {
                cx.stop_propagation();
                let v = keys.key(&ks.key, plain, std::time::Instant::now());
                self.answer_yes_no(v, cx);
            } else if esc {
                // Refuse (a changed host key) or cancel: the same answer the pane's Esc or Refuse
                // button gives.
                cx.stop_propagation();
                if p.kind().map(Kind::esc) != Some(crate::pane_question::Esc::NotNow) {
                    self.cancel_prompt(cx);
                }
            }
            return;
        }
        if let Some(touch) = self.touch_id() {
            // A touch question has no field: Esc cancels the connection (the pane's own Esc), any
            // other key does nothing.
            cx.stop_propagation();
            if esc && crate::pane_question::routes(id, Some(touch)) {
                self.cancel_connect(cx);
            }
            return;
        }
        match self.down_state.handle_banner_window_key(
            id,
            self.down(),
            false,
            self.auto_reconnect.is_counting_down(),
            ev,
            cx,
        ) {
            BannerWindowKey::CloseEdit => self.close_edit(cx),
            BannerWindowKey::CancelAutoReconnect => self.cancel_auto_reconnect(cx),
            BannerWindowKey::SetAside => {
                cx.emit(SshEvent::WantsFocus);
                cx.notify();
            }
            BannerWindowKey::RunAction(a, key) => self.run_action(a, key, window, cx),
            BannerWindowKey::EnterReconnect => {
                self.down_state.answer_banner(self.down());
                self.request_reconnect(window, cx);
            }
            BannerWindowKey::CloseReview
            | BannerWindowKey::PassToField
            | BannerWindowKey::Swallow => {}
        }
    }

    /// The "save this password?" bar at the bottom of the tab. It is drawn over the terminal but
    /// never takes focus, ignores Enter, and holds the password only until the user chooses.
    fn offer_bar(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let offer = self.live_offer()?;
        let saving = offer.state != OfferState::Showing;
        let save_label = if offer.state == OfferState::WaitingForUnlock {
            "Waiting for unlock..."
        } else if saving {
            "Saving..."
        } else {
            "Save"
        };
        let label = crate::bar_text::offer_headline(&self.start.label);
        let details_open = offer.details_open;
        let row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(label),
            )
            .child(crate::ui::widgets::button(
                "offer-details",
                if details_open {
                    "Hide details"
                } else {
                    "Details"
                },
                crate::ui::widgets::ButtonKind::Ghost,
                true,
                pal,
                cx.listener(|this, _e, _w, cx| {
                    if let Some(o) = this.offer.as_mut() {
                        o.details_open = !o.details_open;
                    }
                    cx.notify();
                }),
            ))
            .child(crate::ui::widgets::button(
                "offer-save",
                save_label,
                crate::ui::widgets::ButtonKind::Primary,
                !saving,
                pal,
                cx.listener(|this, _e, _w, cx| this.accept_offer(cx)),
            ))
            .child(crate::ui::widgets::button(
                "offer-no",
                "Not now",
                crate::ui::widgets::ButtonKind::Secondary,
                true,
                pal,
                cx.listener(|this, _e, _w, cx| this.dismiss_offer(cx)),
            ));
        let bar = div()
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .bg(hsla(pal.raised))
            .border_t_1()
            .border_color(hsla(pal.accent))
            .text_color(hsla(pal.text))
            .text_size(px(T_SMALL))
            .children(details_open.then(|| {
                div()
                    .text_color(hsla(pal.text_dim))
                    .child(crate::bar_text::OFFER_DETAILS)
            }))
            .child(row);
        Some(bar.into_any_element())
    }

    /// This pane has a host to open files for: a running shell, not a Files pane. The right-click
    /// menu offers "Open files for this host" on the same condition.
    pub fn files_available(&self) -> bool {
        files_available(
            self.term.is_some(),
            self.files_mode,
            matches!(self.state, State::Running),
        )
    }

    /// Notices (failed forwards, refused saved password) drawn over the top of the tab.
    fn notice_bar(&self, pal: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        crate::banner::notice_stack(
            self.notices.iter().map(String::as_str).enumerate(),
            crate::banner::NoticeAnchor::TopRight,
            None,
            "notice",
            "notice-x",
            pal,
            cx,
            |this: &mut SshView, i, cx| {
                if i < this.notices.len() {
                    this.notices.remove(i);
                }
                cx.notify();
            },
        )
    }
}

impl crate::reconnect::AutoReconnectHost for SshView {
    fn auto_reconnect(&self) -> &crate::reconnect::AutoReconnect {
        &self.auto_reconnect
    }

    fn take_auto_reconnect_due(&mut self, generation: u64, now: std::time::Instant) -> bool {
        self.auto_reconnect.take_due(generation, now)
    }

    fn clear_auto_reconnect_task(&mut self) {
        self._auto_reconnect_task = None;
    }

    fn cancel_auto_reconnect(&mut self, cx: &mut Context<Self>) {
        SshView::cancel_auto_reconnect(self, cx);
    }

    fn bound_window(&self) -> Option<gpui::WindowId> {
        self.bound_window
    }

    fn auto_reconnect_can_tick(&self) -> bool {
        self.down() && !self.edit_open()
    }

    fn auto_reconnect_can_fire(&self) -> bool {
        self.down() && !self.edit_open() && !self.reconnecting()
    }

    fn trigger_auto_reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_reconnect(true, window, cx);
    }

    fn trigger_auto_reconnect_headless(&mut self, cx: &mut Context<Self>) {
        self.down_state.asked = Some(std::time::Instant::now());
        cx.emit(SshEvent::ReconnectRequested {
            auto: true,
            plain: false,
        });
        self.repaint_after(disconnect::RECONNECT_WAIT, cx);
        cx.notify();
    }
}

/// Keep the password of a quick-connect login (no bookmark yet, not private) for a bookmark saved
/// from it: only when the connection had no jump hops (the last answer typed could then be a jump
/// host's password, not this host's) and the password was typed for the method that logged in
/// (`typed_via`, from `TypedCapture::offer_via`: "password", or "keyboard-interactive" for exactly
/// one hidden password prompt, never a code round).
pub fn keeps_quick_password(
    has_bookmark: bool,
    private: bool,
    jump_hops: usize,
    last_method: Option<&str>,
    typed_via: Option<&str>,
) -> bool {
    !has_bookmark && !private && jump_hops == 0 && should_offer_save(true, last_method, typed_via)
}

/// A saved password may be offered for a bookmark only when it goes to the place the login went to.
pub fn offer_matches_login(saved: &Destination, login: &Destination) -> bool {
    saved == login
}

/// Host identity of an SSH pane for the Files toggle: its bookmark while pointing at the bookmark,
/// or its concrete target once retargeted via "Edit and retry" (or when opened without a bookmark).
fn host_key_for(start: &SshStart, edited: bool) -> crate::files_toggle::HostKey {
    match &start.bookmark_id {
        Some(b) if !edited => crate::files_toggle::HostKey::Bookmark(b.clone()),
        _ => crate::files_toggle::HostKey::Target {
            user: start.opts.target.user.clone(),
            host: start.opts.target.host.clone(),
            port: start.opts.target.port,
            private: start.private,
        },
    }
}

/// Starting options for opening a Files pane alongside an SSH shell pane. Once the shell pane has
/// been retargeted via "Edit and retry", the Files pane must not inherit the original bookmark's id
/// or saved-secret destination. Explicitly independent or retargeted panes also keep
/// `force_new_connection = true` so the Files pane does not pool with unrelated sessions.
fn start_for_files_of(start: &SshStart, edited: bool, independent: bool) -> SshStart {
    let mut s = start.clone();
    s.files = true;
    s.agent_forwarding = crate::agent_fwd::Plan::QUICK;
    // Files go over SSH, on a connection of their own beside a Mosh or Eternal Terminal session.
    s.resilient = None;
    s.plain = false;
    if edited {
        s.bookmark_id = None;
        s.destination = None;
    }
    if edited || independent {
        s.force_new_connection = true;
    }
    s.reuse_lease = None;
    s.ext_unattended = false;
    s
}

fn saved_password_was_refused(capture: &SharedCapture) -> bool {
    capture.lock().is_ok_and(|c| c.saved_password_refused)
}

fn map_sftp_error(e: nekoterm_core::ssh::sftp::SftpError) -> SshError {
    match e {
        nekoterm_core::ssh::sftp::SftpError::Ssh(s) => s,
        other => SshError::ConnectionLost(format!(
            "the server did not start the file service (SFTP): {other}"
        )),
    }
}

/// If a `reused` lease fails to open its channel (half-open transport or `MaxSessions` limit),
/// detach it from the pool and retry ONCE with a fresh unpooled connection.
#[allow(clippy::type_complexity)]
async fn open_with_stale_retry<T, Open, OpenFut, Reconnect, ReconnectFut>(
    lease: SharedSshLease,
    mut reused: bool,
    mut share_key: Option<SshShareKey>,
    allow_lending: bool,
    mut open: Open,
    reconnect: Reconnect,
) -> Result<
    (
        T,
        bool,
        Option<SshShareKey>,
        Option<SharedSshObserver>,
        tokio::sync::watch::Receiver<usize>,
        Vec<String>,
    ),
    SshError,
>
where
    Open: FnMut(SharedSshLease) -> OpenFut,
    OpenFut: std::future::Future<Output = Result<T, SshError>>,
    Reconnect: FnOnce() -> ReconnectFut,
    ReconnectFut: std::future::Future<Output = Result<Arc<SshConnection>, SshError>>,
{
    let obs = lease.observer();
    let count_rx = lease.subscribe_count();
    let conn = lease.conn().clone();
    let failures = if reused {
        Vec::new()
    } else {
        forward_failures(&conn.forwards())
    };
    match open(lease).await {
        Ok(val) => Ok((
            val,
            reused,
            share_key,
            allow_lending.then_some(obs),
            count_rx,
            failures,
        )),
        Err(err) if reused && !matches!(err, SshError::Cancelled) => {
            obs.detach();
            let fresh_conn = reconnect().await?;
            let fresh_lease = SharedSshLease::unpooled(fresh_conn.clone());
            let fresh_obs = fresh_lease.observer();
            let fresh_rx = fresh_lease.subscribe_count();
            let fresh_failures = forward_failures(&fresh_conn.forwards());
            reused = false;
            share_key = None;
            let val = open(fresh_lease).await?;
            Ok((
                val,
                reused,
                share_key,
                allow_lending.then_some(fresh_obs),
                fresh_rx,
                fresh_failures,
            ))
        }
        Err(err) => Err(err),
    }
}

/// Offer to save a typed password only when it can be the one that logged in: the tab belongs to a
/// bookmark, the user typed a password (`typed_via`: the method it was typed for, "password" or
/// "keyboard-interactive" for one hidden password prompt), and the last authentication method the
/// core announced is that same method. A wrong password followed by a login with another method is
/// never offered.
pub fn should_offer_save(
    has_bookmark: bool,
    last_method: Option<&str>,
    typed_via: Option<&str>,
) -> bool {
    has_bookmark
        && matches!(typed_via, Some("password" | "keyboard-interactive"))
        && last_method == typed_via
}

/// Does this question get the "Keep for this tab until I close it" box: the target host's
/// password question, or its keyboard-interactive round that asks for the account password and
/// nothing else.
fn keep_offered_method(req: &PromptReq) -> Option<&'static str> {
    match req {
        PromptReq::Password { req, .. }
            if crate::kept_password::offered_for_password(req.hop.index, req.hop.total) =>
        {
            Some("password")
        }
        PromptReq::Kbd { req, .. } if crate::kept_password::offered_for_round(req) => {
            Some("keyboard-interactive")
        }
        _ => None,
    }
}

/// The rows of a question's box (`SshView::prompt_card`) for the fit rule: `has_field`, the box
/// shows an answer field; `note`, the line under it; `yes_no`, the Yes / No buttons.
fn prompt_shape_of(
    req: Option<&PromptReq>,
    cur: usize,
    has_field: bool,
    note: Option<&str>,
    yes_no: bool,
    // The keychain status and the note about a lookup.
    (keychain, lookup): (Option<&str>, Option<&str>),
    pal: &Palette,
) -> Shape {
    let t = SshView::prompt_text(req, cur, keychain, lookup, pal);
    let mut rows = Vec::new();
    rows.push(match &t.server_hop {
        Some(h) => Row::text(&format!("SERVER  {h} asks:")),
        None => Row::text(&format!("NekoTerm  {}", t.title)),
    });
    if t.server_hop.is_some() {
        rows.push(Row::text(
            "The text below is written by the server, not by NekoTerm.",
        ));
    }
    rows.extend(t.lines.iter().map(|(l, _)| Row::text(l)));
    if has_field {
        rows.push(Row::text(&t.label));
        rows.push(Row::Field);
    }
    if let Some(n) = note {
        rows.push(Row::text(n));
    }
    // The "Keep for this tab" box sits on the hint's line (wrapping beside it), so it adds no row:
    // a question that fit its pane before must not move to the window because of it.
    rows.push(Row::text(&t.hint));
    // The app's buttons: 12 px each side and a border.
    if yes_no {
        let trust = match req {
            Some(PromptReq::Changed { .. }) => host_question::TRUST_CHANGED_LABEL,
            _ => host_question::TRUST_LABEL,
        };
        rows.push(Row::Pieces(vec![
            (host_question::CANCEL_LABEL.chars().count(), 26.0),
            (trust.chars().count(), 26.0),
        ]));
    }
    Shape {
        frame: PROMPT_FRAME,
        rows,
    }
}

/// Element ids for prompt fields (static strings per index).
fn shared_id(i: usize) -> gpui::SharedString {
    format!("ssh-prompt-field-{i}").into()
}

impl Render for SshView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for img in self.retired_files_images.drain(..) {
            let _ = window.drop_image(img);
        }
        // The status of the keychain may have changed since the question was asked: it drops or
        // gains its line here, and the fit rule and the box read the same value.
        if let Some(p) = self.prompt.as_mut() {
            p.keychain = crate::lasting_status::keychain_reason();
        }
        if self.bound_window != Some(window.window_handle().window_id()) {
            self.rebind_window_subs(window, cx);
        }
        // The banner comes up now: the quiet rule counts from here.
        self.down_state
            .banner_shown(self.down(), std::time::Instant::now());
        let t = self.theme.clone();
        let pal = palette::current(cx);
        let bgc = nekoterm_store::Color::new(t.background.r, t.background.g, t.background.b);
        let mut root = div()
            .id("ssh-view")
            .debug_selector(|| "ssh-view".to_string())
            .relative()
            .size_full()
            .bg(self
                .settings
                .host_fill(hsla(bgc), self.shown_term().is_some()))
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key));
        // A question this pane is too small for is shown in the window (when the pane is the focused
        // one; the root draws it) and the pane keeps a compact mark in its place.
        let too_small = self.question(cx).filter(|q| !q.fits).map(|q| q.kind);
        // The touch question's callout, when it fits the pane (else its mark stands in for it).
        let touch_shown = self
            .touch_id()
            .and(self.touch_waiting.as_ref())
            .filter(|_| too_small.is_none());
        #[cfg(feature = "test-hooks")]
        if self.unanswered_so_far(std::time::Instant::now()).is_some()
            && let Some(link) = self.link.as_mut()
            && !link.unanswered_logged
        {
            link.unanswered_logged = true;
            eprintln!("E2E_EVENT link_unanswered=1");
        }
        let link_strips = self.link_strips(&pal, cx);
        let body: AnyElement = match (self.shown_term().cloned(), &self.files) {
            (Some(term), _) => {
                if self.settings.ssh_resource_bar
                    && matches!(self.state, State::Running)
                    && !self.files_mode
                    && !self.start.private
                    && let Some(m) = &self.metrics
                {
                    let strip = div()
                        .id("ssh-resource-bar")
                        .flex_none()
                        .h(px(20.0))
                        .w_full()
                        .px(px(10.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .bg(hsla(pal.panel))
                        .border_b_1()
                        .border_color(hsla(pal.border))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(pal.text_dim))
                        .child(nekoterm_core::ssh::metrics::format_strip(m));
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .child(strip)
                        .child(div().flex_1().min_h_0().w_full().child(term.clone()))
                        .into_any_element()
                } else {
                    div()
                        .size_full()
                        .debug_selector(|| "ssh-term-body".to_string())
                        .child(term.clone())
                        .into_any_element()
                }
            }
            (None, Some((_, files))) => div().size_full().child(files.clone()).into_any_element(),
            (None, None) => {
                let to_c = |c: alacritty_terminal::vte::ansi::Rgb| {
                    nekoterm_store::Color::new(c.r, c.g, c.b)
                };
                let fg = to_c(t.foreground);
                let dim = to_c(t.tab_text_dim);
                let mut col = div().size_full().flex().flex_col().gap_1().p_4();
                col = col.child(self.text(
                    format!("NekoTerm SSH: {}", self.start.label),
                    to_c(t.ansi[15]),
                ));
                // Only the newest lines are drawn. Server banner text sits under a label naming its
                // source, each line prefixed with `| ` and in another colour than our own lines.
                let skip = self.log.len().saturating_sub(VISIBLE_LOG_LINES);
                if skip > 0 {
                    col = col.child(self.text(format!("({skip} older lines not shown)"), dim));
                }
                let mut last_server: Option<&str> = None;
                for l in self.log.iter().skip(skip) {
                    match &l.kind {
                        LogKind::Ours => {
                            last_server = None;
                            col = col.child(self.text(l.text.clone(), fg));
                        }
                        LogKind::Warning => {
                            last_server = None;
                            col = col
                                .child(self.text(format!("Warning: {}", l.text), to_c(t.ansi[11])));
                        }
                        LogKind::Server(src) => {
                            if last_server != Some(src.as_str()) {
                                col = col.child(self.text(
                                    format!("Message from the server {src} (not from NekoTerm):"),
                                    dim,
                                ));
                                last_server = Some(src.as_str());
                            }
                            col = col.child(self.text(format!("| {}", l.text), to_c(t.ansi[3])));
                        }
                    }
                }
                if let Some(touch) = touch_shown {
                    col = col.child(self.touch_callout(touch, &pal));
                } else if matches!(self.state, State::Connecting | State::Authenticating)
                    && self.prompt.is_none()
                {
                    col = col.child(self.text("Press Esc to cancel.", dim));
                }
                col.into_any_element()
            }
        };
        if let Some(strips) = link_strips {
            root = root.child(
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(strips)
                    .child(div().flex_1().min_h_0().w_full().child(body)),
            );
        } else {
            root = root.child(body);
        }
        if self.shown_term().is_none()
            && self.files.is_some()
            && let Some(touch) = touch_shown
        {
            root = root.child(
                div()
                    .absolute()
                    .top(px(12.0))
                    .left(px(16.0))
                    .right(px(16.0))
                    .child(self.touch_callout(touch, &pal)),
            );
        }
        if let Some(p) = &self.prompt {
            // Keep the answer field's colours in step with the theme.
            for f in &p.fields {
                f.update(cx, |f, _| f.set_palette(pal));
            }
            let b = match too_small {
                Some(k) => self.question_mark(k, &pal, cx),
                None => self.prompt_box(p, &pal, window, cx),
            };
            root = root.child(b);
        } else if let Some(k) = too_small {
            root = root.child(self.question_mark(k, &pal, cx));
        } else if let Some(b) = self.banner(cx) {
            root = root.child(b);
        }
        if let Some(n) = self.notice_bar(&pal, cx) {
            root = root.child(n);
        }
        if let Some(o) = self.offer_bar(&pal, cx) {
            root = root.child(o);
        }
        if let Some(c) = self.forwarding_chips(&pal, cx) {
            root = root.child(c);
        }
        root
    }
}

impl Drop for SshView {
    fn drop(&mut self) {
        // The pane is going: its browser goes with it and keeps what the server does not have.
        self._auto_reconnect_task = None;
        self.auto_reconnect.cancel();
        self.halt_x11_on_end();
        // The prompt's own drop answers "no" through its reply channels (senders drop).
        self.prompt = None;
        self.stop_agent_fwd_on_end();
        self.stop_and_clear_forwards();
    }
}

fn ssh_target_changed(prev: &SshStart, prev_edited: bool, next: &SshStart) -> bool {
    prev_edited
        || prev.opts.target.host != next.opts.target.host
        || prev.opts.target.port != next.opts.target.port
        || prev.opts.target.user != next.opts.target.user
        || prev.private != next.private
}

/// The X11 plan a connection of this view runs with: a Files pane (SFTP only, no shell) never
/// forwards.
fn x11_plan_for(files_mode: bool, wanted: crate::x11::Plan) -> crate::x11::Plan {
    if files_mode {
        crate::x11::Plan {
            mode: nekoterm_store::model::X11Mode::Off,
            source: wanted.source,
        }
    } else {
        wanted
    }
}

/// The agent-forwarding plan for a view: a Files pane (SFTP only, no shell) never forwards.
/// Does this attempt's connection carry X11 or agent forwarding? A Files pane forwards nothing
/// itself but may sit on a lease borrowed from a tab that does.
fn attempt_forwards(files_mode: bool, wants_forwarding: bool, borrowed_forwarding: bool) -> bool {
    (!files_mode && wants_forwarding) || borrowed_forwarding
}

fn agent_fwd_plan_for(files_mode: bool, wanted: crate::agent_fwd::Plan) -> crate::agent_fwd::Plan {
    if files_mode {
        crate::agent_fwd::Plan {
            enabled: false,
            source: wanted.source,
        }
    } else {
        wanted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::ssh::StrictHostKeyChecking as Strict;

    /// A start that carries everything a bookmark can put on it.
    fn loaded_start(policy: Strict) -> SshStart {
        let args = SshArgs {
            target: "bob@old.example".into(),
            ..Default::default()
        };
        let mut s =
            SshStart::from_args_in(&args, || Ok(Arc::new(SshConfig::default()))).expect("start");
        s.opts.startup_command = Some("rm -rf x".into());
        s.opts
            .forwards
            .push(nekoterm_core::ssh::ForwardSpec::Remote {
                bind_host: None,
                bind_port: 9000,
                dest_host: "127.0.0.1".into(),
                dest_port: 22,
            });
        s.opts.forward_x11 = true;
        s.opts.forward_x11_trusted = true;
        s.opts.forward_agent = true;
        s.x11 = crate::x11::Plan::for_bookmark(nekoterm_store::model::X11Mode::Restricted);
        s.agent_forwarding = crate::agent_fwd::Plan::for_bookmark(true);
        s.opts.env.push(("SECRET".into(), "v".into()));
        s.opts.target.host_key_alias = Some("alias.example".into());
        s.opts.target.identity_files = vec![PathBuf::from("id_ed25519")];
        s.opts.strict_host_key_checking = policy;
        s.post_login = Some("cd /srv".into());
        s.destination = Some(Destination::new("old.example", 22, "bob"));
        s.bookmark_id = Some("b1".into());
        s
    }

    fn edited() -> crate::disconnect::Target {
        crate::disconnect::Target {
            host: "new.example".into(),
            port: 2200,
            user: "eve".into(),
        }
    }

    #[test]
    fn an_edited_retry_clears_what_must_not_follow_the_user_to_another_host() {
        let mut s = loaded_start(Strict::No);
        s.retarget(&edited());
        let o = &s.opts;
        assert_eq!(
            (
                o.target.host.as_str(),
                o.target.port,
                o.target.user.as_str()
            ),
            ("new.example", 2200, "eve")
        );
        assert_eq!(o.startup_command, None);
        assert!(o.forwards.is_empty(), "no forward, remote ones included");
        assert!(!o.forward_x11 && !o.forward_x11_trusted);
        assert!(!o.forward_agent);
        assert!(o.env.is_empty());
        assert_eq!(o.target.host_key_alias, None);
        assert_eq!(s.post_login, None);
        assert_eq!(s.x11, crate::x11::Plan::QUICK);
        assert_eq!(s.agent_forwarding, crate::agent_fwd::Plan::QUICK);
        assert!(s.destination.is_none(), "no saved password, no save offer");
        assert_eq!(s.label, "eve@new.example");
    }

    #[test]
    fn a_command_line_tab_has_an_address_and_its_split_keeps_the_keys() {
        let args = |target: &str, user: Option<&str>, port| SshArgs {
            target: target.into(),
            user: user.map(str::to_string),
            port,
            ..SshArgs::default()
        };
        let text = |a: SshArgs| address_of_args(&a);
        assert_eq!(
            text(args("fixture", None, None)).as_deref(),
            Some("fixture")
        );
        assert_eq!(
            text(args("a@h.example:23", Some("b"), Some(24))).as_deref(),
            Some("b@h.example:24")
        );
        assert_eq!(
            text(args("a@[::1]:23", None, None)).as_deref(),
            Some("a@[::1]:23")
        );
        let cfg = || Ok(Arc::new(SshConfig::default()));
        let mut source = args("a@h.example", None, None);
        source.identity_files = vec![PathBuf::from("key")];
        let source = SshStart::from_args_in(&source, cfg).expect("start");
        let mut split =
            SshStart::from_args_in(&args("a@h.example", None, None), cfg).expect("start");
        split.take_identity_files_of(&source.opts);
        assert_eq!(split.opts.target.identity_files, [PathBuf::from("key")]);
        let mut other =
            SshStart::from_args_in(&args("a@x.example", None, None), cfg).expect("start");
        other.take_identity_files_of(&source.opts);
        assert!(other.opts.target.identity_files.is_empty());
    }

    #[test]
    fn the_connection_identity_changes_only_when_the_target_does() {
        let s = loaded_start(Strict::Ask);
        let id = s.connection_identity();
        // A reconnect to the same target runs the same start again.
        assert_eq!(s.clone().connection_identity(), id);
        // Saving a quick connect as a bookmark (what `SshView::adopt_bookmark` writes on the
        // start) moves nothing.
        let mut adopted = s.clone();
        adopted.bookmark_id = Some("bm-saved".into());
        adopted.destination = Some(Destination::new(
            &s.opts.target.host,
            s.opts.target.port,
            &s.opts.target.user,
        ));
        assert_eq!(adopted.connection_identity(), id);
        // Edit and retry to another host is another connection.
        let mut e = s.clone();
        e.retarget(&edited());
        assert_ne!(e.connection_identity(), id);
        // So is Edit and retry to the very same address: what the shell said before is not
        // known to be true of the new session.
        let mut same = s.clone();
        same.retarget(&crate::disconnect::Target {
            host: s.opts.target.host.clone(),
            port: s.opts.target.port,
            user: s.opts.target.user.clone(),
        });
        assert_ne!(same.connection_identity(), id);
        assert_ne!(same.connection_identity(), e.connection_identity());
        // A login name typed for a target without one is a new login (it is typed before the
        // shell runs, so nothing learned is lost).
        let mut u = s.clone();
        u.set_user("someone-else");
        assert_ne!(u.connection_identity(), id);
    }

    #[test]
    fn an_edited_retry_keeps_the_keys_and_never_loosens_the_host_key_policy() {
        let mut s = loaded_start(Strict::AcceptNew);
        s.retarget(&edited());
        assert_eq!(
            s.opts.target.identity_files,
            vec![PathBuf::from("id_ed25519")]
        );
        assert_eq!(
            s.bookmark_id.as_deref(),
            Some("b1"),
            "still the bookmark's tab"
        );
        assert_eq!(
            s.opts.strict_host_key_checking,
            Strict::Ask,
            "looser becomes Ask"
        );
        for p in [Strict::Yes, Strict::Ask] {
            let mut s = loaded_start(p);
            s.retarget(&edited());
            assert_eq!(
                s.opts.strict_host_key_checking, p,
                "never looser than it was"
            );
        }
    }

    #[test]
    fn retargeted_pane_does_not_impersonate_original_bookmark_in_files_toggle_or_start() {
        let mut s = loaded_start(Strict::Ask);
        assert_eq!(
            host_key_for(&s, false),
            crate::files_toggle::HostKey::Bookmark("b1".into())
        );
        s.retarget(&edited());
        assert_eq!(
            host_key_for(&s, true),
            crate::files_toggle::HostKey::Target {
                user: "eve".into(),
                host: "new.example".into(),
                port: 2200,
                private: false,
            },
            "edited retry must key Files by the edited target, not the original bookmark"
        );
        let fstart = start_for_files_of(&s, true, true);
        assert!(fstart.files);
        assert_eq!(fstart.bookmark_id, None);
        assert_eq!(fstart.destination, None);
        assert!(fstart.force_new_connection);
        assert_eq!(fstart.opts.target.host, "new.example");
    }

    #[test]
    fn start_for_files_of_clears_nothing_for_unshared_bookmark_and_retarget_clears_reuse_lease() {
        let mut s = loaded_start(Strict::Ask);
        assert!(!s.force_new_connection);
        assert!(s.reuse_lease.is_none());
        s.retarget(&edited());
        assert!(s.force_new_connection);
        assert!(s.reuse_lease.is_none());
    }

    #[test]
    fn files_on_a_borrowed_forwarding_connection_count_as_forwarding() {
        assert!(!attempt_forwards(false, false, false));
        assert!(attempt_forwards(false, true, false));
        assert!(
            !attempt_forwards(true, true, false),
            "a Files pane forwards nothing itself"
        );
        assert!(
            attempt_forwards(true, false, true),
            "but it must not lend the grant on"
        );
        let m = ConnMode::decide(&ModeInputs {
            sharing_enabled: true,
            forwarding: attempt_forwards(true, false, true),
            ..ModeInputs::default()
        });
        assert!(!m.lends_to_split());
        assert!(m.lends_to_files());
    }

    #[test]
    fn the_banner_letters_belong_to_the_down_states_only() {
        let down = [
            State::Ended(SessionEnd::ClosedByRemote),
            State::Failed(Reason::Refused),
        ];
        let up = [
            State::Connecting,
            State::Authenticating,
            State::Running,
            State::Closed,
        ];
        for s in &down {
            assert!(
                s.is_down() && disconnect::letters_active(s.is_down(), false, false),
                "{s:?}"
            );
            assert!(
                !disconnect::letters_active(s.is_down(), true, false),
                "form open: {s:?}"
            );
        }
        for s in &up {
            assert!(
                !s.is_down() && !disconnect::letters_active(s.is_down(), false, false),
                "{s:?}"
            );
        }
    }

    #[test]
    fn a_files_pane_never_forwards_x11_whatever_the_bookmark_says() {
        use nekoterm_store::model::X11Mode;
        for mode in [X11Mode::Off, X11Mode::Restricted, X11Mode::Trusted] {
            let wanted = crate::x11::Plan::for_bookmark(mode);
            assert_eq!(x11_plan_for(true, wanted).mode, X11Mode::Off);
            assert_eq!(x11_plan_for(false, wanted).mode, mode);
        }
    }

    #[test]
    fn a_files_pane_never_forwards_agent_whatever_the_bookmark_says() {
        for enabled in [false, true] {
            let wanted = crate::agent_fwd::Plan::for_bookmark(enabled);
            assert!(!agent_fwd_plan_for(true, wanted).enabled);
            assert_eq!(agent_fwd_plan_for(false, wanted).enabled, enabled);
        }
    }

    #[test]
    fn the_offer_countdown_does_not_run_while_a_save_waits_for_the_unlock_dialog() {
        assert!(offer_expires(false));
        assert!(!offer_expires(true));
    }

    #[test]
    fn the_save_offer_needs_a_bookmark_a_typed_password_and_a_password_login() {
        let pw = Some("password");
        assert!(should_offer_save(true, Some("password"), pw));
        assert!(
            !should_offer_save(false, Some("password"), pw),
            "quick connect has no bookmark to save into"
        );
        assert!(
            !should_offer_save(true, Some("password"), None),
            "nothing typed (the saved one worked)"
        );
        for m in ["publickey", "agent", "keyboard-interactive"] {
            assert!(
                !should_offer_save(true, Some(m), pw),
                "{m}: a wrong password must not be offered after another method succeeded"
            );
        }
        assert!(!should_offer_save(true, None, pw));
    }

    /// Owner report (rc.4): a password typed into the one hidden "Password:" prompt of a
    /// keyboard-interactive login (a PAM server) was never offered for saving.
    #[test]
    fn a_password_typed_for_a_keyboard_interactive_login_is_offered() {
        let kbd = Some("keyboard-interactive");
        assert!(should_offer_save(true, kbd, kbd));
        assert!(!should_offer_save(false, kbd, kbd), "no bookmark");
        assert!(
            !should_offer_save(true, Some("password"), kbd),
            "typed for keyboard-interactive, logged in with another password"
        );
        assert!(
            !should_offer_save(true, kbd, Some("password")),
            "a password typed for the password method, then a keyboard-interactive login (a code)"
        );
        for m in ["publickey", "agent"] {
            assert!(!should_offer_save(true, Some(m), kbd), "{m}");
        }
    }

    /// Scrub 2 B3-1: a quick connect that logged in by one hidden keyboard-interactive password
    /// prompt offers the password for "Save as bookmark", as the bookmark path already does.
    #[test]
    fn a_quick_connect_keyboard_interactive_password_is_kept() {
        let kbd = "keyboard-interactive";
        assert!(keeps_quick_password(false, false, 0, Some(kbd), Some(kbd)));
        assert!(
            !keeps_quick_password(false, false, 1, Some(kbd), Some(kbd)),
            "jump host"
        );
        assert!(
            !keeps_quick_password(false, true, 0, Some(kbd), Some(kbd)),
            "private"
        );
        assert!(
            !keeps_quick_password(true, false, 0, Some(kbd), Some(kbd)),
            "bookmark tab"
        );
    }

    #[test]
    fn a_quick_password_is_kept_only_for_a_direct_password_login() {
        assert!(keeps_quick_password(
            false,
            false,
            0,
            Some("password"),
            Some("password")
        ));
        // Through a jump host the last answer typed may be that host's password.
        assert!(!keeps_quick_password(
            false,
            false,
            1,
            Some("password"),
            Some("password")
        ));
        assert!(!keeps_quick_password(
            false,
            false,
            2,
            Some("password"),
            Some("password")
        ));
        assert!(
            !keeps_quick_password(false, true, 0, Some("password"), Some("password")),
            "private"
        );
        assert!(
            !keeps_quick_password(true, false, 0, Some("password"), Some("password")),
            "a bookmark tab"
        );
        assert!(!keeps_quick_password(
            false,
            false,
            0,
            Some("publickey"),
            Some("publickey")
        ));
        assert!(!keeps_quick_password(false, false, 0, None, None));
        // Typed for one method, logged in with another (a wrong password, then a code round).
        let kbd = Some("keyboard-interactive");
        assert!(!keeps_quick_password(
            false,
            false,
            0,
            Some("password"),
            kbd
        ));
        assert!(!keeps_quick_password(
            false,
            false,
            0,
            kbd,
            Some("password")
        ));
        assert!(!keeps_quick_password(false, false, 0, kbd, None));
    }

    #[test]
    fn a_password_is_offered_only_for_the_place_it_was_typed_for() {
        let login = Destination::new("web.example", 22, "alice");
        assert!(offer_matches_login(
            &Destination::new("web.example", 22, "alice"),
            &login
        ));
        assert!(!offer_matches_login(
            &Destination::new("web.example", 2222, "alice"),
            &login
        ));
        assert!(!offer_matches_login(
            &Destination::new("web.example", 22, "bob"),
            &login
        ));
        assert!(!offer_matches_login(
            &Destination::new("other.example", 22, "alice"),
            &login
        ));
    }

    #[test]
    fn only_a_target_with_no_user_anywhere_asks_for_one() {
        let cfg = Arc::new(SshConfig::parse(
            "Host web\n  User alice\n",
            std::path::Path::new("config"),
            std::path::Path::new("."),
        ));
        let asks = |target: &str, user: Option<&str>| {
            let (o, _) = resolve_in(
                &SshArgs {
                    target: target.into(),
                    user: user.map(str::to_string),
                    ..SshArgs::default()
                },
                || Ok(cfg.clone()),
            )
            .expect("resolve");
            o.target.ask_user
        };
        assert!(asks("plain.example.org", None), "nobody said who");
        assert!(asks("plain.example.org:2222", None));
        assert!(!asks("bob@plain.example.org", None), "user@host");
        assert!(!asks("plain.example.org", Some("bob")), "the User field");
        assert!(!asks("web", None), "ssh_config User");
    }

    #[test]
    fn quick_connect_inherits_global_ssh_defaults_unless_ssh_config_overrides() {
        let cfg = Arc::new(SshConfig::parse(
            "Host custom\n  ConnectTimeout 7\n  ServerAliveInterval 55\n",
            std::path::Path::new("config"),
            std::path::Path::new("."),
        ));
        let mut s = nekoterm_store::settings::AppSettings::default();
        crate::connect::mapping::set_ssh_connect_timeout_secs(&mut s, 42);
        crate::connect::mapping::set_ssh_keepalive_secs(&mut s, 19);

        let (plain_opts, _) = resolve_in_with(
            &SshArgs {
                target: "alice@plain.example".into(),
                ..SshArgs::default()
            },
            Some(&s),
            || Ok(cfg.clone()),
        )
        .expect("resolve plain");
        assert_eq!(plain_opts.connect_timeout_secs, 42);
        assert_eq!(plain_opts.keepalive_interval_secs, Some(19));

        let (custom_opts, _) = resolve_in_with(
            &SshArgs {
                target: "alice@custom".into(),
                ..SshArgs::default()
            },
            Some(&s),
            || Ok(cfg.clone()),
        )
        .expect("resolve custom");
        assert_eq!(custom_opts.connect_timeout_secs, 7);
        assert_eq!(custom_opts.keepalive_interval_secs, Some(55));
    }

    /// rc.5 on-screen check: the tab and the dialog titles said "<local account>@host" before the
    /// user name was asked for, and kept saying it after "testuser" was typed.
    #[test]
    fn the_label_names_no_user_until_one_is_typed() {
        let cfg = Arc::new(SshConfig::parse(
            "",
            std::path::Path::new("config"),
            std::path::Path::new("."),
        ));
        let start = |target: &str| {
            SshStart::from_args_in(
                &SshArgs {
                    target: target.into(),
                    ..SshArgs::default()
                },
                || Ok(cfg.clone()),
            )
            .expect("resolve")
        };
        let mut s = start("plain.example.org");
        assert!(s.opts.target.ask_user);
        assert_eq!(s.label, "plain.example.org", "no guessed user in the label");
        assert!(!s.typed_user);
        s.set_user("testuser");
        assert_eq!(s.label, "testuser@plain.example.org");
        assert_eq!(s.opts.target.user, "testuser");
        assert!(!s.opts.target.ask_user && s.typed_user);
        // A user given in the target is named from the start.
        assert_eq!(
            start("bob@plain.example.org").label,
            "bob@plain.example.org"
        );
    }

    /// rc.5 on-screen check: a split of a pane whose user name was typed asked for it again.
    #[test]
    fn a_split_to_the_same_host_reuses_the_typed_user() {
        let cfg = Arc::new(SshConfig::parse(
            "",
            std::path::Path::new("config"),
            std::path::Path::new("."),
        ));
        let start = |target: &str| {
            SshStart::from_args_in(
                &SshArgs {
                    target: target.into(),
                    ..SshArgs::default()
                },
                || Ok(cfg.clone()),
            )
            .expect("resolve")
        };
        let mut s = start("plain.example.org");
        assert!(s.reuse_typed_user(Some(("testuser", "plain.example.org", 22))));
        assert!(!s.opts.target.ask_user);
        assert_eq!(s.opts.target.user, "testuser");
        assert_eq!(s.label, "testuser@plain.example.org");
        assert!(s.typed_user, "a split of the split reuses it too");
        // Another host or port, no typed user, or a target that says its user: unchanged.
        let mut s = start("plain.example.org");
        assert!(!s.reuse_typed_user(Some(("testuser", "other.example.org", 22))));
        assert!(!s.reuse_typed_user(Some(("testuser", "plain.example.org", 2222))));
        assert!(!s.reuse_typed_user(None));
        assert!(s.opts.target.ask_user);
        let mut s = start("bob@plain.example.org");
        assert!(!s.reuse_typed_user(Some(("testuser", "plain.example.org", 22))));
        assert_eq!(s.opts.target.user, "bob");
    }

    #[test]
    fn ssh_config_cannot_switch_x11_forwarding_on_for_quick_connect() {
        let cfg = Arc::new(SshConfig::parse(
            "Host *\n  ForwardX11 yes\n  ForwardX11Trusted yes\n",
            std::path::Path::new("config"),
            std::path::Path::new("."),
        ));
        // The config itself says yes (so the test would notice if the mapping stopped mattering).
        assert!(
            cfg.resolve("h", None, None)
                .expect("ok")
                .options
                .forward_x11
        );
        let (o, _) = resolve_in(
            &SshArgs {
                target: "u@h".into(),
                ..SshArgs::default()
            },
            || Ok(cfg.clone()),
        )
        .expect("resolve");
        assert!(!o.forward_x11);
    }

    #[test]
    fn ssh_config_cannot_switch_agent_forwarding_on_for_quick_connect() {
        let cfg = Arc::new(SshConfig::parse(
            "Host *\n  ForwardAgent yes\n",
            std::path::Path::new("config"),
            std::path::Path::new("."),
        ));
        assert!(
            cfg.resolve("h", None, None)
                .expect("ok")
                .options
                .forward_agent
        );
        let (o, _) = resolve_in(
            &SshArgs {
                target: "u@h".into(),
                ..SshArgs::default()
            },
            || Ok(cfg.clone()),
        )
        .expect("resolve");
        assert!(!o.forward_agent);
    }

    #[test]
    fn target_syntax_resolves_without_a_config_file() {
        // With no ssh_config at all (`resolve` passes an empty one), plain host specs resolve.
        let (o, label) = resolve(&SshArgs {
            target: "alice@example.org:2222".into(),
            ..SshArgs::default()
        })
        .expect("resolve");
        assert_eq!(
            (
                o.target.host.as_str(),
                o.target.user.as_str(),
                o.target.port
            ),
            ("example.org", "alice", 2222)
        );
        assert_eq!(label, "alice@example.org");
        let (o, _) = resolve(&SshArgs {
            target: "example.org".into(),
            port: Some(2200),
            user: Some("bob".into()),
            ..SshArgs::default()
        })
        .expect("resolve");
        assert_eq!((o.target.user.as_str(), o.target.port), ("bob", 2200));
        assert!(resolve(&SshArgs::default()).is_err());
        // A hostile target typed into quick connect or passed on the command line is refused
        // before any command could be built from it.
        for bad in [
            "x;touch /tmp/nekoterm-pwned;",
            "$(id)@host",
            "-oProxyCommand=id",
            "a b",
        ] {
            assert!(
                resolve(&SshArgs {
                    target: bad.into(),
                    ..SshArgs::default()
                })
                .is_err(),
                "{bad:?}"
            );
        }
        assert!(
            resolve(&SshArgs {
                target: "host".into(),
                user: Some("a;b".into()),
                ..SshArgs::default()
            })
            .is_err()
        );
    }

    #[test]
    fn a_password_in_the_address_is_refused_and_never_echoed() {
        for bad in [
            "alice:hunter2@example.org",
            "alice:hunter2@example.org:2222",
            "bob:@example.org",
        ] {
            let e = resolve(&SshArgs {
                target: bad.into(),
                ..SshArgs::default()
            })
            .expect_err(bad);
            assert!(e.contains("password") && !e.contains("hunter2"), "{e}");
        }
        let e = resolve(&SshArgs {
            target: "example.org".into(),
            user: Some("al:ice".into()),
            ..SshArgs::default()
        })
        .expect_err("explicit user");
        assert!(e.contains("password"));
        assert!(
            resolve(&SshArgs {
                target: "alice@example.org:2222".into(),
                ..SshArgs::default()
            })
            .is_ok()
        );
        assert_eq!(
            strip_target_password("alice:hunter2@example.org:22"),
            "alice@example.org:22"
        );
        assert_eq!(
            strip_target_password("alice@example.org"),
            "alice@example.org"
        );
        assert_eq!(strip_target_password("  example.org "), "example.org");
        assert!(!strip_target_password("a:b:c@h").contains('b'));
    }

    #[test]
    fn a_hidden_shared_chip_cannot_keep_its_popover_open() {
        use ForwardingPopover as P;
        assert_eq!(popover_after(false, P::Shared), P::None);
        assert_eq!(popover_after(true, P::Shared), P::Shared);
        assert_eq!(
            popover_after(false, P::X11),
            P::X11,
            "other popovers are theirs"
        );
        assert_eq!(popover_after(false, P::None), P::None);
    }

    /// A connection stand-in that counts its stops and hands out real pane holds.
    struct Neighbours {
        stops: std::sync::atomic::AtomicUsize,
        holders: nekoterm_core::ssh::PaneHolders,
    }

    impl Neighbours {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                stops: std::sync::atomic::AtomicUsize::new(0),
                holders: nekoterm_core::ssh::PaneHolders::default(),
            })
        }

        fn stops(&self) -> usize {
            self.stops.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl LiveSshConn for Neighbours {
        fn is_closed(&self) -> bool {
            false
        }
        fn forwards(&self) -> Vec<nekoterm_core::ssh::ForwardInfo> {
            Vec::new()
        }
        fn stop_forwards(&self) {
            self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn hold(&self) -> Option<nekoterm_core::ssh::PaneHold> {
            Some(self.holders.hold())
        }
        fn backend(
            self: Arc<Self>,
            _active: Arc<std::sync::atomic::AtomicBool>,
            _label: String,
        ) -> Arc<dyn crate::forwards_ui::ForwardBackend> {
            unimplemented!("not used by these tests")
        }
    }

    #[test]
    fn the_first_of_two_panes_to_end_leaves_the_tunnels_running() {
        let c = Neighbours::new();
        let a = LiveConn::with_conn(c.clone());
        let b = LiveConn::with_conn(c.clone());
        release_connection(Some(a));
        assert_eq!(c.stops(), 0, "a neighbour is still on the connection");
        release_connection(Some(b));
        assert_eq!(c.stops(), 1, "the last one to leave ends them");
    }

    #[test]
    fn a_pane_counted_before_its_channel_opens_protects_the_tunnels() {
        let c = Neighbours::new();
        let neighbour = LiveConn::with_conn(c.clone());
        // The new pane has the lease and is opening its channel: its hold is already taken.
        let early = c.hold().expect("a hold");
        release_connection(Some(neighbour));
        assert_eq!(c.stops(), 0, "the connecting pane counts");
        let mine = LiveConn::with_hold(c.clone(), keep_hold(early, 7, 7, unreachable_hold));
        release_connection(Some(mine));
        assert_eq!(c.stops(), 1);
    }

    fn unreachable_hold() -> nekoterm_core::ssh::PaneHold {
        nekoterm_core::ssh::PaneHolders::default().hold()
    }

    #[test]
    fn a_hold_moves_to_the_connection_the_attempt_ended_on() {
        let first = nekoterm_core::ssh::PaneHolders::default();
        let second = nekoterm_core::ssh::PaneHolders::default();
        let early = first.hold();
        let kept = keep_hold(early, 1, 2, || second.hold());
        assert_eq!(first.count(), 0, "the replaced connection is let go");
        assert_eq!(second.count(), 1);
        drop(kept);
        let again = first.hold();
        let same = keep_hold(again, 1, 1, || second.hold());
        assert_eq!((first.count(), second.count()), (1, 0), "kept, not doubled");
        drop(same);
    }

    #[test]
    fn forwarding_popover_toggle_closes_other_popover() {
        let mut p = ForwardingPopover::None;
        p.toggle(ForwardingPopover::X11);
        assert_eq!(p, ForwardingPopover::X11);
        p.toggle(ForwardingPopover::Agent);
        assert_eq!(p, ForwardingPopover::Agent);
        p.toggle(ForwardingPopover::X11);
        assert_eq!(p, ForwardingPopover::X11);
        p.toggle(ForwardingPopover::X11);
        assert_eq!(p, ForwardingPopover::None);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn reconnect_and_cancel_stop_previous_agent_forward_synchronously(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FakeConn(AtomicUsize);
        impl crate::agent_fwd::StopAgentForwarding for FakeConn {
            fn stop_agent_forwarding(&self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let start = SshStart {
            opts: ConnectOptions::new("", 22, "tester"),
            label: "empty".into(),
            post_login: None,
            bookmark_id: None,
            destination: None,
            notices: Vec::new(),
            x11: crate::x11::Plan::QUICK,
            agent_forwarding: crate::agent_fwd::Plan::QUICK,
            files: false,
            private: false,
            pending_history: None,
            typed_user: false,
            keyed_address: None,
            degraded_secrets: false,
            external: Default::default(),
            ext_unattended: false,
            force_new_connection: false,
            reuse_lease: None,
            retargets: Default::default(),
            resilient: None,
            plain: false,
        };
        let (view, cx) = cx.add_window_view(|window, cx| {
            SshView::new(
                start,
                SavedSecrets::default(),
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();

        // 1. Cancel synchronously stops a held connection via Weak<dyn StopAgentForwarding>.
        let held_cancel = Arc::new(FakeConn(AtomicUsize::new(0)));
        let held_cancel_dyn: Arc<dyn crate::agent_fwd::StopAgentForwarding + Send + Sync> =
            held_cancel.clone();
        let weak_cancel = Arc::downgrade(&held_cancel_dyn);
        view.update(cx, |v, cx| {
            v.agent_fwd_conn = Some(weak_cancel);
            v.cancel_connect(cx);
            assert_eq!(
                held_cancel.0.load(Ordering::SeqCst),
                1,
                "cancel_connect must stop agent forwarding synchronously even while Arc is held"
            );
            assert!(v.agent_fwd_conn.is_none());
        });

        // 2. Reconnect (`start_connect`) synchronously stops a held connection as well.
        let held_reconnect = Arc::new(FakeConn(AtomicUsize::new(0)));
        let held_reconnect_dyn: Arc<dyn crate::agent_fwd::StopAgentForwarding + Send + Sync> =
            held_reconnect.clone();
        let weak_reconnect = Arc::downgrade(&held_reconnect_dyn);
        cx.update(|window, app| {
            view.update(app, |v, cx| {
                v.agent_fwd_conn = Some(weak_reconnect);
                v.start_connect(SavedSecrets::default(), StartKind::RestartSame, window, cx);
                assert_eq!(
                    held_reconnect.0.load(Ordering::SeqCst),
                    1,
                    "start_connect must stop previous agent forwarding synchronously even while Arc is held"
                );
                assert!(v.agent_fwd_conn.is_none());
            });
        });
    }

    #[test]
    fn ssh_target_changed_detects_destination_changes_and_edited() {
        let a = SshStart::from_args_in(
            &SshArgs {
                target: "alice@one.example:22".into(),
                ..Default::default()
            },
            || Ok(Arc::new(SshConfig::default())),
        )
        .expect("start a");
        let same = a.clone();
        assert!(!ssh_target_changed(&a, false, &same));
        assert!(ssh_target_changed(&a, true, &same));

        let mut diff_host = a.clone();
        diff_host.opts.target.host = "two.example".into();
        assert!(ssh_target_changed(&a, false, &diff_host));

        let mut diff_port = a.clone();
        diff_port.opts.target.port = 2222;
        assert!(ssh_target_changed(&a, false, &diff_port));

        let mut diff_user = a.clone();
        diff_user.opts.target.user = "bob".into();
        assert!(ssh_target_changed(&a, false, &diff_user));

        let mut diff_private = a.clone();
        diff_private.private = true;
        assert!(ssh_target_changed(&a, false, &diff_private));
    }

    #[cfg(not(windows))]
    fn test_ssh_start(target: &str) -> SshStart {
        SshStart::from_args_in(
            &SshArgs {
                target: target.into(),
                ..Default::default()
            },
            || Ok(Arc::new(SshConfig::default())),
        )
        .expect("start")
    }

    #[cfg(not(windows))]
    fn set_auto_reconnect_global(cx: &mut gpui::VisualTestContext, enabled: bool) {
        cx.update(|_, app| {
            let mut s = nekoterm_store::settings::AppSettings::default();
            crate::reconnect::set_enabled(&mut s, enabled);
            app.set_global(crate::app::SettingsGlobal(Arc::new(s)));
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn disabling_auto_reconnect_cancels_active_countdown_in_ssh_view(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = SshView::new(
                test_ssh_start("alice@one.example"),
                SavedSecrets::default(),
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                w,
                cx,
            );
            v._connect = None;
            v._pump = None;
            v
        });
        set_auto_reconnect_global(cx, true);

        let requested = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let req_c = requested.clone();
        cx.update(|_, app| {
            app.subscribe(&view, move |_, ev: &SshEvent, _| {
                if matches!(ev, SshEvent::ReconnectRequested { .. }) {
                    req_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .detach();
        });

        let gen_id = view.update(cx, |v, cx| {
            v.auto_reconnect.on_connected();
            v.state = State::Failed(Reason::ConnectionLost("drop".into()));
            let now = std::time::Instant::now();
            let (g, _) = v
                .auto_reconnect
                .on_disconnect(
                    Transport::Ssh,
                    &Reason::ConnectionLost("drop".into()),
                    true,
                    false,
                    now,
                )
                .expect("should arm");
            cx.notify();
            g
        });
        assert!(view.read_with(cx, |v, _| v.auto_reconnect.is_counting_down()));

        // Disable setting and invoke fire_auto_reconnect: must cancel instead of firing.
        set_auto_reconnect_global(cx, false);
        cx.update(|w, app| {
            view.update(app, |v, cx| {
                crate::reconnect::fire_auto_reconnect(v, gen_id, w, cx)
            });
        });
        assert!(!view.read_with(cx, |v, _| v.auto_reconnect.is_counting_down()));
        assert!(!view.read_with(cx, |v, _| v.is_auto_reconnect_attempting()));
        assert_eq!(requested.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn ssh_view_restart_with_new_destination_resets_ever_connected(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = SshView::new(
                test_ssh_start("alice@one.example"),
                SavedSecrets::default(),
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                w,
                cx,
            );
            v._connect = None;
            v._pump = None;
            v
        });
        set_auto_reconnect_global(cx, true);

        view.update(cx, |v, _| {
            v.auto_reconnect.on_connected();
            v.state = State::Failed(Reason::ConnectionLost("drop".into()));
        });
        assert!(view.read_with(cx, |v, _| v.auto_reconnect.ever_connected()));

        cx.update(|w, app| {
            view.update(app, |v, cx| {
                v.restart(
                    test_ssh_start("alice@two.example"),
                    SavedSecrets::default(),
                    w,
                    cx,
                );
                v._connect = None;
                v._pump = None;
                v.on_msg(
                    UiMsg::Connected(
                        Err(SshError::Timeout { stage: "connect" }),
                        80,
                        24,
                        Vec::new(),
                    ),
                    cx,
                );
            });
        });

        assert!(!view.read_with(cx, |v, _| v.auto_reconnect.ever_connected()));
        assert!(!view.read_with(cx, |v, _| v.auto_reconnect.is_counting_down()));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn ssh_view_interactive_prompt_timeout_suppresses_auto_reconnect(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = SshView::new(
                test_ssh_start("alice@one.example"),
                SavedSecrets::default(),
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                w,
                cx,
            );
            v._connect = None;
            v._pump = None;
            v
        });
        set_auto_reconnect_global(cx, true);

        cx.update(|_w, app| {
            view.update(app, |v, cx| {
                v.auto_reconnect.on_connected();
                let (reply, _rx) = oneshot::channel();
                v.make_prompt(
                    PromptReq::Password {
                        req: PasswordRequest {
                            hop: nekoterm_core::ssh::Hop {
                                host: "one.example".into(),
                                port: 22,
                                user: "alice".into(),
                                index: 0,
                                total: 1,
                            },
                            attempt: 1,
                            refused_before: None,
                        },
                        reply,
                    },
                    cx,
                );
                v.on_msg(
                    UiMsg::Connected(Err(SshError::Timeout { stage: "auth" }), 80, 24, Vec::new()),
                    cx,
                );
            });
        });

        assert!(!view.read_with(cx, |v, _| v.auto_reconnect.is_counting_down()));
        assert_eq!(view.read_with(cx, |v, _| v.auto_reconnect.attempts()), 0);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn ssh_view_security_key_touch_timeout_suppresses_auto_reconnect(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = SshView::new(
                test_ssh_start("alice@one.example"),
                SavedSecrets::default(),
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                w,
                cx,
            );
            v._connect = None;
            v._pump = None;
            v
        });
        set_auto_reconnect_global(cx, true);

        cx.update(|_w, app| {
            view.update(app, |v, cx| {
                v.auto_reconnect.on_connected();
                v.on_msg(
                    UiMsg::Progress(Progress::SecurityKeyTouch {
                        hop: nekoterm_core::ssh::Hop {
                            host: "one.example".into(),
                            port: 22,
                            user: "alice".into(),
                            index: 0,
                            total: 1,
                        },
                        key_type: "sk-ssh-ed25519@openssh.com".into(),
                        fingerprint: "SHA256:touch".into(),
                        comment: nekoterm_core::ssh::Untrusted::line("token", 80),
                    }),
                    cx,
                );
                assert!(v.saw_interactive_prompt);
                assert!(v.touch_waiting.is_some());
                v.on_msg(
                    UiMsg::Connected(
                        Err(SshError::Timeout {
                            stage: "agent authentication",
                        }),
                        80,
                        24,
                        Vec::new(),
                    ),
                    cx,
                );
                assert!(v.touch_waiting.is_none());
            });
        });

        assert!(!view.read_with(cx, |v, _| v.auto_reconnect.is_counting_down()));
        assert_eq!(view.read_with(cx, |v, _| v.auto_reconnect.attempts()), 0);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn ssh_view_reconnect_question_open_clears_attempting_and_asked(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|w, cx| {
            let mut v = SshView::new(
                test_ssh_start("alice@one.example"),
                SavedSecrets::default(),
                TermSettings::default(),
                Arc::new(Theme::default()),
                None,
                w,
                cx,
            );
            v._connect = None;
            v._pump = None;
            v
        });
        view.update(cx, |v, cx| {
            v.test_enter_attempting();
            v.down_state.asked = Some(std::time::Instant::now());
            assert!(v.is_auto_reconnect_attempting());
            assert!(v.reconnecting());
            v.reconnect_question_open(cx);
            assert!(!v.is_auto_reconnect_attempting());
            assert!(!v.reconnecting());
        });
    }
}

/// A running SSH shell has a host to open files for (not a Files pane, not while connecting or
/// after it ended).
fn files_available(has_terminal: bool, files_mode: bool, running: bool) -> bool {
    has_terminal && !files_mode && running
}

#[cfg(test)]
mod files_button_tests {
    use super::*;

    #[test]
    fn files_are_available_only_for_a_running_shell() {
        // (has terminal, files mode, running)
        assert!(files_available(true, false, true));
        assert!(
            !files_available(false, false, true),
            "connecting: no terminal yet"
        );
        assert!(!files_available(true, true, true), "a Files pane");
        assert!(!files_available(true, false, false), "ended or failed");
        assert!(!files_available(false, true, false));
    }
}

#[cfg(test)]
mod host_key_answer_tests {
    //! A host-key question has no text field: the button or key decides, for a changed key as for a
    //! new host (it once still asked for a typed "yes", so a changed key could never be trusted).
    use super::*;
    use nekoterm_core::ssh::Hop;

    fn hop() -> Hop {
        Hop {
            host: "h".into(),
            port: 22,
            user: "u".into(),
            index: 0,
            total: 1,
        }
    }

    fn changed() -> (PromptReq, oneshot::Receiver<bool>) {
        let (reply, rx) = oneshot::channel();
        let req = PromptReq::Changed {
            info: ChangedHostKey {
                hop: hop(),
                key_type: "ssh-ed25519".into(),
                new_fingerprint: "SHA256:x".into(),
                known: Vec::new(),
                pattern_lines: Vec::new(),
                known_hosts_path: PathBuf::from("known_hosts"),
                session_only: false,
            },
            reply,
        };
        (req, rx)
    }

    fn unknown() -> (PromptReq, oneshot::Receiver<bool>) {
        let (reply, rx) = oneshot::channel();
        let req = PromptReq::Unknown {
            info: UnknownHost {
                hop: hop(),
                key_type: "ssh-ed25519".into(),
                fingerprint: "SHA256:x".into(),
                other_known_types: Vec::new(),
                session_only: false,
            },
            reply,
        };
        (req, rx)
    }

    #[test]
    fn trusting_a_changed_key_sends_true_and_cancelling_sends_false() {
        let (req, mut rx) = changed();
        answer_prompt(req, Vec::new(), true);
        assert_eq!(rx.try_recv().unwrap(), Some(true));
        let (req, mut rx) = changed();
        answer_prompt(req, Vec::new(), false);
        assert_eq!(rx.try_recv().unwrap(), Some(false));
    }

    #[test]
    fn a_new_host_answers_the_same_way() {
        let (req, mut rx) = unknown();
        answer_prompt(req, Vec::new(), true);
        assert_eq!(rx.try_recv().unwrap(), Some(true));
        let (req, mut rx) = unknown();
        answer_prompt(req, Vec::new(), false);
        assert_eq!(rx.try_recv().unwrap(), Some(false));
    }
}

#[cfg(test)]
mod question_shape_tests {
    //! The fit rule with the real rows of the questions (`prompt_shape_of`,
    //! `banner::down_banner_shape`) at the panes of the end-to-end scripts: a 1280 x 800 window with
    //! a sidebar of about 265 px and a tab bar, so a content area of about 1015 x 770, and its splits.
    use super::*;
    use crate::pane_question::{fits, height, metrics, min_width};
    use nekoterm_core::ssh::Hop;

    const FS: f32 = 14.0;
    const FULL: (f32, f32) = (1015.0, 770.0);
    const HALF_W: (f32, f32) = (505.0, 770.0);
    const HALF_H: (f32, f32) = (1015.0, 383.0);
    const QUARTER: (f32, f32) = (505.0, 383.0);

    fn pal() -> Palette {
        Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0])
    }

    /// A long hop: a jump host chain with a long name.
    fn hop() -> Hop {
        Hop {
            host: "bastion-gateway.internal.example.com".into(),
            port: 2222,
            user: "tester".into(),
            index: 1,
            total: 3,
        }
    }

    fn password() -> Shape {
        let (reply, _rx) = oneshot::channel();
        let req = PromptReq::Password {
            req: PasswordRequest {
                hop: hop(),
                attempt: 2,
                refused_before: None,
            },
            reply,
        };
        prompt_shape_of(Some(&req), 0, true, None, false, (None, None), &pal())
    }

    fn new_host_key() -> Shape {
        let (reply, _rx) = oneshot::channel();
        let req = PromptReq::Unknown {
            info: UnknownHost {
                hop: hop(),
                key_type: "ssh-ed25519".into(),
                fingerprint: "SHA256:Cq1n2Wbq6rXxB7Q0m5h8mQfGx3jYt5w9b2b8aH1kZ0c".into(),
                other_known_types: Vec::new(),
                session_only: false,
            },
            reply,
        };
        prompt_shape_of(Some(&req), 0, false, None, true, (None, None), &pal())
    }

    fn user_name() -> Shape {
        let (reply, _rx) = oneshot::channel();
        let req = PromptReq::User {
            req: UserRequest {
                hop: hop(),
                suggestion: "tester".into(),
            },
            reply,
        };
        prompt_shape_of(Some(&req), 0, true, None, false, (None, None), &pal())
    }

    fn changed_host_key() -> Shape {
        let (reply, _rx) = oneshot::channel();
        let req = PromptReq::Changed {
            info: ChangedHostKey {
                hop: hop(),
                key_type: "ssh-ed25519".into(),
                new_fingerprint: "SHA256:Cq1n2Wbq6rXxB7Q0m5h8mQfGx3jYt5w9b2b8aH1kZ0c".into(),
                known: vec![(
                    12,
                    "ssh-ed25519".into(),
                    "SHA256:Zz1n2Wbq6rXxB7Q0m5h8mQfGx3jYt5w9b2b8aH1kZ0c".into(),
                )],
                pattern_lines: Vec::new(),
                known_hosts_path: PathBuf::from("known_hosts"),
                session_only: false,
            },
            reply,
        };
        // The real question: no field, two buttons.
        prompt_shape_of(Some(&req), 0, false, None, true, (None, None), &pal())
    }

    fn banner() -> Shape {
        let shown = Reason::ConnectionLost("the server closed it".into()).shown();
        crate::banner::down_banner_shape(&DownBanner {
            shown: &shown,
            notes: Vec::new(),
            more: Vec::new(),
            // The scripts reconnect to the fixture by address.
            reconnect_to: disconnect::target_label("127.0.0.1", 2201),
            pending: false,
            wait: None,
            auto_reconnect: None,
            form: None,
            hint: disconnect::form_hint(true, false),
            cert: None,
            review_open: false,
            open_pins: false,
            details_open: false,
            try_again: false,
            plain_ssh: false,
        })
    }

    /// Fits, and with a margin: the estimate needs at most 90 % of the height and width the pane
    /// gives, so a slightly different font or theme does not move a script's prompt out of the pane.
    fn fits_with_margin(s: &Shape, (w, h): (f32, f32)) -> bool {
        let f = &s.frame;
        let avail_w = (w - 2.0 * f.margin).min(f.max_w);
        let avail_h = h - 2.0 * f.margin;
        fits(s, FS, w, h)
            && min_width(s, FS) <= 0.95 * avail_w
            && height(s, FS, avail_w) <= 0.9 * avail_h
    }

    #[test]
    fn the_real_questions_stay_in_the_panes_of_the_end_to_end_scripts() {
        for (name, s) in [
            ("password, second attempt", password()),
            ("new host key", new_host_key()),
            ("user name", user_name()),
            ("banner", banner()),
        ] {
            for size in [FULL, HALF_W, HALF_H, QUARTER] {
                assert!(fits_with_margin(&s, size), "{name} at {size:?}");
            }
        }
        // The changed-key warning is long: a full pane and a side-by-side half keep it.
        let c = changed_host_key();
        for size in [FULL, HALF_W] {
            assert!(fits(&c, FS, size.0, size.1), "changed host key at {size:?}");
        }
        // The real rows include the wrong-password line and the long hop.
        let p = password();
        assert!(p.rows.len() >= 5, "{:?}", p.rows);
        let (cw, _) = metrics(FS);
        assert!(
            min_width(&new_host_key(), FS) >= 50.0 * cw,
            "fingerprint on one line"
        );
    }

    #[test]
    fn the_password_question_with_the_keychain_line_still_fits_a_quarter_pane() {
        let (reply, _rx) = oneshot::channel();
        let req = PromptReq::Password {
            req: PasswordRequest {
                hop: hop(),
                attempt: 2,
                refused_before: None,
            },
            reply,
        };
        // The worst case: the longest reason the line can carry (it is cut at 160 characters).
        let long = "The system keychain did not answer, so saved passwords are not used and you will be asked for them. ".repeat(5);
        let with = prompt_shape_of(
            Some(&req),
            0,
            true,
            None,
            false,
            (Some(&long), None),
            &pal(),
        );
        let without = prompt_shape_of(Some(&req), 0, true, None, false, (None, None), &pal());
        assert_eq!(with.rows.len(), without.rows.len() + 1, "one more row");
        for size in [FULL, HALF_W, HALF_H, QUARTER] {
            assert!(fits_with_margin(&with, size), "with the line at {size:?}");
        }
    }

    #[test]
    fn the_password_question_after_a_refused_answer_says_so_in_one_line() {
        let line_of = |attempt: u32, refused_before: Option<&str>| {
            let (reply, _rx) = oneshot::channel();
            let req = PromptReq::Password {
                req: PasswordRequest {
                    hop: hop(),
                    attempt,
                    refused_before: refused_before.map(str::to_string),
                },
                reply,
            };
            SshView::prompt_text(Some(&req), 0, None, None, &pal())
                .lines
                .into_iter()
                .map(|(l, _)| l)
                .collect::<Vec<_>>()
        };
        assert!(line_of(1, None).is_empty(), "a first question says nothing");
        assert_eq!(
            line_of(1, Some("Password: ")),
            vec!["Password not accepted, try again"]
        );
        // A refused code or a round of several questions is not called a password.
        for asked in ["Verification code: ", "Password: \nOne-time code: ", ""] {
            assert_eq!(
                line_of(1, Some(asked)),
                vec!["Not accepted, try again"],
                "{asked:?}"
            );
        }
        // A refusal of this very method keeps its own counted line, never two lines.
        assert_eq!(
            line_of(2, Some("Password: ")),
            vec!["Wrong password, try again (2 of 3)"]
        );
    }

    #[test]
    fn a_keyboard_interactive_password_round_gets_the_keychain_line_and_other_rounds_do_not() {
        let mk = |text: &str| {
            let (reply, _rx) = oneshot::channel();
            PromptReq::Kbd {
                req: nekoterm_core::ssh::KbdIntRequest {
                    hop: hop(),
                    name: nekoterm_core::ssh::Untrusted::line("", 80),
                    instructions: nekoterm_core::ssh::Untrusted::line("", 80),
                    prompts: vec![nekoterm_core::ssh::KbdPrompt {
                        text: nekoterm_core::ssh::Untrusted::line(text, 200),
                        echo: false,
                    }],
                },
                reply,
            }
        };
        let has_line = |r: &PromptReq| {
            SshView::prompt_text(Some(r), 0, Some("keychain down"), None, &pal())
                .lines
                .iter()
                .any(|(l, _)| l.starts_with("Saved passwords are not being used"))
        };
        assert!(has_line(&mk("Password: ")));
        assert!(
            !has_line(&mk("Verification code: ")),
            "a one-time code is not a saved password"
        );
    }

    #[test]
    fn the_real_questions_go_to_the_window_from_a_strip_of_a_pane() {
        for (name, s) in [
            ("password", password()),
            ("new host key", new_host_key()),
            ("changed host key", changed_host_key()),
            ("banner", banner()),
        ] {
            assert!(!fits(&s, FS, 200.0, 770.0), "{name}: a narrow strip");
            assert!(!fits(&s, FS, 1015.0, 48.0), "{name}: a short strip");
        }
    }

    /// "Edit and retry" aims the pane at another host: what the old host's connection carried is
    /// forgotten with it (`ForwardMemory::forget`), so the new host's note never names it.
    #[test]
    fn retrying_an_edited_target_forgets_the_old_hosts_forwards() {
        let src = include_str!("ssh_view.rs").replace("\r\n", "\n");
        let from = src.find("fn retry_edited(").expect("fn");
        let body = &src[from..];
        let end = body.find("\n    }\n").expect("end");
        assert!(
            body[..end].contains("self.forward_memory.forget()"),
            "{}",
            &body[..end]
        );
    }
    #[test]
    fn metrics_poller_stops_on_unsupported_or_three_consecutive_failures() {
        use nekoterm_core::ssh::metrics::ProbeError;
        assert_eq!(next_metric_failure_count(0, &ProbeError::Unsupported), None);
        let transient = ProbeError::Ssh("exec disabled".into());
        let c1 = next_metric_failure_count(0, &transient).expect("1st transient failure retries");
        assert_eq!(c1, 1);
        let c2 = next_metric_failure_count(c1, &transient).expect("2nd transient failure retries");
        assert_eq!(c2, 2);
        assert_eq!(
            next_metric_failure_count(c2, &transient),
            None,
            "3rd consecutive failure stops polling"
        );
    }
}

#[cfg(all(test, not(windows)))]
mod view_lifecycle_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FakeX11Conn {
        halted: AtomicBool,
    }

    impl FakeX11Conn {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                halted: AtomicBool::new(false),
            })
        }

        fn is_halted(&self) -> bool {
            self.halted.load(Ordering::SeqCst)
        }
    }

    impl crate::x11::HaltForwarding for FakeX11Conn {
        fn halt_forwarding(&self) {
            self.halted.store(true, Ordering::SeqCst);
        }
    }

    fn test_start(files: bool) -> SshStart {
        let args = SshArgs {
            target: "alice@example.com".into(),
            ..Default::default()
        };
        let mut s =
            SshStart::from_args_in(&args, || Ok(Arc::new(SshConfig::default()))).expect("start");
        // Empty host fails fast in SshConnection::connect without any network I/O.
        s.opts.target.host.clear();
        s.files = files;
        s
    }

    struct Host {
        view: Option<Entity<SshView>>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            match &self.view {
                Some(v) => v.clone().into_any_element(),
                None => div().into_any_element(),
            }
        }
    }

    fn open_ssh_view(
        cx: &mut TestAppContext,
        start: SshStart,
    ) -> (Entity<Host>, Entity<SshView>, &mut VisualTestContext) {
        let theme = Arc::new(Theme::from_store(
            &nekoterm_store::theme::builtin_themes()[0],
        ));
        let (host, cx) = cx.add_window_view(|window, cx| {
            let v = cx.new(|cx| {
                SshView::new(
                    start,
                    SavedSecrets::default(),
                    TermSettings::default(),
                    theme,
                    None,
                    window,
                    cx,
                )
            });
            Host { view: Some(v) }
        });
        cx.run_until_parked();
        let view = host.read_with(cx, |h, _| h.view.clone().unwrap());
        (host, view, cx)
    }

    #[gpui::test]
    fn stale_share_ready_after_clear_secrets_does_not_repopulate_share_state(
        cx: &mut TestAppContext,
    ) {
        let (_host, view, cx) = open_ssh_view(cx, test_start(false));
        let (tx, rx) = tokio::sync::watch::channel(1usize);
        let key = {
            let mut opts = ConnectOptions::new("example.com", 22, "alice");
            opts.known_hosts = Some(PathBuf::from("/tmp/kh_test"));
            SshShareKey::from_options(&opts, &AuthMaterial::new()).unwrap()
        };
        let lock_gen_before = view.read_with(cx, |v, _| v.lock_gen);

        view.update(cx, |v, cx| {
            v.clear_secrets(cx);
        });
        assert!(view.read_with(cx, |v, _| v.lock_gen > lock_gen_before));

        // Deliver a stale ShareReady stamped with the pre-lock generation.
        view.update(cx, |v, cx| {
            v.apply_share_ready(
                ShareReadyInfo {
                    key: Some(key),
                    observer: None,
                    count_rx: rx.clone(),
                    reused: false,
                    lock_gen: lock_gen_before,
                    attempt: v.share_attempt,
                    pool_epoch: None,
                },
                cx,
            );
        });
        view.read_with(cx, |v, _| {
            assert!(v.active_share_key.is_none());
            assert!(v.share_observer.is_none());
            assert_eq!(v.shared_channels, 0);
        });
        drop(tx);
        drop(rx);
    }

    #[gpui::test]
    fn a_late_share_ready_from_an_earlier_attempt_is_dropped(cx: &mut TestAppContext) {
        let (_host, view, cx) = open_ssh_view(cx, test_start(false));
        let key = SshShareKey::from_options(
            &ConnectOptions::new("example.com", 22, "alice"),
            &AuthMaterial::new(),
        )
        .unwrap();
        let (_tx, rx) = tokio::sync::watch::channel(2usize);
        let (_tx5, rx5) = tokio::sync::watch::channel(5usize);
        view.update(cx, |v, cx| {
            v.conn_mode = ConnMode::Pooled;
            let lg = v.lock_gen;
            let info = |rx, attempt| ShareReadyInfo {
                key: None,
                observer: None,
                count_rx: rx,
                reused: false,
                lock_gen: lg,
                attempt,
                pool_epoch: None,
            };
            let now = v.share_attempt;
            v.apply_share_ready(
                ShareReadyInfo {
                    key: Some(key.clone()),
                    ..info(rx, now)
                },
                cx,
            );
            assert_eq!(v.shared_channels, 2);
            // Attempt B has started; a message of attempt A arrives late.
            v.apply_share_ready(info(rx5, now.wrapping_sub(1)), cx);
            assert_eq!(v.shared_channels, 2, "the late message must change nothing");
            assert_eq!(v.active_share_key.as_ref(), Some(&key));
        });
    }

    #[gpui::test]
    fn halt_x11_on_end_runs_on_start_connect_and_drop_with_sibling_arc_alive(
        cx: &mut TestAppContext,
    ) {
        let (host, view, cx) = open_ssh_view(cx, test_start(false));

        // 1) Sibling holds an Arc clone across start_connect() (reconnect).
        let sibling_conn_1 = FakeX11Conn::new();
        let dyn_1: Arc<dyn crate::x11::HaltForwarding + Send + Sync> = sibling_conn_1.clone();
        let weak_1 = Arc::downgrade(&dyn_1);
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.x11_conn = Some(weak_1);
                v.mark_reconnect();
                v.restart_same(SavedSecrets::default(), window, cx);
            });
        });
        cx.run_until_parked();
        assert!(
            sibling_conn_1.is_halted(),
            "start_connect must halt X11 even while a sibling Arc stays alive"
        );

        // 2) Sibling holds an Arc clone across SshView::drop.
        let sibling_conn_2 = FakeX11Conn::new();
        let dyn_2: Arc<dyn crate::x11::HaltForwarding + Send + Sync> = sibling_conn_2.clone();
        let weak_2 = Arc::downgrade(&dyn_2);
        view.update(cx, |v, _| {
            v.x11_conn = Some(weak_2);
        });
        drop(view);
        host.update(cx, |h, cx| {
            h.view = None;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            sibling_conn_2.is_halted(),
            "SshView::drop must halt X11 even while a sibling Arc stays alive"
        );
    }

    #[gpui::test]
    fn independent_and_retargeted_panes_keep_force_new_for_files_and_cancel_clears_share(
        cx: &mut TestAppContext,
    ) {
        let mut s = test_start(false);
        s.opts.target.host = "example.com".into();
        s.force_new_connection = true;
        s.bookmark_id = Some("bm-1".into());
        let (_host, view, cx) = open_ssh_view(cx, s);

        view.read_with(cx, |v, _| {
            assert!(v.is_independent());
            let files_start = v.start_for_files(true);
            assert!(files_start.files);
            assert!(files_start.force_new_connection);
            assert!(files_start.reuse_lease.is_none());
        });

        // cancel_connect clears share state cleanly.
        let (_tx, rx) = tokio::sync::watch::channel(2usize);
        let key = SshShareKey::from_options(
            &ConnectOptions::new("example.com", 22, "alice"),
            &AuthMaterial::new(),
        )
        .unwrap();
        view.update(cx, |v, cx| {
            v.conn_mode = ConnMode::Pooled;
            v.apply_share_ready(
                ShareReadyInfo {
                    key: Some(key),
                    observer: None,
                    count_rx: rx,
                    reused: false,
                    lock_gen: v.lock_gen,
                    attempt: v.share_attempt,
                    pool_epoch: None,
                },
                cx,
            );
            assert_eq!(v.shared_channels, 2);
            v.cancel_connect(cx);
            assert!(v.active_share_key.is_none());
            assert!(v.share_observer.is_none());
            assert_eq!(v.shared_channels, 0);
            assert!(v._share_watch.is_none());
        });
    }

    #[gpui::test]
    fn files_pane_shows_shared_chip_and_on_end_refreshes_tooltip(cx: &mut TestAppContext) {
        let (_host_f, files_view, cx) = open_ssh_view(cx, test_start(true));
        let me = files_view.entity_id().as_u64();
        let has_chip = files_view.update(cx, |v, cx| {
            v.state = State::Running;
            v.ssh_conn = Some(LiveConn::with_conn(TestLiveConn::new(vec![])));
            let conn = v.share_conn_id().expect("the test connection has an id");
            let roster = |label: &str, tab: u64, view: u64| crate::share_chip::Sharer {
                conn,
                window: 1,
                tab,
                view,
                label: label.into(),
            };
            crate::share_chip::publish(
                cx.windows().first().map_or(1, |w| w.window_id().as_u64()),
                vec![roster("web", 1, me), roster("logs", 2, me + 1000)],
                cx,
            );
            let pal = palette::current(cx);
            v.forwarding_chips(&pal, cx).is_some()
        });
        assert!(
            has_chip,
            "a Files pane on a connection two tabs share shows the chip"
        );

        let (_host_s, shell_view, cx) = open_ssh_view(cx, test_start(false));
        let title_events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let te = title_events.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&shell_view, move |_, ev, _| {
                if matches!(ev, SshEvent::TitleChanged) {
                    te.fetch_add(1, Ordering::SeqCst);
                }
            })
        });
        cx.update(|_w, cx| {
            shell_view.update(cx, |v, cx| {
                v.state = State::Running;
                v.shared_channels = 2;
                v.on_end(SessionEnd::ClosedByRemote, cx);
                assert_eq!(v.shared_channels, 0);
            });
        });
        assert!(
            title_events.load(Ordering::SeqCst) >= 1,
            "on_end must emit TitleChanged so tab tooltips update"
        );
    }

    #[test]
    fn refused_saved_password_helper_detects_capture_flag() {
        let cap: SharedCapture = Arc::default();
        assert!(!saved_password_was_refused(&cap));
        cap.lock().unwrap().saved_password_refused = true;
        assert!(saved_password_was_refused(&cap));
    }

    /// The transport is freed before its panes are told: a pane must still know which connection
    /// it dropped with, or "Reconnect" brings back one pane of the group only.
    #[gpui::test]
    fn a_pane_knows_its_connection_after_the_transport_is_freed(cx: &mut TestAppContext) {
        let (_host, view, cx) = open_ssh_view(cx, test_start(false));
        view.update(cx, |v, cx| {
            v.state = State::Running;
            v.ssh_conn = Some(LiveConn::with_conn(Arc::new(WeakSshConn {
                conn: std::sync::Weak::new(),
                id: 41,
            })));
            v.on_end(SessionEnd::Lost("gone".into()), cx);
            assert_eq!(v.dropped_connection(), Some(41));
        });
    }

    #[gpui::test]
    fn a_pane_on_its_own_connection_does_not_join_its_bookmarks_group(cx: &mut TestAppContext) {
        let mut s = test_start(false);
        s.bookmark_id = Some("b1".into());
        let (_host, view, cx) = open_ssh_view(cx, s);
        view.update(cx, |v, _| {
            v.conn_mode = ConnMode::Pooled;
            assert_eq!(v.group_bookmark(), Some("b1"));
            for own in [
                crate::conn_mode::OwnReason::Fresh,
                crate::conn_mode::OwnReason::SharingOff,
                crate::conn_mode::OwnReason::Forwarding,
            ] {
                v.conn_mode = ConnMode::Independent(own);
                assert_eq!(v.group_bookmark(), None, "{own:?}");
            }
        });
    }

    #[gpui::test]
    fn mark_reconnect_does_not_mutate_live_share_state_before_confirmed_restart(
        cx: &mut TestAppContext,
    ) {
        let mut s = test_start(false);
        s.opts.target.host = "example.com".into();
        let (_host, view, cx) = open_ssh_view(cx, s);
        let (_tx, rx) = tokio::sync::watch::channel(2usize);
        let key = SshShareKey::from_options(
            &ConnectOptions::new("example.com", 22, "alice"),
            &AuthMaterial::new(),
        )
        .unwrap();

        view.update(cx, |v, cx| {
            v.state = State::Running;
            v.apply_share_ready(
                ShareReadyInfo {
                    key: Some(key.clone()),
                    observer: None,
                    count_rx: rx,
                    reused: false,
                    lock_gen: v.lock_gen,
                    attempt: v.share_attempt,
                    pool_epoch: None,
                },
                cx,
            );
            // Simulate ReconnectFresh queued behind an Unlock / bookmark-changed prompt.
            v.mark_reconnect();
            assert_eq!(v.shared_channels, 2);
            assert_eq!(v.active_share_key.as_ref(), Some(&key));
            assert!(!v.is_independent());
        });
    }

    #[test]
    fn retarget_clears_ask_user_pending_history_and_typed_user() {
        let mut s = test_start(false);
        s.opts.target.ask_user = true;
        s.typed_user = true;
        let prep = crate::quick_form::prepare_in("old.example", false, || {
            Ok(Arc::new(nekoterm_core::ssh::SshConfig::default()))
        })
        .expect("quick form prepare");
        s.pending_history = prep.history_write("old.example");
        assert!(s.pending_history.is_some());

        s.retarget(&crate::disconnect::Target {
            host: "new.example".into(),
            port: 2222,
            user: "bob".into(),
        });
        assert!(!s.opts.target.ask_user);
        assert!(s.pending_history.is_none());
        assert!(!s.typed_user);
        assert_eq!(s.opts.target.host, "new.example");
        assert_eq!(s.opts.target.port, 2222);
        assert_eq!(s.opts.target.user, "bob");
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn sticky_independence_survives_restart_same_and_blocks_share_ready_when_edited(
        cx: &mut TestAppContext,
    ) {
        let mut s = test_start(false);
        s.opts.target.host = "example.com".into();
        s.force_new_connection = true;
        s.bookmark_id = Some("bm-sticky".into());
        let (_host, view, cx) = open_ssh_view(cx, s);

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v._connect = None;
                v._pump = None;
                assert!(v.is_independent());
                assert_eq!(
                    v.conn_mode,
                    ConnMode::Independent(crate::conn_mode::OwnReason::Fresh)
                );
                assert!(!v.start.force_new_connection);

                // Reconnecting via restart_same without setting force_new_connection again must
                // preserve sticky `OwnReason::Fresh` independence across attempts.
                v.mark_reconnect();
                v.restart_same(SavedSecrets::default(), window, cx);
                v._connect = None;
                v._pump = None;
                assert!(v.is_independent());
                assert_eq!(
                    v.conn_mode,
                    ConnMode::Independent(crate::conn_mode::OwnReason::Fresh)
                );
                assert!(!v.start.force_new_connection);

                // Also verify `apply_share_ready` refuses pooling when `down_state.edited()` is
                // set, even if `conn_mode` was still `Pooled`.
                v.conn_mode = ConnMode::Pooled;
                v.down_state.retarget(None);
                let (_tx, rx) = tokio::sync::watch::channel(2usize);
                let key = SshShareKey::from_options(
                    &ConnectOptions::new("example.com", 22, "alice"),
                    &AuthMaterial::new(),
                )
                .unwrap();
                v.apply_share_ready(
                    ShareReadyInfo {
                        key: Some(key),
                        observer: None,
                        count_rx: rx,
                        reused: false,
                        lock_gen: v.lock_gen,
                        attempt: v.share_attempt,
                        pool_epoch: None,
                    },
                    cx,
                );
                assert!(v.active_share_key.is_none());
                assert_eq!(v.shared_channels, 0);
            });
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn adopt_bookmark_recomputes_active_share_key_with_bookmark_tag(cx: &mut TestAppContext) {
        let mut s = test_start(false);
        s.opts.target.host = "host.example".into();
        s.opts.target.port = 22;
        s.opts.target.user = "alice".into();
        let (_host, view, cx) = open_ssh_view(cx, s);

        view.update(cx, |v, cx| {
            let quick_mat = SavedSecrets::default().auth_material_for_bookmark(None);
            let quick_key = SshShareKey::from_options(&v.start.opts, &quick_mat).unwrap();
            v.active_share_key = Some(quick_key.clone());

            let dest = nekoterm_store::Destination::new("host.example", 22, "alice");
            v.adopt_bookmark("bm-adopted".into(), dest, cx);

            let expected_mat =
                SavedSecrets::default().auth_material_for_bookmark(Some("bm-adopted"));
            let expected_key = SshShareKey::from_options(&v.start.opts, &expected_mat).unwrap();
            assert_eq!(v.active_share_key.as_ref(), Some(&expected_key));
            assert_ne!(v.active_share_key.as_ref(), Some(&quick_key));
        });
    }
}

#[cfg(all(test, not(windows)))]
pub(crate) struct TestLiveConn {
    pub stop_calls: std::sync::atomic::AtomicUsize,
    pub closed: std::sync::atomic::AtomicBool,
    pub forwards: std::sync::Mutex<Vec<nekoterm_core::ssh::ForwardInfo>>,
}

#[cfg(all(test, not(windows)))]
impl TestLiveConn {
    pub fn new(forwards: Vec<nekoterm_core::ssh::ForwardInfo>) -> Arc<Self> {
        Arc::new(Self {
            stop_calls: std::sync::atomic::AtomicUsize::new(0),
            closed: std::sync::atomic::AtomicBool::new(false),
            forwards: std::sync::Mutex::new(forwards),
        })
    }
}

#[cfg(all(test, not(windows)))]
impl LiveSshConn for TestLiveConn {
    fn conn_id(&self) -> u64 {
        0x7e57
    }

    fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn forwards(&self) -> Vec<nekoterm_core::ssh::ForwardInfo> {
        self.forwards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn stop_forwards(&self) {
        self.stop_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut g = self
            .forwards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for f in g.iter_mut() {
            if f.state == nekoterm_core::ssh::ForwardState::Active {
                f.state = nekoterm_core::ssh::ForwardState::Stopped;
            }
        }
    }

    fn backend(
        self: Arc<Self>,
        active: Arc<std::sync::atomic::AtomicBool>,
        label: String,
    ) -> Arc<dyn crate::forwards_ui::ForwardBackend> {
        struct TestBackend {
            conn: std::sync::Weak<TestLiveConn>,
            active: Arc<std::sync::atomic::AtomicBool>,
            label: String,
        }
        impl crate::forwards_ui::ForwardBackend for TestBackend {
            fn label(&self) -> String {
                self.label.clone()
            }
            fn forwards(&self) -> Vec<nekoterm_core::ssh::ForwardInfo> {
                if !self.active.load(std::sync::atomic::Ordering::SeqCst) {
                    return Vec::new();
                }
                self.conn.upgrade().map_or_else(Vec::new, |c| c.forwards())
            }
            fn is_connected(&self) -> bool {
                self.active.load(std::sync::atomic::Ordering::SeqCst)
                    && self.conn.upgrade().is_some_and(|c| !c.is_closed())
            }
            fn add_forward(
                &self,
                _spec: nekoterm_core::ssh::ForwardSpec,
            ) -> BoxFuture<'static, Result<nekoterm_core::ssh::ForwardId, String>> {
                Box::pin(async { Err("unused".into()) })
            }
            fn remove_forward(
                &self,
                _id: nekoterm_core::ssh::ForwardId,
            ) -> BoxFuture<'static, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
        }
        Arc::new(TestBackend {
            conn: Arc::downgrade(&self),
            active,
            label,
        })
    }
}

#[cfg(all(test, not(windows)))]
mod forward_end_tests {
    use super::*;
    use gpui::TestAppContext;
    use nekoterm_core::ssh::{ForwardInfo, ForwardSpec, ForwardState};
    use std::sync::atomic::Ordering;

    #[gpui::test]
    fn on_end_non_zero_exit_stops_forwards_before_clearing_ssh_conn(cx: &mut TestAppContext) {
        let live = TestLiveConn::new(vec![ForwardInfo {
            id: 1,
            spec: ForwardSpec::Local {
                bind_host: None,
                bind_port: 8080,
                dest_host: "db".into(),
                dest_port: 5432,
            },
            bound_port: 8080,
            state: ForwardState::Active,
            active_connections: 0,
            total_connections: 0,
            bytes_up: 0,
            bytes_down: 0,
            last_error: None,
        }]);
        let live_for_view: Arc<dyn LiveSshConn> = live.clone();
        let (view, cx) = cx
            .add_window_view(|window, cx| SshView::new_running_for_test(live_for_view, window, cx));
        let backend = view
            .read_with(cx, |v, _| v.forwards_backend())
            .expect("live backend while running");
        assert!(backend.is_connected());

        view.update(cx, |v, cx| v.on_end(SessionEnd::Exited(1), cx));

        assert_eq!(live.stop_calls.load(Ordering::SeqCst), 1);
        assert_eq!(live.forwards()[0].state, ForwardState::Stopped);
        assert!(!backend.is_connected());
        view.read_with(cx, |v, _| {
            assert!(v.ssh_conn.is_none());
            assert!(v.forwards_backend().is_none());
            assert_eq!(v.state, State::Ended(SessionEnd::Exited(1)));
        });
    }

    #[gpui::test]
    fn files_drop_upload_rejects_mismatched_dest_and_cancel_clears_queue(cx: &mut TestAppContext) {
        let queue = nekoterm_core::ssh::sftp::TransferQueue::new(Default::default()).expect("q");
        let mut opts = ConnectOptions::default();
        opts.target.host = "a.example".into();
        opts.target.port = 22;
        opts.target.user = "ops".into();
        let start = SshStart {
            label: "a.example".into(),
            post_login: None,
            bookmark_id: None,
            opts,
            x11: crate::x11::Plan::QUICK,
            agent_forwarding: crate::agent_fwd::Plan::QUICK,
            destination: None,
            files: true,
            private: false,
            notices: Vec::new(),
            pending_history: None,
            typed_user: false,
            keyed_address: None,
            degraded_secrets: false,
            external: Default::default(),
            ext_unattended: false,
            force_new_connection: false,
            reuse_lease: None,
            retargets: Default::default(),
            resilient: None,
            plain: false,
        };
        let (view, cx) = cx.add_window_view(|_, cx| {
            let files_view =
                cx.new(|cx| FilesView::new("a.example".into(), queue, false, None, cx));
            SshView::new_files_for_test(start, files_view, cx)
        });
        let dest_a = Destination::new("a.example", 22, "ops");
        let dest_b = Destination::new("b.example", 22, "ops");

        cx.update(|_window, cx| {
            view.update(cx, |v, cx| {
                // Wrong destination is refused immediately.
                assert!(!v.queue_drop_upload_for_reconnect(
                    dest_b,
                    Some("/tmp".into()),
                    vec![PathBuf::from("/local/a.txt")],
                    crate::transfer_strip::StripRoute::Server(None),
                    cx,
                ));
                assert!(!v.has_pending_drop_uploads());

                // Matching destination queues and surfaces in close_decision.
                assert!(v.queue_drop_upload_for_reconnect(
                    dest_a,
                    Some("/tmp".into()),
                    vec![PathBuf::from("/local/a.txt")],
                    crate::transfer_strip::StripRoute::Server(None),
                    cx,
                ));
                assert!(v.has_pending_drop_uploads());
                assert!(matches!(
                    v.close_decision(cx),
                    crate::files::board::CloseDecision::Ask { queued: 1, .. }
                ));

                // Cancelling clears pending_drop_uploads and restores CloseDecision::Close.
                v.cancel_pending_drop_uploads(cx);
                assert!(!v.has_pending_drop_uploads());
                assert_eq!(
                    v.close_decision(cx),
                    crate::files::board::CloseDecision::Close
                );
            });
        });
    }
}

/// The browser's waiting link and the reconnect state machine end together: every way out of an
/// automatic reconnect goes through `SshView::cancel_auto_reconnect`.
#[cfg(test)]
mod reconnect_helper_tests {
    #[test]
    fn auto_reconnect_is_only_cancelled_through_one_helper() {
        let src = include_str!("ssh_view.rs");
        let end = src.find("\nmod tests {").expect("the test module");
        let code = &src[..end];
        // the helper itself and `Drop` (the pane is gone and its browser closes with it)
        assert_eq!(
            code.matches("self.auto_reconnect.cancel()").count(),
            2,
            "a bare cancel leaves a waiting browser link (and its edit sessions) stuck"
        );
    }
}

#[cfg(all(test, not(windows)))]
mod files_reconnect_tests {
    use super::*;
    use crate::files::{FilesView, Link};
    use gpui::{TestAppContext, VisualTestContext};

    /// A Files-mode pane whose connection dropped with an automatic reconnect counting down,
    /// and its browser waiting for it.
    fn waiting(
        cx: &mut TestAppContext,
    ) -> (Entity<SshView>, Entity<FilesView>, &mut VisualTestContext) {
        let queue = nekoterm_core::ssh::sftp::TransferQueue::new(Default::default()).expect("q");
        let args = SshArgs {
            target: "alice@example.com".into(),
            ..Default::default()
        };
        let mut start =
            SshStart::from_args_in(&args, || Ok(Arc::new(SshConfig::default()))).expect("start");
        start.opts.target.host = "a.example".into();
        start.files = true;
        let files_slot: std::rc::Rc<std::cell::RefCell<Option<Entity<FilesView>>>> =
            Default::default();
        let slot = files_slot.clone();
        let (view, cx) = cx.add_window_view(move |_, cx| {
            let files = cx.new(|cx| FilesView::new("a.example".into(), queue, false, None, cx));
            *slot.borrow_mut() = Some(files.clone());
            SshView::new_files_for_test(start, files, cx)
        });
        let files = files_slot.borrow().clone().expect("files view");
        view.update(cx, |v, cx| {
            v.test_arm_countdown();
            v.files_down("lost", cx);
        });
        assert!(matches!(
            files.read_with(cx, |f, _| f.link_state().clone()),
            Link::WaitingReconnect(_)
        ));
        (view, files, cx)
    }

    fn link_of(files: &Entity<FilesView>, cx: &mut VisualTestContext) -> Link {
        files.read_with(cx, |f, _| f.link_state().clone())
    }

    #[gpui::test]
    fn a_pending_reconnect_keeps_the_browser_waiting_and_none_takes_it_down(
        cx: &mut TestAppContext,
    ) {
        let (view, files, cx) = waiting(cx);
        // Nothing ended: still waiting.
        view.update(cx, |v, cx| v.files_reconnect_ended(cx));
        assert!(matches!(link_of(&files, cx), Link::WaitingReconnect(_)));
        // A loss with no reconnect scheduled goes straight down.
        view.update(cx, |v, cx| {
            v.cancel_auto_reconnect(cx);
            v.files_down("lost again", cx);
        });
        assert!(matches!(link_of(&files, cx), Link::Down(_)));
    }

    #[gpui::test]
    fn opening_the_edit_form_and_escaping_it_does_not_leave_the_browser_waiting(
        cx: &mut TestAppContext,
    ) {
        let (view, files, cx) = waiting(cx);
        cx.update(|window, cx| view.update(cx, |v, cx| v.open_edit('e', window, cx)));
        assert!(matches!(link_of(&files, cx), Link::Down(_)));
        view.update(cx, |v, cx| v.close_edit(cx));
        assert!(matches!(link_of(&files, cx), Link::Down(_)));
    }

    #[gpui::test]
    fn cancelling_the_reconnect_takes_the_waiting_browser_down(cx: &mut TestAppContext) {
        let (view, files, cx) = waiting(cx);
        view.update(cx, |v, cx| v.cancel_auto_reconnect(cx));
        assert!(matches!(link_of(&files, cx), Link::Down(_)));
    }

    #[gpui::test]
    fn declining_the_reconnect_question_takes_the_waiting_browser_down(cx: &mut TestAppContext) {
        let (view, files, cx) = waiting(cx);
        view.update(cx, |v, cx| v.reconnect_question_open(cx));
        assert!(matches!(link_of(&files, cx), Link::Down(_)));
    }

    #[gpui::test]
    fn aborting_the_connect_takes_the_waiting_browser_down(cx: &mut TestAppContext) {
        let (view, files, cx) = waiting(cx);
        view.update(cx, |v, cx| v.cancel_connect(cx));
        assert!(matches!(link_of(&files, cx), Link::Down(_)));
    }

    #[gpui::test]
    fn a_reconnect_that_gives_up_takes_the_waiting_browser_down(cx: &mut TestAppContext) {
        let (view, files, cx) = waiting(cx);
        view.update(cx, |v, cx| {
            // Use up every attempt: each one counts down, becomes due and fails again, until the
            // state machine says Stopped and arms nothing more.
            let lost = Reason::ConnectionLost("refused".into());
            let now = std::time::Instant::now();
            while let Some((g, delay)) =
                v.auto_reconnect
                    .on_disconnect(Transport::Ssh, &lost, true, false, now)
            {
                assert!(v.auto_reconnect.take_due(g, now + delay));
            }
            assert!(v.auto_reconnect.is_stopped());
            // The failed last attempt: nothing is pending, and the browser is told after that.
            assert!(!v.auto_reconnect.is_pending());
            v.files_down("refused", cx);
        });
        assert!(matches!(link_of(&files, cx), Link::Down(_)));
    }
}

#[cfg(test)]
mod drop_upload_queue_tests {
    use super::*;

    #[test]
    fn drop_mismatched_pending_uploads_filters_retargeted_destinations() {
        let dest_a = Destination::new("alpha.example", 22, "alice");
        let dest_b = Destination::new("beta.example", 22, "alice");
        let dest_a_port = Destination::new("alpha.example", 2222, "alice");
        let mut pending = vec![
            PendingSshDropUpload {
                expected_dest: dest_a.clone(),
                target_dir: Some("/srv".into()),
                paths: vec![PathBuf::from("/local/one.txt")],
                route: crate::transfer_strip::StripRoute::Server(None),
            },
            PendingSshDropUpload {
                expected_dest: dest_b.clone(),
                target_dir: None,
                paths: vec![PathBuf::from("/local/two.txt")],
                route: crate::transfer_strip::StripRoute::Server(None),
            },
            PendingSshDropUpload {
                expected_dest: dest_a_port,
                target_dir: Some("/tmp".into()),
                paths: vec![PathBuf::from("/local/three.txt")],
                route: crate::transfer_strip::StripRoute::Server(None),
            },
        ];

        let dropped = drop_mismatched_pending_uploads(&mut pending, &dest_a);
        assert_eq!(dropped, 2);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].expected_dest, dest_a);

        // Retargeting to another host drops the remaining entry too.
        let dropped2 = drop_mismatched_pending_uploads(&mut pending, &dest_b);
        assert_eq!(dropped2, 1);
        assert!(pending.is_empty());
    }
}

#[cfg(test)]
mod touch_prompt_tests {
    use super::*;
    use nekoterm_core::ssh::{Hop, Untrusted};

    fn test_hop() -> Hop {
        Hop {
            host: "prod.example".into(),
            port: 22,
            user: "ops".into(),
            index: 0,
            total: 1,
        }
    }

    fn touch_progress() -> Progress {
        Progress::SecurityKeyTouch {
            hop: test_hop(),
            key_type: "sk-ssh-ed25519@openssh.com".into(),
            fingerprint: "SHA256:abc123".into(),
            comment: Untrusted::line("yubikey-5", 80),
        }
    }

    #[test]
    fn touch_prompt_sets_callout_and_clears_on_done_handshake_connected_and_down_states() {
        let mut touch: Option<TouchPromptState> = None;
        let tp = touch_progress();
        assert!(progress_is_interactive(&tp));
        assert!(!progress_is_interactive(&Progress::SecurityKeyDone {
            hop: test_hop()
        }));
        assert!(!progress_is_interactive(&Progress::Connected));

        apply_touch_progress(&mut touch, &tp);
        let active = touch.as_ref().expect("touch active");
        assert_eq!(active.hop, None);
        assert_eq!(
            active.callout_text(),
            "Touch your security key (sk-ssh-ed25519@openssh.com, SHA256:abc123) — press Esc to cancel"
        );
        assert_eq!(active.comment.as_str(), "yubikey-5");

        // Multi-hop touch prompt names the hop asking for the touch.
        let jump_hop = Hop {
            host: "bastion.example".into(),
            port: 22,
            user: "ops".into(),
            index: 0,
            total: 2,
        };
        apply_touch_progress(
            &mut touch,
            &Progress::SecurityKeyTouch {
                hop: jump_hop.clone(),
                key_type: "sk-ssh-ed25519@openssh.com".into(),
                fingerprint: "SHA256:abc123".into(),
                comment: Untrusted::line("jump-key", 80),
            },
        );
        let jump_active = touch.as_ref().expect("jump touch active");
        assert_eq!(
            jump_active.callout_text(),
            "Touch your security key for bastion.example:22 (hop 1 of 2) (sk-ssh-ed25519@openssh.com, SHA256:abc123) — press Esc to cancel"
        );

        // Log lines keep untrusted agent comment on its own attributed line.
        let lines = touch_log_lines(
            &jump_hop,
            "sk-ssh-ed25519@openssh.com",
            "SHA256:abc123",
            &Untrusted::line("jump-key", 80),
        );
        assert_eq!(lines.len(), 2);
        assert!(!lines[0].contains("jump-key"));
        assert_eq!(lines[1], "Key comment (from SSH agent): jump-key");

        let no_comment_lines = touch_log_lines(
            &test_hop(),
            "sk-ssh-ed25519@openssh.com",
            "SHA256:abc123",
            &Untrusted::line("", 80),
        );
        assert_eq!(no_comment_lines.len(), 1);

        // Clears on SecurityKeyDone.
        apply_touch_progress(&mut touch, &Progress::SecurityKeyDone { hop: test_hop() });
        assert!(touch.is_none());

        // Clears on Handshake (e.g. advancing to the next hop).
        apply_touch_progress(&mut touch, &touch_progress());
        assert!(touch.is_some());
        apply_touch_progress(
            &mut touch,
            &Progress::Handshake {
                host: "target.example".into(),
            },
        );
        assert!(touch.is_none());

        // Clears on Connected.
        apply_touch_progress(&mut touch, &touch_progress());
        assert!(touch.is_some());
        apply_touch_progress(&mut touch, &Progress::Connected);
        assert!(touch.is_none());

        // Clears on any State::is_down() transition (Failed / Ended) and Running / Closed.
        for state in [
            State::Failed(Reason::Cancelled),
            State::Failed(Reason::Other("timeout".into())),
            State::Ended(SessionEnd::Lost("drop".into())),
            State::Ended(SessionEnd::Exited(1)),
            State::Running,
            State::Closed,
        ] {
            apply_touch_progress(&mut touch, &touch_progress());
            assert!(touch.is_some());
            clear_touch_for_state(&mut touch, &state);
            assert!(
                touch.is_none(),
                "touch_waiting must clear on transition to {state:?}"
            );
        }
    }

    /// Audit 2 L6: the touch wait is a question of the pane that asked, with its own id (a retry
    /// or the next hop is a new question, so a window dialog for the old one never acts on it),
    /// asked only while no prompt is open and the session is not down, and gone when the touch
    /// completes, fails or times out (`SecurityKeyDone`).
    /// Audit 2 L6 review: a connection waiting for another connection's touch says so in its log;
    /// that wait is not a touch question (no callout, no 60 s yet) and not interactive.
    #[test]
    fn waiting_for_another_connections_touch_is_logged_not_asked() {
        let mut touch: Option<TouchPromptState> = None;
        let queued = Progress::SecurityKeyQueued { hop: test_hop() };
        apply_touch_progress(&mut touch, &queued);
        assert!(touch.is_none());
        assert!(!progress_is_interactive(&queued));
        let line = queued_log_line(&test_hop());
        assert!(
            line.starts_with("Waiting for another connection's security-key touch"),
            "{line}"
        );
    }

    #[test]
    fn a_touch_wait_is_the_panes_own_question() {
        let mut touch: Option<TouchPromptState> = None;
        assert_eq!(touch_question(touch.as_ref(), false, false), None);
        apply_touch_progress(&mut touch, &touch_progress());
        let first = touch_question(touch.as_ref(), false, false).expect("the pane asks");
        apply_touch_progress(&mut touch, &touch_progress());
        let second = touch_question(touch.as_ref(), false, false).expect("still asks");
        assert_ne!(first, second, "each touch request is its own question");
        assert_eq!(
            touch_question(touch.as_ref(), true, false),
            None,
            "a prompt comes first"
        );
        assert_eq!(
            touch_question(touch.as_ref(), false, true),
            None,
            "a down pane asks nothing"
        );

        // The fit rule: a normal pane shows the wait inside, a narrow strip does not.
        let shape = touch.as_ref().expect("waiting").shape();
        assert!(crate::pane_question::fits(&shape, 14.0, 505.0, 383.0));
        assert!(!crate::pane_question::fits(&shape, 14.0, 150.0, 770.0));
        assert!(!crate::pane_question::fits(&shape, 14.0, 1015.0, 40.0));

        apply_touch_progress(&mut touch, &Progress::SecurityKeyDone { hop: test_hop() });
        assert_eq!(touch_question(touch.as_ref(), false, false), None);
    }
}

#[cfg(all(test, not(windows)))]
mod touch_view_tests {
    use super::*;
    use gpui::TestAppContext;
    use nekoterm_core::ssh::{Hop, Untrusted};

    fn test_hop() -> Hop {
        Hop {
            host: "prod.example".into(),
            port: 22,
            user: "ops".into(),
            index: 0,
            total: 1,
        }
    }

    fn touch_progress() -> Progress {
        Progress::SecurityKeyTouch {
            hop: test_hop(),
            key_type: "sk-ssh-ed25519@openssh.com".into(),
            fingerprint: "SHA256:xyz789".into(),
            comment: Untrusted::line("token", 80),
        }
    }

    #[gpui::test]
    fn ssh_view_touch_waiting_clears_on_done_connected_cancel_and_down(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|window, cx| {
            SshView::new_with_prompt_for_test("prod.example", window, cx)
        });

        // 1. SecurityKeyTouch sets touch_waiting; SecurityKeyDone clears it.
        view.update(cx, |v, cx| {
            v.on_msg(UiMsg::Progress(touch_progress()), cx);
            assert!(v.touch_waiting.is_some());
            v.on_msg(
                UiMsg::Progress(Progress::SecurityKeyDone { hop: test_hop() }),
                cx,
            );
            assert!(v.touch_waiting.is_none());
        });

        // 2. Progress::Connected clears touch_waiting.
        view.update(cx, |v, cx| {
            v.on_msg(UiMsg::Progress(touch_progress()), cx);
            assert!(v.touch_waiting.is_some());
            v.on_msg(UiMsg::Progress(Progress::Connected), cx);
            assert!(v.touch_waiting.is_none());
        });

        // 3. cancel_connect clears touch_waiting and enters State::Failed(Cancelled) (is_down).
        view.update(cx, |v, cx| {
            v.on_msg(UiMsg::Progress(touch_progress()), cx);
            assert!(v.touch_waiting.is_some());
            v.cancel_connect(cx);
            assert!(v.touch_waiting.is_none());
            assert!(v.state.is_down());
        });

        // 4. Transition to State::Failed via UiMsg::Connected(Err) clears touch_waiting.
        view.update(cx, |v, cx| {
            v.on_msg(UiMsg::Progress(touch_progress()), cx);
            assert!(v.touch_waiting.is_some());
            v.on_msg(
                UiMsg::Connected(
                    Err(SshError::Timeout {
                        stage: "agent authentication",
                    }),
                    80,
                    24,
                    Vec::new(),
                ),
                cx,
            );
            assert!(v.touch_waiting.is_none());
            assert!(v.state.is_down());
        });

        // 5. on_end clears touch_waiting.
        view.update(cx, |v, cx| {
            v.set_state(State::Authenticating);
            v.on_msg(UiMsg::Progress(touch_progress()), cx);
            assert!(v.touch_waiting.is_some());
            v.on_end(SessionEnd::Exited(1), cx);
            assert!(v.touch_waiting.is_none());
            assert!(v.state.is_down());
        });

        // 6. make_prompt defensively clears touch_waiting (mutual exclusion).
        view.update(cx, |v, cx| {
            v.set_state(State::Authenticating);
            v.on_msg(UiMsg::Progress(touch_progress()), cx);
            assert!(v.touch_waiting.is_some());
            let (reply, _rx) = oneshot::channel();
            v.make_prompt(
                PromptReq::Password {
                    req: PasswordRequest {
                        hop: test_hop(),
                        attempt: 1,
                        refused_before: None,
                    },
                    reply,
                },
                cx,
            );
            assert!(v.touch_waiting.is_none());
            assert!(v.prompt.is_some());
        });
    }

    /// Audit 2 L6: the pane reports its touch wait as its question (so the root marks its border
    /// and tab), and a completed touch counts as answered (a window dialog for it closes without
    /// the "no longer open" toast).
    #[gpui::test]
    fn ssh_view_reports_its_touch_wait_as_its_question(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|window, cx| {
            SshView::new_with_prompt_for_test("prod.example", window, cx)
        });
        view.update(cx, |v, cx| {
            if let Some(mut p) = v.prompt.take() {
                p.finish(false, cx);
            }
            // A banner (or prompt) the user answered earlier stays recorded.
            let earlier = QuestionId::alloc();
            v.down_state.answered = Some(earlier);
            v.set_state(State::Authenticating);
            v.on_msg(UiMsg::Progress(touch_progress()), cx);
            let q = v.question(cx).expect("the pane asks for a touch");
            assert_eq!(q.kind, Kind::SecurityKeyTouch);
            assert!(crate::pane_question::needs_you(&q));
            v.on_msg(
                UiMsg::Progress(Progress::SecurityKeyDone { hop: test_hop() }),
                cx,
            );
            assert!(v.question(cx).is_none());
            let answered = v.answered();
            assert_eq!(answered.touch, Some(q.id));
            assert_eq!(
                answered.question,
                Some(earlier),
                "a touch ending does not overwrite the answered banner"
            );
        });
    }

    /// Audit 2 L6 review: Esc in the window's dialog acts only on the touch question it was
    /// opened for. After a second touch request (a retry, the next hop) the old dialog's Esc does
    /// nothing; Esc for the current one cancels the connection.
    #[gpui::test]
    fn esc_in_the_touch_dialog_cancels_only_the_current_touch(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|window, cx| {
            SshView::new_with_prompt_for_test("prod.example", window, cx)
        });
        let esc = KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers::default(),
                key: "escape".into(),
                key_char: None,
            },
            is_held: false,
        };
        let (old, current) = view.update(cx, |v, cx| {
            if let Some(mut p) = v.prompt.take() {
                p.finish(false, cx);
            }
            v.set_state(State::Authenticating);
            v.on_msg(UiMsg::Progress(touch_progress()), cx);
            let old = v.question(cx).expect("first touch").id;
            v.on_msg(UiMsg::Progress(touch_progress()), cx);
            let current = v.question(cx).expect("second touch").id;
            assert_ne!(old, current);
            (old, current)
        });
        cx.update(|window, cx| {
            view.update(cx, |v, cx| v.window_key(old, &esc, window, cx));
        });
        view.update(cx, |v, cx| {
            assert!(
                matches!(v.state, State::Authenticating),
                "Esc for the old touch question does nothing: {:?}",
                v.state
            );
            assert_eq!(v.question(cx).map(|q| q.id), Some(current));
        });
        cx.update(|window, cx| {
            view.update(cx, |v, cx| v.window_key(current, &esc, window, cx));
        });
        view.update(cx, |v, cx| {
            assert!(
                matches!(v.state, State::Failed(Reason::Cancelled)),
                "{:?}",
                v.state
            );
            assert!(v.question(cx).map(|q| q.kind) != Some(Kind::SecurityKeyTouch));
            assert_eq!(v.answered().touch, Some(current));
        });
    }

    struct DummySession;
    impl crate::session::Session for DummySession {
        fn write(&self, _data: &[u8]) {}
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
    }

    struct DummyEvents;
    impl crate::session::EventSource for DummyEvents {
        fn recv(&mut self) -> Option<crate::session::SessionEvent> {
            None
        }
    }

    fn dummy_connected() -> crate::session::Connected {
        crate::session::Connected {
            session: Arc::new(DummySession),
            events: Box::new(DummyEvents),
        }
    }

    /// A slot with a reference: no "Keep for this tab" box, and a password kept before the
    /// bookmark got its reference is forgotten instead of sent.
    #[gpui::test]
    fn a_kept_password_never_stands_in_for_a_password_manager(cx: &mut TestAppContext) {
        let fake = crate::ext_connect::fakes::Fake::giving("looked-up");
        let session = nekoterm_store::Session::Ssh(nekoterm_store::model::SshSession {
            host: "one.example".into(),
            username: "ops".into(),
            ..Default::default()
        });
        let (services, ready) = crate::ext_connect::fakes::approved(&fake, session);
        let crate::connect::flow::Prepared::Ssh { external, .. } = ready else {
            panic!("ssh");
        };
        cx.update(|cx| cx.set_global(services));
        let (view, cx) = cx.add_window_view(|window, cx| {
            SshView::new_with_prompt_for_test("one.example", window, cx)
        });
        let ask = |v: &mut SshView, cx: &mut Context<SshView>| {
            let (reply, _rx) = oneshot::channel();
            let req = PasswordRequest {
                hop: nekoterm_core::ssh::Hop {
                    host: "one.example".into(),
                    port: 22,
                    user: "ops".into(),
                    index: 0,
                    total: 1,
                },
                attempt: 1,
                refused_before: None,
            };
            v.make_prompt(PromptReq::Password { req, reply }, cx);
            v.prompt.as_ref().expect("prompt").keep_method
        };
        view.update_in(cx, |v, window, cx| {
            assert!(ask(v, cx).is_some());
            // No network: an empty host fails at once.
            v.start.opts.target.host.clear();
            let dest = v.current_target();
            v.kept_pw.keep(dest.clone(), Secret::new("kept earlier"));
            v.start.external = external.refs.clone();
            assert!(ask(v, cx).is_none(), "the box is not offered");
            v.start_connect(SavedSecrets::default(), StartKind::RestartSame, window, cx);
            assert!(!v.kept_applied);
            assert!(!v.kept_pw.apply(&dest, 0, &mut SavedSecrets::default()));
        });
    }

    /// The password kept for the tab is the target's. A jump host that refuses the manager's
    /// password says nothing about it; the target refusing it does.
    #[gpui::test]
    fn a_kept_password_survives_a_refused_jump_host(cx: &mut TestAppContext) {
        use crate::ext_connect::fakes::{Fake, chained, without};
        let (services, refs) = chained(&Fake::giving("looked-up"));
        let refs = without(&refs, Use::Password(1));
        let lookups = services.clone();
        cx.update(|cx| cx.set_global(services));
        let (view, cx) = cx.add_window_view(|window, cx| {
            SshView::new_with_prompt_for_test("one.example", window, cx)
        });
        for refused_hop in [0, 1] {
            view.update_in(cx, |v, window, cx| {
                // No network: an empty host fails at once.
                v.start.opts.target.host.clear();
                v.start.opts.jumps = vec![v.start.opts.target.clone()];
                v.start.external = refs.clone();
                v.kept_pw.forget();
                let dest = v.current_target();
                v.kept_pw.keep(dest.clone(), Secret::new("kept"));
                v.set_state(State::Failed(Reason::Refused));
                v.start_connect(SavedSecrets::default(), StartKind::RestartSame, window, cx);
                assert!(v.kept_applied);

                // The questions of such an attempt, with what the tab gives its own prompter.
                let mut saved = SavedSecrets::default();
                assert!(v.kept_pw.apply(&dest, 1, &mut saved));
                let p = SavedSecretsPrompter::new(
                    Arc::new(nekoterm_core::ssh::DenyPrompter),
                    saved,
                    v.capture.clone(),
                    [0, 1].into(),
                )
                .with_external(Attempt::new(&lookups, &refs, false, |_| {}));
                let ask = |index, attempt| {
                    let req = PasswordRequest {
                        hop: nekoterm_core::ssh::Hop {
                            host: "h".into(),
                            port: 22,
                            user: "ops".into(),
                            index,
                            total: 2,
                        },
                        attempt,
                        refused_before: None,
                    };
                    runtime::handle()
                        .expect("runtime")
                        .block_on(p.password(req))
                };
                for hop in 0..=refused_hop {
                    assert!(ask(hop, 1).is_some());
                }
                assert!(ask(refused_hop, 2).is_none());
                let failed = SshError::AuthFailed { tried: Vec::new() };
                let e = if refused_hop == 0 {
                    SshError::Jump {
                        hop: 0,
                        host: "h".into(),
                        source: Box::new(failed),
                    }
                } else {
                    failed
                };
                v.on_msg(UiMsg::Connected(Err(e), 80, 24, Vec::new()), cx);
                let kept = v.kept_pw.apply(&dest, 1, &mut SavedSecrets::default());
                assert_eq!(kept, refused_hop == 0, "hop {refused_hop} refused");
            });
        }
    }

    /// A failed lookup is said once besides the log: in the question that follows, or as one toast
    /// when the connection ends without a question; and it is gone after the login.
    #[gpui::test]
    fn a_failed_lookup_is_said_in_the_question_or_as_one_toast(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|window, cx| {
            SshView::new_with_prompt_for_test("one.example", window, cx)
        });
        let toasts = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = toasts.clone();
        let _sub = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, ev: &SshEvent, _| {
                if let SshEvent::Notice(n) = ev {
                    seen.borrow_mut().push(n.clone());
                }
            })
        });
        let why = "pass could not give the password: no such entry.";
        let fail = |v: &mut SshView, use_, cx: &mut Context<SshView>| {
            v.prompt = None;
            v.set_state(State::Authenticating);
            v.on_ext(ExtEvent::Failed(use_, why.into()), cx);
            assert!(v.log.iter().any(|l| l.text == why));
        };
        let ended = |v: &mut SshView, e, cx: &mut Context<SshView>| {
            v.on_msg(UiMsg::Connected(Err(e), 80, 24, Vec::new()), cx);
        };

        view.update(cx, |v, cx| {
            fail(v, Use::Password(0), cx);
            let (reply, _rx) = oneshot::channel();
            let req = PasswordRequest {
                hop: nekoterm_core::ssh::Hop {
                    host: "one.example".into(),
                    port: 22,
                    user: "ops".into(),
                    index: 0,
                    total: 1,
                },
                attempt: 1,
                refused_before: None,
            };
            v.make_prompt(PromptReq::Password { req, reply }, cx);
            let p = v.prompt.as_ref().expect("prompt");
            assert_eq!(p.lookup.as_deref(), Some(why));
            ended(v, SshError::Cancelled, cx);
            assert!(v.notices.is_empty(), "{:?}", v.notices);
        });
        cx.run_until_parked();
        assert!(toasts.borrow().is_empty(), "{:?}", toasts.borrow());

        // The proxy's password: nothing is asked.
        view.update(cx, |v, cx| {
            fail(v, Use::ProxyPassword, cx);
            ended(v, SshError::Proxy(why.into()), cx);
            assert!(v.notices.is_empty());
        });
        cx.run_until_parked();
        assert_eq!(*toasts.borrow(), [why]);

        // A refusal is found out as the login ends: after the state changed.
        view.update(cx, |v, cx| {
            v.on_ext(ExtEvent::Refused(Use::Password(0), "refused".into()), cx);
            assert!(v.ext_line.is_none() && v.notices.is_empty());
        });
        cx.run_until_parked();
        assert_eq!(*toasts.borrow(), [why, "refused"]);

        // Logged in another way: nothing is said any more.
        view.update(cx, |v, cx| {
            v.set_state(State::Running);
            v.on_ext(ExtEvent::Failed(Use::Password(0), why.into()), cx);
            assert!(v.ext_line.is_none() && v.notices.is_empty());
        });
        cx.run_until_parked();
        assert_eq!(toasts.borrow().len(), 2);
    }

    #[gpui::test]
    fn kept_password_is_staged_until_auth_succeeds(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|window, cx| {
            SshView::new_with_prompt_for_test("prod.example", window, cx)
        });
        let dest = view.read_with(cx, |v, _| v.current_target());

        let open_pw_prompt = |v: &mut SshView, cx: &mut Context<SshView>| {
            let (reply, _rx) = oneshot::channel();
            v.make_prompt(
                PromptReq::Password {
                    req: PasswordRequest {
                        hop: nekoterm_core::ssh::Hop {
                            host: "prod.example".into(),
                            port: 22,
                            user: "ops".into(),
                            index: 0,
                            total: 1,
                        },
                        attempt: 1,
                        refused_before: None,
                    },
                    reply,
                },
                cx,
            );
        };

        // 1. Submitting with "Keep" checked stages the password without committing it yet;
        //    an auth rejection discards it so kept_pw never retains a rejected password.
        view.update(cx, |v, cx| {
            let p = v.prompt.as_mut().expect("initial password prompt");
            p.keep = true;
            let field = p.fields[0].clone();
            field.update(cx, |f, cx| f.set_text("wrong-pw", cx));
            v.submit_prompt(cx);
            assert!(v.pending_kept_pw.is_some());
            assert!(
                !v.kept_pw.apply(&dest, 0, &mut SavedSecrets::default()),
                "password must not commit to kept_pw before auth succeeds"
            );
            v.on_msg(
                UiMsg::Connected(Err(SshError::Timeout { stage: "auth" }), 80, 24, Vec::new()),
                cx,
            );
            assert!(v.pending_kept_pw.is_none());
            assert!(!v.kept_pw.apply(&dest, 0, &mut SavedSecrets::default()));
        });

        // 2. Cancelling connect discards staged kept password.
        view.update(cx, |v, cx| {
            open_pw_prompt(v, cx);
            let p = v.prompt.as_mut().expect("prompt");
            p.keep = true;
            let field = p.fields[0].clone();
            field.update(cx, |f, cx| f.set_text("cancelled-connect", cx));
            v.submit_prompt(cx);
            assert!(v.pending_kept_pw.is_some());
            v.cancel_connect(cx);
            assert!(v.pending_kept_pw.is_none());
            assert!(!v.kept_pw.apply(&dest, 0, &mut SavedSecrets::default()));
        });

        // 3. Cancelling a follow-up prompt discards staged kept password.
        view.update(cx, |v, cx| {
            open_pw_prompt(v, cx);
            let p = v.prompt.as_mut().expect("prompt");
            p.keep = true;
            let field = p.fields[0].clone();
            field.update(cx, |f, cx| f.set_text("cancelled-prompt", cx));
            v.submit_prompt(cx);
            open_pw_prompt(v, cx);
            v.cancel_prompt(cx);
            assert!(v.pending_kept_pw.is_none());
            assert!(!v.kept_pw.apply(&dest, 0, &mut SavedSecrets::default()));
        });

        // 4. Vault lock (clear_secrets) clears staged kept password.
        view.update(cx, |v, cx| {
            open_pw_prompt(v, cx);
            let p = v.prompt.as_mut().expect("prompt");
            p.keep = true;
            let field = p.fields[0].clone();
            field.update(cx, |f, cx| f.set_text("locked-pw", cx));
            v.submit_prompt(cx);
            v.clear_secrets(cx);
            assert!(v.pending_kept_pw.is_none());
            assert!(!v.kept_pw.apply(&dest, 0, &mut SavedSecrets::default()));
        });

        // 5. Auth success commits the staged password into kept_pw (even when an older saved
        //    password was refused earlier in the same attempt).
        view.update(cx, |v, cx| {
            open_pw_prompt(v, cx);
            let p = v.prompt.as_mut().expect("prompt");
            p.keep = true;
            let field = p.fields[0].clone();
            field.update(cx, |f, cx| f.set_text("good-pw", cx));
            v.submit_prompt(cx);
            v.last_method = Some("password");
            v.capture.lock().unwrap().saved_password_refused = true;
            v.install_connected_terminal(dummy_connected(), None, 80, 24, Vec::new(), cx);
            assert!(v.pending_kept_pw.is_none());
            let mut saved = SavedSecrets::default();
            assert!(v.kept_pw.apply(&dest, 0, &mut saved));
            assert_eq!(
                saved.password(0).as_ref().map(Secret::expose),
                Some("good-pw")
            );
        });

        // 6. Submitting with "Keep" unchecked forgets the previously kept password upon success.
        view.update(cx, |v, cx| {
            open_pw_prompt(v, cx);
            let p = v.prompt.as_mut().expect("prompt");
            p.keep = false;
            let field = p.fields[0].clone();
            field.update(cx, |f, cx| f.set_text("ephemeral-pw", cx));
            v.submit_prompt(cx);
            v.last_method = Some("password");
            v.install_connected_terminal(dummy_connected(), None, 80, 24, Vec::new(), cx);
            assert!(v.pending_kept_pw.is_none());
            assert!(!v.kept_pw.apply(&dest, 0, &mut SavedSecrets::default()));
        });

        // 7. A wrong password followed by a different auth method (e.g. publickey) must not
        //    commit the staged password into kept_pw.
        view.update(cx, |v, cx| {
            open_pw_prompt(v, cx);
            let p = v.prompt.as_mut().expect("prompt");
            p.keep = true;
            let field = p.fields[0].clone();
            field.update(cx, |f, cx| f.set_text("wrong-then-pubkey", cx));
            v.submit_prompt(cx);
            v.last_method = Some("publickey");
            v.install_connected_terminal(dummy_connected(), None, 80, 24, Vec::new(), cx);
            assert!(v.pending_kept_pw.is_none());
            assert!(!v.kept_pw.apply(&dest, 0, &mut SavedSecrets::default()));
        });
    }

    #[gpui::test]
    fn carried_grid_cleared_on_target_change_and_edit_retry(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut v = SshView::new_with_prompt_for_test("127.0.0.1", window, cx);
            v.start.opts.target.host.clear();
            if let Some(mut p) = v.prompt.take() {
                p.finish(false, cx);
            }
            v.install_connected_terminal(dummy_connected(), None, 80, 24, Vec::new(), cx);
            v
        });
        let carried = view.read_with(cx, |v, cx| {
            v.term
                .as_ref()
                .expect("term")
                .read(cx)
                .terminal()
                .expect("terminal")
                .term
                .clone()
        });

        // Same-target reconnect preserves self.kept.
        cx.update(|window, app| {
            view.update(app, |v, cx| {
                v.kept = Some(carried.clone());
                v.start_connect(SavedSecrets::default(), StartKind::RestartSame, window, cx);
                assert!(v.kept.is_some(), "same-target reconnect keeps carried grid");
                v.cancel_connect(cx);
            });
        });

        // Target/privacy change clears self.kept and does not carry from the old terminal.
        cx.update(|window, app| {
            view.update(app, |v, cx| {
                v.kept = Some(carried.clone());
                v.start_connect(
                    SavedSecrets::default(),
                    StartKind::Reconnect {
                        target_changed: true,
                    },
                    window,
                    cx,
                );
                assert!(
                    v.kept.is_none(),
                    "target_changed reconnect must clear carried grid"
                );
                v.cancel_connect(cx);
            });
        });

        // Edit and retry clears self.kept as well.
        cx.update(|window, app| {
            view.update(app, |v, cx| {
                v.set_state(State::Failed(Reason::Refused));
                v.kept = Some(carried.clone());
                v.retry_edited(
                    disconnect::Target {
                        host: "127.0.0.1".into(),
                        port: 1,
                        user: "ops".into(),
                    },
                    window,
                    cx,
                );
                assert!(v.kept.is_none(), "retry_edited must clear carried grid");
                v.cancel_connect(cx);
            });
        });
    }

    #[gpui::test]
    fn visibility_gates_metrics_poller_and_preserves_cached_metrics(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut v = SshView::new_with_prompt_for_test("127.0.0.1", window, cx);
            v.start.opts.target.host.clear();
            if let Some(mut p) = v.prompt.take() {
                p.finish(false, cx);
            }
            v.install_connected_terminal(dummy_connected(), None, 80, 24, Vec::new(), cx);
            v
        });

        let sample = nekoterm_core::ssh::metrics::ServerMetrics {
            cpu_pct: Some(25.0),
            mem_used_mb: 1024,
            mem_total_mb: 4096,
            load_1m: 0.5,
            disk_used_pct: Some(42),
        };

        cx.update(|_window, app| {
            view.update(app, |v, cx| {
                // Verify default visibility is true and host_key_matches matches host_key.
                assert!(v.visible);
                let hk = v.host_key();
                assert!(v.host_key_matches(&hk));
                assert!(
                    !v.host_key_matches(&crate::files_toggle::HostKey::Bookmark("other".into()))
                );

                // Simulate an active poller handle + cached metrics reading with resource bar enabled.
                v.settings.ssh_resource_bar = true;
                v.metrics = Some(sample);
                let handle = runtime::spawn(async {
                    std::future::pending::<()>().await;
                })
                .expect("tokio runtime");
                v._metrics = Some(AbortOnDrop(handle));
                assert!(v._metrics.is_some());

                // Hiding the pane stops the poller while keeping cached metrics intact.
                v.set_visible(false, cx);
                assert!(!v.visible);
                assert!(
                    v._metrics.is_none(),
                    "hidden pane must abort metrics poller"
                );
                assert_eq!(
                    v.metrics,
                    Some(sample),
                    "hidden pane must keep cached metrics while ssh_resource_bar is enabled"
                );
                assert!(!v.want_metrics_poller());

                // Showing the pane again marks it visible (without clearing cached metrics).
                v.set_visible(true, cx);
                assert!(v.visible);
                assert_eq!(v.metrics, Some(sample));

                // Disabling ssh_resource_bar clears cached metrics.
                v.settings.ssh_resource_bar = false;
                v.sync_metrics_poller(cx);
                assert!(v.metrics.is_none());
            });
        });
    }
}

#[cfg(all(test, not(windows)))]
#[path = "ssh_view_resilient_tests.rs"]
mod resilient_view_tests;
