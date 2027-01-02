//! The store and network half of the multi-host runner (no gpui): what a bookmark resolves to
//! now, and the connector the engine calls just before each host starts.
//!
//! A batch run asks nothing. The host key policy is forced to strict on every hop, the prompter
//! refuses everything but saved secrets, and every check made for the question is made again
//! right before the host runs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures::future::BoxFuture;
use nekoterm_core::ssh::{
    AuthMaterial, ChangedHostKey, ConnectOptions, DenyPrompter, HostClock, KbdIntRequest,
    MultiExecLease, PassphraseRequest, PasswordRequest, Progress, Prompter, Secret, SharedSshLease,
    SshConnection, SshError, SshShareKey, StrictHostKeyChecking, UnknownHost,
};
use nekoterm_store::env_label;
use nekoterm_store::model::Session;
use nekoterm_store::settings::AppSettings;
use tokio::sync::{mpsc, oneshot};

use crate::app::Services;
use crate::binding_trust;
use crate::connect::flow::{Prepared, prepare};
use crate::connect::prompter::password_hops;
use crate::connect::{
    ConnectPlan, PlanDefaults, SavedSecrets, SavedSecretsPrompter, SharedCapture,
    plan_from_bookmark,
};
use crate::ext_connect::{Attempt, ExtEvent, ExtRef, ExtRefs, managers_of};
use crate::multi_runner::{PlannedHost, changed_since_confirmed, env_of};
use crate::prod_shield;

pub const LOCKED_REFUSAL: &str =
    "The saved passwords are locked. Nothing was run. Unlock, then retry.";
pub const CLOSED_REFUSAL: &str = "The run was closed. Nothing was run.";
pub const UNKNOWN_KEY: &str = "The host key is not in known_hosts. Connect to this host in a tab once to check and save it, then retry.";
pub const CHANGED_KEY: &str =
    "HOST KEY CHANGED. Nothing was run. Connect to this host in a tab to review it.";
pub const NEEDS_INPUT: &str = "Sign-in needs input: no saved password or SSH agent key was accepted. Connect to this host in a tab, or save its password.";

/// A host whose password comes from a manager entry the user has not allowed yet. A run asks
/// nothing, so it is refused.
fn not_allowed(refs: &[ExtRef]) -> String {
    format!(
        "Its password comes from {}, and that has not been allowed on this computer. Connect to this host in a tab once to review it, then retry.",
        managers_of(refs)
    )
}

/// Where ssh_config defaults come from (the user's own file, unless a test says otherwise).
pub type Defaults = Arc<dyn Fn(&AppSettings) -> PlanDefaults + Send + Sync>;

pub fn user_defaults() -> Defaults {
    Arc::new(PlanDefaults::from_ssh_config_with_settings)
}

/// Nothing a batch run connects with may accept a host key, ask, or open anything besides the
/// command's own channel.
pub fn harden(o: &mut ConnectOptions) {
    o.strict_host_key_checking = StrictHostKeyChecking::Yes;
    // A hop's own setting (from its ssh_config block) would override the one above.
    for ep in o.jumps.iter_mut().chain(std::iter::once(&mut o.target)) {
        ep.strict_host_key_checking = None;
    }
    o.session_trust = None;
    o.forwards.clear();
    o.forward_x11 = false;
    o.forward_x11_trusted = false;
    o.forward_agent = false;
}

/// The command firewall's rule that `command` hits, if the firewall is on.
fn firewall_rule(settings: &AppSettings, command: &str) -> Option<String> {
    if !prod_shield::firewall_enabled(settings) {
        return None;
    }
    prod_shield::inspect_multiline(command, &prod_shield::custom_rules(settings))
        .map(|h| h.rule.to_string())
}

/// What bookmark `id` is now: its route (hardened), its environment and what the command
/// firewall says. Reads no secret. BLOCKING.
pub fn target(
    services: &Services,
    id: &str,
    command: &str,
    defaults: &Defaults,
    // Production already, by an open pane: the firewall applies whatever the bookmark says.
    pane_prod: bool,
) -> Result<(PlannedHost, ConnectPlan), String> {
    let store = services.store();
    let read = |e: nekoterm_store::Error| crate::app::describe_store_error(&e);
    let bookmark = store.get_bookmark(id).map_err(read)?;
    if !matches!(bookmark.session, Session::Ssh(_)) {
        return Err("This bookmark is no longer an SSH host.".to_string());
    }
    let settings = store.settings().map_err(read)?;
    let resolved = binding_trust::resolve(&bookmark, &|id| store.get_bookmark(id).ok());
    let fingerprint = services.trust_key().fingerprint(&resolved);
    let mut plan = plan_from_bookmark(&bookmark, &|id| resolved.lookup(id), &defaults(&settings))
        .map_err(|e| e.to_string())?;
    harden(&mut plan.options);

    // A failed read here stops the host: an unread folder or profile could hide its PROD label.
    let groups = store.list_groups().map_err(read)?;
    let profiles = store.list_profiles().map_err(read)?;
    let labels = env_label::labels(settings.extra.get(env_label::SETTING_KEY));
    let env = env_of(
        &labels,
        bookmark.env_label(),
        bookmark.group_id.as_deref(),
        bookmark.profile_id.as_deref(),
        &groups,
        &profiles,
    );
    let is_prod = env.is_some_and(|l| l.id == env_label::PRODUCTION);
    let rule = (is_prod || pane_prod)
        .then(|| firewall_rule(&settings, command))
        .flatten();
    let t = &plan.options.target;
    let host = PlannedHost {
        id: id.to_string(),
        label: crate::ui::display::title_text(&bookmark.title, "this bookmark"),
        destination: crate::ui::display::display_text(
            &format!("{}@{}:{}", t.user, t.host, t.port),
            256,
        ),
        host: t.host.clone(),
        port: t.port,
        route: SshShareKey::from_options(&plan.options, &AuthMaterial::default()),
        fingerprint,
        is_prod,
        env_name: env.map(|l| l.name.clone()),
        rule,
    };
    Ok((host, plan))
}

/// A host as it looks when Run is selected.
pub enum Preflight {
    Ready {
        host: Box<PlannedHost>,
        /// The firewall rule the command would hit were the host Production (an open pane can
        /// make it so).
        hit: Option<String>,
    },
    /// It has saved secrets in a locked vault: unlock before anything runs.
    Locked,
    /// It cannot run; the reason.
    Failed(String),
}

/// BLOCKING.
pub fn preflight(services: &Services, id: &str, command: &str, defaults: &Defaults) -> Preflight {
    let (host, _) = match target(services, id, command, defaults, false) {
        Ok(t) => t,
        Err(e) => return Preflight::Failed(e),
    };
    let settings = match services.store().settings() {
        Ok(s) => s,
        Err(e) => return Preflight::Failed(crate::app::describe_store_error(&e)),
    };
    // Only to learn whether an unlock is needed; what it decrypts is dropped here.
    match prepare(services, id, &defaults(&settings), Some(&host.fingerprint)) {
        Prepared::Ssh { external, .. } if !external.approval.is_empty() => {
            Preflight::Failed(not_allowed(&external.approval))
        }
        Prepared::Ssh { .. } => Preflight::Ready {
            host: Box::new(host),
            hit: firewall_rule(&settings, command),
        },
        Prepared::NeedsUnlock { .. } => Preflight::Locked,
        Prepared::Failed(e) | Prepared::BookmarkNotFound(e) => Preflight::Failed(e),
        _ => Preflight::Failed("This bookmark is no longer an SSH host.".to_string()),
    }
}

/// The question to the UI: may this host go on, judged by the panes open now?
pub struct GateAsk {
    pub id: String,
    /// The connection the command would run on, once there is one.
    pub conn_id: Option<u64>,
    pub reply: oneshot::Sender<Result<(), &'static str>>,
}

/// Everything one run's connector needs. Fixed when the run starts.
pub struct RunContext {
    pub services: Services,
    pub defaults: Defaults,
    pub command: String,
    /// The confirmed hosts by bookmark id.
    pub hosts: HashMap<String, PlannedHost>,
    pub asks: mpsc::UnboundedSender<GateAsk>,
    /// Connection sharing is on and this is not a temporary session.
    pub share: bool,
    /// Why the connector refused a host, by id, in plain words.
    pub notes: Arc<Mutex<HashMap<String, String>>>,
    /// A host began (true) or stopped (false) waiting for a touch of a security key.
    pub touches: mpsc::UnboundedSender<(String, bool)>,
}

/// A batch run's prompter: refuses every question, and passes on that a security key waits.
pub struct BatchPrompter {
    id: String,
    touches: mpsc::UnboundedSender<(String, bool)>,
}

impl Prompter for BatchPrompter {
    fn password(&self, req: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
        DenyPrompter.password(req)
    }
    fn key_passphrase(&self, req: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
        DenyPrompter.key_passphrase(req)
    }
    fn keyboard_interactive(&self, req: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
        DenyPrompter.keyboard_interactive(req)
    }
    fn confirm_unknown_host(&self, info: UnknownHost) -> BoxFuture<'_, bool> {
        DenyPrompter.confirm_unknown_host(info)
    }
    fn confirm_changed_host_key(&self, info: ChangedHostKey) -> BoxFuture<'_, bool> {
        DenyPrompter.confirm_changed_host_key(info)
    }
    fn is_interactive(&self) -> bool {
        false
    }
    fn progress(&self, p: Progress) {
        let waiting = match p {
            Progress::SecurityKeyTouch { .. } | Progress::SecurityKeyQueued { .. } => true,
            Progress::SecurityKeyDone { .. } => false,
            _ => return,
        };
        // A closed dialog no longer listens.
        let _ = self.touches.send((self.id.clone(), waiting));
    }
}

impl RunContext {
    async fn ask(&self, id: &str, conn_id: Option<u64>) -> Result<(), String> {
        let (reply, answer) = oneshot::channel();
        let ask = GateAsk {
            id: id.to_string(),
            conn_id,
            reply,
        };
        self.asks.send(ask).map_err(|_| CLOSED_REFUSAL)?;
        match answer.await {
            Ok(r) => r.map_err(str::to_string),
            Err(_) => Err(CLOSED_REFUSAL.to_string()),
        }
    }
}

/// The plain words for a connect error.
pub fn explain(e: &SshError) -> String {
    match e {
        SshError::Jump { host, source, .. } => {
            format!("Jump host {host}: {}", explain(source))
        }
        SshError::HostKeyRejected { .. } => UNKNOWN_KEY.to_string(),
        SshError::HostKeyChanged { .. } => CHANGED_KEY.to_string(),
        SshError::AuthFailed { .. } | SshError::Cancelled | SshError::KeyLoad { .. } => {
            NEEDS_INPUT.to_string()
        }
        other => other.to_string(),
    }
}

/// The host as it is now, refused if that differs from what was confirmed. BLOCKING.
fn recheck(ctx: &RunContext, confirmed: &PlannedHost) -> Result<ConnectPlan, String> {
    let (now, plan) = target(
        &ctx.services,
        &confirmed.id,
        &ctx.command,
        &ctx.defaults,
        confirmed.is_prod,
    )?;
    match changed_since_confirmed(confirmed, &now) {
        Some(why) => Err(why.to_string()),
        None => Ok(plan),
    }
}

struct Ready {
    options: ConnectOptions,
    saved: SavedSecrets,
    degraded: bool,
    external: Arc<ExtRefs>,
}

/// [`recheck`], then the saved secrets for the route just checked. BLOCKING.
fn ready(ctx: &RunContext, confirmed: &PlannedHost) -> Result<Ready, String> {
    let plan = recheck(ctx, confirmed)?;
    let settings = ctx
        .services
        .store()
        .settings()
        .map_err(|e| crate::app::describe_store_error(&e))?;
    let defaults = (ctx.defaults)(&settings);
    match prepare(
        &ctx.services,
        &confirmed.id,
        &defaults,
        Some(&confirmed.fingerprint),
    ) {
        Prepared::Ssh { external, .. } if !external.approval.is_empty() => {
            Err(not_allowed(&external.approval))
        }
        Prepared::Ssh {
            plan: mut fresh,
            saved,
            degraded_secrets,
            external,
            ..
        } => {
            harden(&mut fresh.options);
            // The secrets are bound to the route `prepare` planned: it must be the checked one.
            let route = |o| SshShareKey::from_options(o, &AuthMaterial::default());
            if route(&fresh.options) != route(&plan.options) {
                return Err(crate::multi_runner::CHANGED_REFUSAL.to_string());
            }
            Ok(Ready {
                options: fresh.options,
                saved,
                degraded: degraded_secrets,
                external: external.refs,
            })
        }
        Prepared::NeedsUnlock { .. } => Err(LOCKED_REFUSAL.to_string()),
        Prepared::Failed(e) | Prepared::BookmarkNotFound(e) => Err(e),
        _ => Err("This bookmark is no longer an SSH host.".to_string()),
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let handle = nekoterm_core::ssh::runtime::handle().map_err(|e| e.to_string())?;
    match handle.spawn_blocking(work).await {
        Ok(r) => r,
        Err(_) => Err("Could not check this host.".to_string()),
    }
}

async fn open(
    ctx: &Arc<RunContext>,
    id: &str,
    cancel: &AtomicBool,
    on_lookup: impl Fn(ExtEvent) + Send + Sync + 'static,
) -> Result<SharedSshLease, String> {
    let confirmed = ctx
        .hosts
        .get(id)
        .cloned()
        .ok_or_else(|| "This host is not part of the run.".to_string())?;
    ctx.ask(id, None).await?;
    let ready = {
        let (ctx, confirmed) = (ctx.clone(), confirmed.clone());
        blocking(move || ready(&ctx, &confirmed)).await?
    };
    // The keychain may have kept that waiting: ask about the panes again before dialling.
    ctx.ask(id, None).await?;
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".to_string());
    }

    let Ready {
        options,
        saved,
        degraded,
        external,
    } = ready;
    let key = (ctx.share && !degraded && !saved.is_stale())
        .then(|| {
            let material =
                external.tag_material(saved.auth_material_for_bookmark(Some(id)), Some(id));
            SshShareKey::from_options(&options, &material)
        })
        .flatten();
    // Looked up only if the connection asks; dropped (and so cancelled) with this host.
    let lookups = Attempt::new(&ctx.services, &external, true, on_lookup);
    let _cancel = lookups.as_ref().map(|a| a.canceller());
    let capture: SharedCapture = Arc::default();
    let target_hop = options.jumps.len();
    // To tell a lock during the login from a login that needs the user.
    let witness = saved.clone();
    let prompter = Arc::new(
        SavedSecretsPrompter::new(
            Arc::new(BatchPrompter {
                id: id.to_string(),
                touches: ctx.touches.clone(),
            }),
            saved,
            capture.clone(),
            password_hops(&options),
        )
        .with_external(lookups.clone()),
    );
    let lease = match key {
        Some(key) => ctx
            .services
            .ssh_pool()
            .acquire_or_connect_unattended_if(
                key,
                move || async move { SshConnection::connect(&options, prompter).await },
                move |_| {
                    !capture
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .saved_password_refused
                },
            )
            .await
            .map(|a| a.lease),
        None => SshConnection::connect(&options, prompter)
            .await
            .map(|c| SharedSshLease::unpooled(Arc::new(c))),
    }
    .map_err(|e| {
        // A lookup that gave nothing (or a refused password) is the reason to show, if the
        // connection failed for want of just that.
        if let Some(a) = &lookups {
            a.login_failed(&e, target_hop);
        }
        let why = lookups
            .as_ref()
            .and_then(|a| a.failure_for(&e, target_hop))
            .unwrap_or_else(|| explain(&e));
        if why == NEEDS_INPUT && witness.is_stale() {
            LOCKED_REFUSAL.to_string()
        } else {
            why
        }
    })?;
    drop(witness);

    // Connecting can take the whole time limit: check again before the command goes out.
    {
        let (ctx, confirmed) = (ctx.clone(), confirmed);
        blocking(move || recheck(&ctx, &confirmed).map(|_| ())).await?;
    }
    ctx.ask(id, Some(lease.conn().id())).await?;
    Ok(lease)
}

/// The engine's connector for one host.
pub async fn connect(
    ctx: Arc<RunContext>,
    id: String,
    cancel: Arc<AtomicBool>,
    clock: HostClock,
) -> Result<MultiExecLease, SshError> {
    // The host's time limit stands still during a lookup, from before it waits for anything: other
    // hosts may be at the password manager, and a lookup has its own, longer, time-out. Dropping
    // the connection drops the hold with it.
    let hold = Mutex::new(None);
    let on_lookup = move |e: ExtEvent| {
        let mut hold = hold.lock().unwrap_or_else(PoisonError::into_inner);
        match e {
            ExtEvent::Started => *hold = Some(clock.hold()),
            ExtEvent::Done | ExtEvent::Failed(..) => *hold = None,
            ExtEvent::Queued(_) | ExtEvent::Waiting(_) | ExtEvent::Refused(..) => {}
        }
    };
    match open(&ctx, &id, &cancel, on_lookup).await {
        Ok(lease) => Ok(MultiExecLease::Shared(lease)),
        Err(why) => {
            ctx.notes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id, why.clone());
            Err(SshError::Config(why))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
