//! Pure, UI-free policy engine, FIFO approval queue, non-PROD session grant store, TOCTOU
//! re-check, and bounded audit log for the Live MCP Bridge (`Read + Act` mode).
//!
//! Kept completely free of `gpui` types so every security invariant is directly unit-tested
//! without a display server.

use crate::prod_shield;
use crate::ui::display::display_text;
use nekoterm_core::mcp::strip_ansi_and_sanitize;
use nekoterm_core::stream::text::clean_line;
use nekoterm_ipc::mcp_bridge::{BridgeError, BridgeErrorCode, BridgeMode};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum combined active + queued pending approval requests; a 9th concurrent request fails
/// immediately with [`BridgeErrorCode::QueueFull`].
pub const MAX_APPROVAL_QUEUE: usize = 8;

/// Maximum time a pending approval request waits before failing with
/// [`BridgeErrorCode::ApprovalTimedOut`].
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum entries retained in the in-memory sanitized MCP audit ring buffer.
pub const MAX_AUDIT_ENTRIES: usize = 100;

/// Current Unix timestamp in seconds (best-effort monotonic fallback to 0 on clock skew).
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Sanitize arbitrary untrusted text into a single bounded display line with zero ANSI/control
/// residue.
pub fn clean_audit_text(raw: &str, max_chars: usize) -> String {
    clean_line(&strip_ansi_and_sanitize(raw), max_chars)
}

/// Tool/capability scope for a non-PROD session grant so a grant for one tool can never
/// auto-allow a different tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrantScope {
    OpenSession,
    SshExec,
    SendToPane,
    SftpWrite,
}

impl GrantScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenSession => "open_session",
            Self::SshExec => "ssh_exec",
            Self::SendToPane => "send_to_pane",
            Self::SftpWrite => "sftp_write_file",
        }
    }
}

/// Target resource covered by a non-PROD session grant.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GrantTarget {
    Bookmark(String),
    Pane(u64),
}

/// Scope key for a non-PROD "Allow for this session" grant, pinned to both tool capability and
/// target resource.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionGrantKey {
    pub scope: GrantScope,
    pub target: GrantTarget,
}

impl SessionGrantKey {
    pub fn bookmark(scope: GrantScope, id: impl Into<String>) -> Self {
        Self {
            scope,
            target: GrantTarget::Bookmark(id.into()),
        }
    }

    pub fn pane(scope: GrantScope, pane_id: u64) -> Self {
        Self {
            scope,
            target: GrantTarget::Pane(pane_id),
        }
    }
}

/// One active non-PROD session grant displayed in the MCP Bridge Activity dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGrant {
    pub key: SessionGrantKey,
    pub label: String,
    pub granted_at_unix_secs: u64,
}

/// Store of active non-PROD session grants.
#[derive(Debug, Default, Clone)]
pub struct GrantStore {
    grants: Vec<SessionGrant>,
}

impl GrantStore {
    /// Insert or refresh a non-PROD session grant.
    pub fn grant(&mut self, key: SessionGrantKey, label: String, now_unix_secs: u64) {
        let label = clean_audit_text(&label, 120);
        if let Some(existing) = self.grants.iter_mut().find(|g| g.key == key) {
            existing.label = label;
            existing.granted_at_unix_secs = now_unix_secs;
            return;
        }
        self.grants.push(SessionGrant {
            key,
            label,
            granted_at_unix_secs: now_unix_secs,
        });
    }

    /// True if an active grant for `scope` covers either `bookmark_id` or `pane_id`.
    pub fn covers(
        &self,
        scope: GrantScope,
        pane_id: Option<u64>,
        bookmark_id: Option<&str>,
    ) -> bool {
        self.grants.iter().any(|g| {
            g.key.scope == scope
                && match &g.key.target {
                    GrantTarget::Bookmark(bm) => bookmark_id.is_some_and(|b| b == bm),
                    GrantTarget::Pane(pid) => pane_id.is_some_and(|p| p == *pid),
                }
        })
    }

    /// Remove one grant by key. Returns `true` if a grant was removed.
    pub fn remove(&mut self, key: &SessionGrantKey) -> bool {
        let before = self.grants.len();
        self.grants.retain(|g| &g.key != key);
        self.grants.len() != before
    }

    /// Invalidate all grants for a single tool/capability `scope` (called when an opt-in
    /// capability such as `send_to_pane` or `sftp_write` is disabled in Settings).
    pub fn invalidate_scope(&mut self, scope: GrantScope) -> bool {
        let before = self.grants.len();
        self.grants.retain(|g| g.key.scope != scope);
        self.grants.len() != before
    }

    /// Invalidate any grant across all tool scopes bound to `pane_id` or its `bookmark_id`
    /// (called on pane close, disconnect, or when Observe mode is enabled on a pane).
    pub fn invalidate_pane(&mut self, pane_id: u64, bookmark_id: Option<&str>) -> bool {
        let before = self.grants.len();
        self.grants.retain(|g| match &g.key.target {
            GrantTarget::Pane(pid) => *pid != pane_id,
            GrantTarget::Bookmark(bm) => bookmark_id.is_none_or(|b| b != bm),
        });
        self.grants.len() != before
    }

    /// Invalidate all grants across all tool scopes matching any pane ID in `pane_ids` or any
    /// bookmark ID in `bookmark_ids` (used when Observe mode is enabled on a tmux gateway, tmux
    /// child, or shared SSH connection).
    pub fn invalidate_many(&mut self, pane_ids: &[u64], bookmark_ids: &[String]) -> bool {
        if pane_ids.is_empty() && bookmark_ids.is_empty() {
            return false;
        }
        let before = self.grants.len();
        self.grants.retain(|g| match &g.key.target {
            GrantTarget::Pane(pid) => !pane_ids.contains(pid),
            GrantTarget::Bookmark(bm) => !bookmark_ids.iter().any(|b| b == bm),
        });
        self.grants.len() != before
    }

    /// Remove any grant whose target has become Production.
    pub fn invalidate_if_prod(
        &mut self,
        is_bookmark_prod: impl Fn(&str) -> bool,
        is_pane_prod: impl Fn(u64) -> bool,
    ) -> bool {
        let before = self.grants.len();
        self.grants.retain(|g| match &g.key.target {
            GrantTarget::Bookmark(bm) => !is_bookmark_prod(bm),
            GrantTarget::Pane(pid) => !is_pane_prod(*pid),
        });
        self.grants.len() != before
    }

    /// Clear every active session grant (Kill Switch, vault lock, or mode drop from `Act`).
    pub fn clear(&mut self) -> usize {
        let n = self.grants.len();
        self.grants.clear();
        n
    }

    pub fn list(&self) -> &[SessionGrant] {
        &self.grants
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }
}

/// Snapshot of one open pane used to detect cross-pane Observe mode (preventing bypass via
/// `bookmark_id` or a shared SSH connection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPaneObserveInfo {
    pub pane_id: u64,
    pub bookmark_id: Option<String>,
    pub ssh_conn_id: Option<u64>,
    pub observe_mode: bool,
}

/// True if ANY open pane referencing the target `pane_id`, `bookmark_id`, or `ssh_conn_id` is in
/// Observe mode.
pub fn any_matching_pane_observe(
    target_pane_id: Option<u64>,
    target_bookmark_id: Option<&str>,
    target_conn_id: Option<u64>,
    open_panes: &[OpenPaneObserveInfo],
) -> bool {
    open_panes.iter().any(|p| {
        if !p.observe_mode {
            return false;
        }
        let matches_pane = target_pane_id.is_some_and(|pid| p.pane_id == pid);
        let matches_bookmark =
            target_bookmark_id.is_some_and(|bm| p.bookmark_id.as_deref() == Some(bm));
        let matches_conn = target_conn_id
            .filter(|&id| id != 0)
            .is_some_and(|cid| p.ssh_conn_id == Some(cid));
        matches_pane || matches_bookmark || matches_conn
    })
}

/// Kind of `Read + Act` tool being evaluated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActToolKind {
    OpenSession,
    SshExec,
    SendToPane,
    SftpWriteFile,
    SftpDelete,
}

impl ActToolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenSession => "open_session",
            Self::SshExec => "ssh_exec",
            Self::SendToPane => "send_to_pane",
            Self::SftpWriteFile => "sftp_write_file",
            Self::SftpDelete => "sftp_delete",
        }
    }
}

/// Resolved target metadata for policy evaluation and TOCTOU re-checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActTargetInfo {
    pub tool: ActToolKind,
    pub target_summary: String,
    pub grant_key: SessionGrantKey,
    pub pane_id: Option<u64>,
    pub bookmark_id: Option<String>,
    pub is_private: bool,
    pub is_observe: bool,
    pub is_prod: bool,
    pub env_label: Option<String>,
    pub command: Option<String>,
}

/// Outcome of [`evaluate_act_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActPolicyDecision {
    /// Hard-blocked immediately; never prompts.
    Block(BridgeError),
    /// Automatically allowed by an existing non-PROD session grant.
    AutoAllowByGrant { grant_key: SessionGrantKey },
    /// Must prompt the user for confirmation.
    Prompt {
        danger: bool,
        quiet_period: bool,
        allow_session_grant: bool,
        firewall_reason: Option<String>,
    },
}

/// Inspect an optional command string against Prod Shield built-in and custom rules.
pub fn inspect_act_command(command: Option<&str>, custom_rules: &[String]) -> Option<String> {
    let cmd = command?;
    prod_shield::inspect_multiline(cmd, custom_rules).map(|hit| display_text(&hit.detail, 200))
}

/// Evaluate Read + Act security policy for one request.
///
/// Enforces:
/// * `quitting` -> `NotConnected`, `Off` -> `BridgeDisabled`, `Read` -> `CapabilityDisabled`.
/// * `Private` -> `PaneNotFound` (never discloses existence).
/// * `Observe` (including any open pane matching bookmark or shared SSH connection) -> `ObserveMode`.
/// * `PROD` + `block_prod_act` -> `ProdBlocked`.
/// * `PROD` or Prod Shield firewall match -> NEVER auto-allowed by a session grant; ALWAYS
///   prompts with `danger: true`, `quiet_period: true`, `allow_session_grant: false`.
/// * Non-PROD, non-firewall-matched targets may auto-allow if covered by an active session grant,
///   or prompt with `allow_session_grant: true`.
pub fn evaluate_act_policy(
    mode: BridgeMode,
    quitting: bool,
    block_prod_act: bool,
    target: &ActTargetInfo,
    custom_rules: &[String],
    grants: &GrantStore,
) -> ActPolicyDecision {
    if quitting {
        return ActPolicyDecision::Block(BridgeError::new(
            BridgeErrorCode::NotConnected,
            "NekoTerm is quitting.",
        ));
    }
    if mode == BridgeMode::Off {
        return ActPolicyDecision::Block(BridgeError::new(
            BridgeErrorCode::BridgeDisabled,
            "Live MCP bridge is disabled in Settings.",
        ));
    }
    if mode != BridgeMode::Act {
        return ActPolicyDecision::Block(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "Read + Act mode is disabled in Settings.",
        ));
    }
    if target.is_private {
        return ActPolicyDecision::Block(BridgeError::new(
            BridgeErrorCode::PaneNotFound,
            "Pane not found.",
        ));
    }
    if target.is_observe {
        return ActPolicyDecision::Block(BridgeError::new(
            BridgeErrorCode::ObserveMode,
            "Target session is in Observe mode (read-only).",
        ));
    }
    if target.is_prod && block_prod_act {
        return ActPolicyDecision::Block(BridgeError::new(
            BridgeErrorCode::ProdBlocked,
            "MCP actions on Production hosts are blocked in Settings.",
        ));
    }

    let firewall_reason = inspect_act_command(target.command.as_deref(), custom_rules);
    let is_delete = target.tool == ActToolKind::SftpDelete;
    let is_dangerous = target.is_prod || firewall_reason.is_some() || is_delete;

    let covered_by_grant = match target.tool {
        ActToolKind::OpenSession => {
            grants.covers(GrantScope::OpenSession, None, target.bookmark_id.as_deref())
        }
        ActToolKind::SshExec => grants.covers(
            GrantScope::SshExec,
            target.pane_id,
            target.bookmark_id.as_deref(),
        ),
        // `send_to_pane` grants are strictly scoped to `GrantScope::SendToPane` + `Pane(pane_id)`.
        ActToolKind::SendToPane => grants.covers(GrantScope::SendToPane, target.pane_id, None),
        ActToolKind::SftpWriteFile => grants.covers(
            GrantScope::SftpWrite,
            target.pane_id,
            target.bookmark_id.as_deref(),
        ),
        ActToolKind::SftpDelete => false,
    };

    if !is_dangerous && covered_by_grant {
        return ActPolicyDecision::AutoAllowByGrant {
            grant_key: target.grant_key.clone(),
        };
    }

    ActPolicyDecision::Prompt {
        danger: is_dangerous,
        quiet_period: true,
        allow_session_grant: !is_dangerous,
        firewall_reason,
    }
}

/// Parameters captured when an approval prompt was opened, verified at click time against live
/// state to eliminate TOCTOU races.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalSnapshot {
    pub was_prod: bool,
    pub was_dangerous: bool,
}

/// Result of [`recheck_approval_preflight`] when the user clicks Approve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedExecution {
    /// Whether a non-PROD session grant may actually be recorded.
    pub install_session_grant: bool,
}

/// Re-run the full security preflight at the exact moment the user clicks Approve.
///
/// Refuses execution if:
/// * The request was cancelled (client disconnected or Kill Switch fired).
/// * NekoTerm is quitting or `ui.mcp_bridge_mode` dropped from `Act`.
/// * The target became Private, entered Observe mode (on any matching pane/connection), or
///   `ui.mcp_bridge_block_prod_act` was enabled on a PROD target.
/// * A target that was non-PROD when the dialog opened was re-tagged `PROD` meanwhile (so the user
///   did not see the PROD warning / `DANGER_GRACE`), or a new Prod Shield custom rule now matches
///   a command that previously appeared non-dangerous.
#[allow(clippy::too_many_arguments)]
pub fn recheck_approval_preflight(
    mode: BridgeMode,
    quitting: bool,
    block_prod_act: bool,
    cancelled: bool,
    target: &ActTargetInfo,
    custom_rules: &[String],
    snapshot: ApprovalSnapshot,
    wants_session_grant: bool,
) -> Result<ApprovedExecution, BridgeError> {
    if cancelled {
        return Err(BridgeError::new(
            BridgeErrorCode::Revoked,
            "Request was cancelled before execution.",
        ));
    }
    if quitting {
        return Err(BridgeError::new(
            BridgeErrorCode::NotConnected,
            "NekoTerm is quitting.",
        ));
    }
    if mode == BridgeMode::Off {
        return Err(BridgeError::new(
            BridgeErrorCode::BridgeDisabled,
            "Live MCP bridge is disabled in Settings.",
        ));
    }
    if mode != BridgeMode::Act {
        return Err(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "Read + Act mode is disabled in Settings.",
        ));
    }
    if target.is_private {
        return Err(BridgeError::new(
            BridgeErrorCode::PaneNotFound,
            "Pane not found.",
        ));
    }
    if target.is_observe {
        return Err(BridgeError::new(
            BridgeErrorCode::ObserveMode,
            "Target session is in Observe mode (read-only).",
        ));
    }
    if target.is_prod && block_prod_act {
        return Err(BridgeError::new(
            BridgeErrorCode::ProdBlocked,
            "MCP actions on Production hosts are blocked in Settings.",
        ));
    }
    if !snapshot.was_prod && target.is_prod {
        return Err(BridgeError::new(
            BridgeErrorCode::ProdBlocked,
            "Target changed to Production while approval was pending; request refused.",
        ));
    }
    let firewall_reason = inspect_act_command(target.command.as_deref(), custom_rules);
    let is_delete = target.tool == ActToolKind::SftpDelete;
    let now_dangerous = target.is_prod || firewall_reason.is_some() || is_delete;
    if !snapshot.was_dangerous && now_dangerous {
        return Err(BridgeError::new(
            BridgeErrorCode::ProdBlocked,
            "Command matched Prod Shield rules while approval was pending; request refused.",
        ));
    }
    Ok(ApprovedExecution {
        install_session_grant: wants_session_grant && !now_dangerous,
    })
}

/// Verify that the live terminal `session_token` (for `send_to_pane`) and/or live SSH
/// `SshConnection::id()` (for `ssh_exec`, `sftp_write_file`, `sftp_delete`) still match the
/// pinned values captured when the approval prompt opened (TOCTOU guard against shell restart or
/// SSH reconnect while the modal was open).
pub fn verify_pinned_session(
    expected_session_token: Option<u64>,
    live_session_token: Option<u64>,
    expected_conn_id: Option<u64>,
    live_conn_id: Option<u64>,
) -> Result<(), BridgeError> {
    if let Some(exp) = expected_session_token
        && live_session_token != Some(exp)
    {
        return Err(BridgeError::new(
            BridgeErrorCode::NotConnected,
            "Target terminal session restarted while approval was pending; request refused.",
        ));
    }
    if let Some(exp) = expected_conn_id
        && live_conn_id != Some(exp)
    {
        return Err(BridgeError::new(
            BridgeErrorCode::NotConnected,
            "Target SSH connection changed while approval was pending; request refused.",
        ));
    }
    Ok(())
}

/// Fail-safe Production merge across multiple matching panes/windows or tmux child+gateway:
/// if either side classifies as Production, the merged result is Production and prefers the
/// Production label name.
pub fn merge_env_prod(
    a_prod: bool,
    a_label: Option<String>,
    b_prod: bool,
    b_label: Option<String>,
) -> (bool, Option<String>) {
    match (a_prod, b_prod) {
        (true, _) => (
            true,
            a_label.or(b_label).or_else(|| Some("Production".into())),
        ),
        (false, true) => (
            true,
            b_label.or(a_label).or_else(|| Some("Production".into())),
        ),
        (false, false) => (false, a_label.or(b_label)),
    }
}

/// One pending approval item held inside [`ApprovalQueue`].
pub struct QueuedApproval<P> {
    pub id: u64,
    pub enqueued_at: Instant,
    pub shown_at: Option<Instant>,
    /// Set synchronously when the user clicks Confirm/Alt right before `CloseDialog` runs
    /// `remove_modal`, so `handle_modal_closed` does not decline the approval before the deferred
    /// execution callback runs (and `pump_pending_approval` does not re-open a duplicate modal).
    pub accepted: bool,
    pub cancel: Arc<AtomicBool>,
    pub payload: P,
}

/// Outcome of one [`ApprovalQueue::tick`] sweep.
pub struct QueueTickResult<P> {
    /// Items that exceeded [`APPROVAL_TIMEOUT`] and must be answered with `ApprovalTimedOut`.
    pub timed_out: Vec<QueuedApproval<P>>,
    /// Items whose client disconnected / cancelled and must be dropped/answered with `Revoked`.
    pub cancelled: Vec<QueuedApproval<P>>,
    /// If the currently displayed active approval was dropped (timed out or cancelled), its ID so
    /// the UI can close its modal.
    pub dropped_active_id: Option<u64>,
    /// If a waiting item was promoted to active, its ID so the UI can show its modal.
    pub newly_active_id: Option<u64>,
}

/// Bounded FIFO approval queue (`MAX_APPROVAL_QUEUE = 8`, `APPROVAL_TIMEOUT = 60 s`), one active
/// prompt at a time.
pub struct ApprovalQueue<P> {
    next_id: u64,
    active: Option<QueuedApproval<P>>,
    waiting: VecDeque<QueuedApproval<P>>,
}

impl<P> Default for ApprovalQueue<P> {
    fn default() -> Self {
        Self {
            next_id: 1,
            active: None,
            waiting: VecDeque::new(),
        }
    }
}

impl<P> ApprovalQueue<P> {
    pub fn total_len(&self) -> usize {
        self.waiting.len() + usize::from(self.active.is_some())
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_none() && self.waiting.is_empty()
    }

    pub fn active(&self) -> Option<&QueuedApproval<P>> {
        self.active.as_ref()
    }

    /// True if there is an active approval whose modal has NOT yet been accepted by the user.
    pub fn needs_modal(&self) -> bool {
        self.active.as_ref().is_some_and(|a| !a.accepted)
    }

    #[cfg(test)]
    pub fn active_id(&self) -> Option<u64> {
        self.active.as_ref().map(|a| a.id)
    }

    /// Enqueue a new approval request. Returns `Ok((id, became_active))` or
    /// `Err(Box<(QueueFull, payload)>)`.
    pub fn enqueue(
        &mut self,
        now: Instant,
        cancel: Arc<AtomicBool>,
        payload: P,
    ) -> Result<(u64, bool), Box<(BridgeError, P)>> {
        if cancel.load(Ordering::Acquire) {
            return Err(Box::new((
                BridgeError::new(BridgeErrorCode::Revoked, "Request was cancelled."),
                payload,
            )));
        }
        if self.total_len() >= MAX_APPROVAL_QUEUE {
            return Err(Box::new((
                BridgeError::new(
                    BridgeErrorCode::QueueFull,
                    "Too many pending MCP approval prompts (maximum 8). Wait for existing prompts to finish.",
                ),
                payload,
            )));
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        if self.active.is_none() {
            self.active = Some(QueuedApproval {
                id,
                enqueued_at: now,
                shown_at: Some(now),
                accepted: false,
                cancel,
                payload,
            });
            Ok((id, true))
        } else {
            self.waiting.push_back(QueuedApproval {
                id,
                enqueued_at: now,
                shown_at: None,
                accepted: false,
                cancel,
                payload,
            });
            Ok((id, false))
        }
    }

    /// Sweep expired (`>= APPROVAL_TIMEOUT`) and cancelled items, promoting the next live FIFO
    /// waiting item if no active prompt remains.
    pub fn tick(&mut self, now: Instant) -> QueueTickResult<P> {
        let mut timed_out = Vec::new();
        let mut cancelled = Vec::new();
        let mut dropped_active_id = None;

        if let Some(active) = self.active.as_ref() {
            let is_cancelled = active.cancel.load(Ordering::Acquire);
            let ref_time = active.shown_at.unwrap_or(active.enqueued_at);
            let is_expired = now.saturating_duration_since(ref_time) >= APPROVAL_TIMEOUT;
            if (is_cancelled || is_expired)
                && let Some(item) = self.active.take()
            {
                dropped_active_id = Some(item.id);
                if is_cancelled {
                    cancelled.push(item);
                } else {
                    timed_out.push(item);
                }
            }
        }

        let mut kept = VecDeque::with_capacity(self.waiting.len());
        while let Some(item) = self.waiting.pop_front() {
            if item.cancel.load(Ordering::Acquire) {
                cancelled.push(item);
            } else if now.saturating_duration_since(item.enqueued_at) >= APPROVAL_TIMEOUT {
                timed_out.push(item);
            } else {
                kept.push_back(item);
            }
        }
        self.waiting = kept;

        let mut newly_active_id = None;
        if self.active.is_none()
            && let Some(mut next) = self.waiting.pop_front()
        {
            next.shown_at = Some(now);
            newly_active_id = Some(next.id);
            self.active = Some(next);
        }

        QueueTickResult {
            timed_out,
            cancelled,
            dropped_active_id,
            newly_active_id,
        }
    }

    /// Handle the approval modal closing in `Root::remove_modal` or `begin_window_shutdown`.
    ///
    /// * When `accepted == true` (the user clicked Confirm or Alt right before `CloseDialog`),
    ///   marks the active item as accepted and returns `None` so the deferred approval callback
    ///   (`resolve_approval_approved`) still finds it via [`Self::take_active`] and
    ///   [`Self::needs_modal`] returns `false` (preventing duplicate modal re-open).
    /// * When `accepted == false` (Cancel, Escape, backdrop click, or window close), removes the
    ///   active item immediately and promotes the next live waiting item.
    pub fn handle_modal_closed(
        &mut self,
        id: u64,
        accepted: bool,
        now: Instant,
    ) -> Option<(QueuedApproval<P>, QueueTickResult<P>)> {
        if accepted {
            if let Some(active) = self.active.as_mut()
                && active.id == id
            {
                active.accepted = true;
            }
            return None;
        }
        self.take_active(id, now)
    }

    /// Take the currently active item matching `id` (after user clicked Approve or Cancel) and
    /// promote the next live waiting item if one exists.
    ///
    /// Also returns any stale cancelled/expired waiting items skipped while promoting.
    pub fn take_active(
        &mut self,
        id: u64,
        now: Instant,
    ) -> Option<(QueuedApproval<P>, QueueTickResult<P>)> {
        if self.active.as_ref().is_none_or(|a| a.id != id) {
            return None;
        }
        let taken = self.active.take()?;
        let promoted = self.tick(now);
        Some((taken, promoted))
    }

    /// Revoke active and waiting items matching `pred` (e.g., when a per-tool opt-in checkbox like
    /// `send_to_pane` or `sftp_write` is disabled in Settings), tripping their cancel flags and
    /// promoting the next unaffected waiting item.
    pub fn revoke_where(
        &mut self,
        mut pred: impl FnMut(&P) -> bool,
        now: Instant,
    ) -> QueueTickResult<P> {
        let mut cancelled = Vec::new();
        let mut dropped_active_id = None;

        if self.active.as_ref().is_some_and(|a| pred(&a.payload))
            && let Some(item) = self.active.take()
        {
            item.cancel.store(true, Ordering::SeqCst);
            dropped_active_id = Some(item.id);
            cancelled.push(item);
        }

        let mut kept = VecDeque::with_capacity(self.waiting.len());
        while let Some(item) = self.waiting.pop_front() {
            if pred(&item.payload) {
                item.cancel.store(true, Ordering::SeqCst);
                cancelled.push(item);
            } else {
                kept.push_back(item);
            }
        }
        self.waiting = kept;

        let mut promoted = self.tick(now);
        promoted.cancelled.extend(cancelled);
        if dropped_active_id.is_some() {
            promoted.dropped_active_id = dropped_active_id;
        }
        promoted
    }

    /// Drain active and all waiting items (Kill Switch, mode drop from `Act`, or quit).
    pub fn drain_all(&mut self) -> Vec<QueuedApproval<P>> {
        let mut out = Vec::with_capacity(self.total_len());
        if let Some(a) = self.active.take() {
            a.cancel.store(true, Ordering::SeqCst);
            out.push(a);
        }
        while let Some(w) = self.waiting.pop_front() {
            w.cancel.store(true, Ordering::SeqCst);
            out.push(w);
        }
        out
    }
}

/// Sanitized decision recorded in the bounded MCP bridge audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditDecision {
    Allowed,
    Approved,
    Granted,
    Denied,
    Blocked,
    TimedOut,
    Revoked,
    Error,
}

impl AuditDecision {
    pub fn label(self) -> &'static str {
        match self {
            Self::Allowed => "Allowed",
            Self::Approved => "Approved",
            Self::Granted => "Granted",
            Self::Denied => "Denied",
            Self::Blocked => "Blocked",
            Self::TimedOut => "Timed out",
            Self::Revoked => "Stopped",
            Self::Error => "Error",
        }
    }
}

/// Maximum number of bytes retained per sanitized JSON trace in [`AuditEntry`].
pub const MAX_AUDIT_TRACE_BYTES: usize = 4096;
/// Maximum byte length of any single JSON string leaf inside a sanitized audit trace.
const MAX_AUDIT_LEAF_STRING_BYTES: usize = 1024;
/// Maximum recursion depth when walking a JSON value for audit sanitization.
const MAX_AUDIT_JSON_DEPTH: usize = 16;

pub(crate) fn is_sensitive_json_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "api_key",
        "apikey",
        "api-key",
        "authorization",
        "cookie",
        "private_key",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn sanitize_json_value(val: &serde_json::Value, depth: usize) -> serde_json::Value {
    if depth >= MAX_AUDIT_JSON_DEPTH {
        return serde_json::Value::String("[truncated depth]".into());
    }
    match val {
        serde_json::Value::String(s) => {
            let clean = nekoterm_core::mcp::strip_ansi_and_sanitize(s);
            let scrubbed = nekoterm_core::ai::scrub_secrets(&clean, None);
            let (capped, cut) =
                nekoterm_core::mcp::cap_utf8_head(&scrubbed, MAX_AUDIT_LEAF_STRING_BYTES);
            let out = if cut {
                format!("{capped}… [truncated]")
            } else {
                capped.to_string()
            };
            serde_json::Value::String(out)
        }
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .take(64)
                .map(|v| sanitize_json_value(v, depth + 1))
                .collect(),
        ),
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map.iter().take(128) {
                let clean_k = clean_audit_text(k, 128);
                if is_sensitive_json_key(&clean_k) {
                    out.insert(clean_k, serde_json::Value::String("[REDACTED]".into()));
                } else {
                    out.insert(clean_k, sanitize_json_value(v, depth + 1));
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Sanitize an arbitrary JSON payload for the MCP Bridge Trace Inspector:
/// redacts sensitive keys, strips ANSI/BiDi/control sequences, scrubs secrets in strings,
/// truncates oversized string leaves, pretty-prints, and hard-caps at `max_bytes` (default 4 KiB).
pub fn sanitize_audit_json(val: &serde_json::Value, max_bytes: usize) -> String {
    let clean_val = sanitize_json_value(val, 0);
    let pretty = serde_json::to_string_pretty(&clean_val).unwrap_or_else(|_| "{}".to_string());
    let (capped, cut) = nekoterm_core::mcp::cap_utf8_head(&pretty, max_bytes);
    if cut {
        format!("{capped}\n… [truncated]")
    } else {
        capped.to_string()
    }
}

/// One sanitized, secret-free entry in the MCP bridge activity log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub id: u64,
    pub timestamp_unix_secs: u64,
    pub tool: String,
    pub target_summary: String,
    pub decision: AuditDecision,
    pub duration_ms: u64,
    pub request_json: Option<String>,
    pub response_json: Option<String>,
}

/// Bounded ring buffer of recent MCP bridge tool calls (`MAX_AUDIT_ENTRIES = 100`).
#[derive(Debug, Default, Clone)]
pub struct AuditLog {
    next_id: u64,
    entries: VecDeque<AuditEntry>,
}

impl AuditLog {
    pub fn record(
        &mut self,
        tool: &str,
        target_summary: &str,
        decision: AuditDecision,
        duration_ms: u64,
    ) {
        self.record_at_with_trace(
            unix_now_secs(),
            tool,
            target_summary,
            decision,
            duration_ms,
            None,
            None,
        );
    }

    pub fn record_with_trace(
        &mut self,
        tool: &str,
        target_summary: &str,
        decision: AuditDecision,
        duration_ms: u64,
        request_json: Option<&serde_json::Value>,
        response_json: Option<&serde_json::Value>,
    ) {
        self.record_at_with_trace(
            unix_now_secs(),
            tool,
            target_summary,
            decision,
            duration_ms,
            request_json,
            response_json,
        );
    }

    #[cfg(test)]
    pub fn record_at(
        &mut self,
        timestamp_unix_secs: u64,
        tool: &str,
        target_summary: &str,
        decision: AuditDecision,
        duration_ms: u64,
    ) {
        self.record_at_with_trace(
            timestamp_unix_secs,
            tool,
            target_summary,
            decision,
            duration_ms,
            None,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_at_with_trace(
        &mut self,
        timestamp_unix_secs: u64,
        tool: &str,
        target_summary: &str,
        decision: AuditDecision,
        duration_ms: u64,
        request_json: Option<&serde_json::Value>,
        response_json: Option<&serde_json::Value>,
    ) {
        self.next_id = self.next_id.saturating_add(1);
        if self.entries.len() >= MAX_AUDIT_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(AuditEntry {
            id: self.next_id,
            timestamp_unix_secs,
            tool: clean_audit_text(tool, 48),
            target_summary: clean_audit_text(target_summary, 140),
            decision,
            duration_ms,
            request_json: request_json.map(|v| sanitize_audit_json(v, MAX_AUDIT_TRACE_BYTES)),
            response_json: response_json.map(|v| sanitize_audit_json(v, MAX_AUDIT_TRACE_BYTES)),
        });
    }

    /// Recent entries, newest first.
    pub fn recent(&self) -> Vec<AuditEntry> {
        self.entries.iter().rev().cloned().collect()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_target() -> ActTargetInfo {
        ActTargetInfo {
            tool: ActToolKind::SshExec,
            target_summary: "ops@staging-01".into(),
            grant_key: SessionGrantKey::bookmark(GrantScope::SshExec, "bm-stg"),
            pane_id: Some(10),
            bookmark_id: Some("bm-stg".into()),
            is_private: false,
            is_observe: false,
            is_prod: false,
            env_label: Some("Staging".into()),
            command: Some("uptime".into()),
        }
    }

    /// Invariant 1: TOCTOU re-check at approval click refuses if state hardened while dialog open.
    #[test]
    fn toctou_recheck_refuses_prod_upgrade_observe_mode_drop_private_or_cancel() {
        let base = sample_target();
        let snap = ApprovalSnapshot {
            was_prod: false,
            was_dangerous: false,
        };

        // Unchanged state succeeds and allows session grant.
        let ok = recheck_approval_preflight(
            BridgeMode::Act,
            false,
            false,
            false,
            &base,
            &[],
            snap,
            true,
        )
        .expect("unchanged target approved");
        assert!(ok.install_session_grant);

        // Bookmark turned PROD while dialog was open -> refused even if block_prod_act is false!
        let mut turned_prod = base.clone();
        turned_prod.is_prod = true;
        let err = recheck_approval_preflight(
            BridgeMode::Act,
            false,
            false,
            false,
            &turned_prod,
            &[],
            snap,
            true,
        )
        .unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::ProdBlocked);

        // Observe turned on while dialog was open -> refused.
        let mut turned_obs = base.clone();
        turned_obs.is_observe = true;
        let err = recheck_approval_preflight(
            BridgeMode::Act,
            false,
            false,
            false,
            &turned_obs,
            &[],
            snap,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::ObserveMode);

        // Mode dropped from Act to Read -> refused.
        let err = recheck_approval_preflight(
            BridgeMode::Read,
            false,
            false,
            false,
            &base,
            &[],
            snap,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::CapabilityDisabled);

        // Mode dropped to Off -> refused.
        let err = recheck_approval_preflight(
            BridgeMode::Off,
            false,
            false,
            false,
            &base,
            &[],
            snap,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::BridgeDisabled);

        // Client disconnected / cancelled while dialog open -> refused.
        let err = recheck_approval_preflight(
            BridgeMode::Act,
            false,
            false,
            true,
            &base,
            &[],
            snap,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::Revoked);

        // Private -> PaneNotFound.
        let mut turned_priv = base.clone();
        turned_priv.is_private = true;
        let err = recheck_approval_preflight(
            BridgeMode::Act,
            false,
            false,
            false,
            &turned_priv,
            &[],
            snap,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::PaneNotFound);

        // Custom Prod Shield rule added while dialog was open -> refused.
        let err = recheck_approval_preflight(
            BridgeMode::Act,
            false,
            false,
            false,
            &base,
            &["uptime".into()],
            snap,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::ProdBlocked);

        // Already-PROD dialog with block_prod_act toggled on meanwhile -> refused.
        let prod_snap = ApprovalSnapshot {
            was_prod: true,
            was_dangerous: true,
        };
        let err = recheck_approval_preflight(
            BridgeMode::Act,
            false,
            true,
            false,
            &turned_prod,
            &[],
            prod_snap,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::ProdBlocked);

        // Already-PROD dialog without block_prod_act approves execution but NEVER installs grant.
        let ok_prod = recheck_approval_preflight(
            BridgeMode::Act,
            false,
            false,
            false,
            &turned_prod,
            &[],
            prod_snap,
            true,
        )
        .expect("explicitly confirmed PROD allowed");
        assert!(!ok_prod.install_session_grant);
    }

    /// Invariant 2: Observe bypass via `bookmark_id` or shared SSH connection is blocked.
    #[test]
    fn observe_bypass_via_bookmark_id_or_shared_connection_is_blocked() {
        let open_panes = vec![
            OpenPaneObserveInfo {
                pane_id: 1,
                bookmark_id: Some("bm-web".into()),
                ssh_conn_id: Some(500),
                observe_mode: false,
            },
            OpenPaneObserveInfo {
                pane_id: 2,
                bookmark_id: Some("bm-web".into()),
                ssh_conn_id: Some(500),
                observe_mode: true,
            },
            OpenPaneObserveInfo {
                pane_id: 3,
                bookmark_id: Some("bm-other".into()),
                ssh_conn_id: Some(600),
                observe_mode: false,
            },
        ];

        // Calling by bookmark_id alone sees pane #2 is in Observe mode -> blocked!
        assert!(any_matching_pane_observe(
            None,
            Some("bm-web"),
            None,
            &open_panes
        ));
        // Calling by pane #1 (non-Observe itself) sharing bm-web / conn 500 with pane #2 -> blocked!
        assert!(any_matching_pane_observe(
            Some(1),
            Some("bm-web"),
            Some(500),
            &open_panes
        ));
        // Calling by a separate non-Observe pane sharing the pooled conn 500 -> blocked!
        assert!(any_matching_pane_observe(
            Some(99),
            None,
            Some(500),
            &open_panes
        ));
        // Unrelated bookmark/pane is NOT blocked.
        assert!(!any_matching_pane_observe(
            Some(3),
            Some("bm-other"),
            Some(600),
            &open_panes
        ));

        let mut target = sample_target();
        target.is_observe = any_matching_pane_observe(None, Some("bm-web"), None, &open_panes);
        let dec = evaluate_act_policy(
            BridgeMode::Act,
            false,
            false,
            &target,
            &[],
            &GrantStore::default(),
        );
        assert!(matches!(
            dec,
            ActPolicyDecision::Block(ref e) if e.code == BridgeErrorCode::ObserveMode
        ));
    }

    /// Invariant 3: Session grant auto-invalidation across every trigger.
    #[test]
    fn session_grants_invalidate_on_remove_close_prod_observe_vault_lock_and_kill_switch() {
        let mut grants = GrantStore::default();
        let bm_key = SessionGrantKey::bookmark(GrantScope::SshExec, "bm-1");
        let pane_key = SessionGrantKey::pane(GrantScope::SendToPane, 42);
        grants.grant(bm_key.clone(), "staging-01".into(), 100);
        grants.grant(pane_key.clone(), "quick-host".into(), 101);
        assert!(grants.covers(GrantScope::SshExec, None, Some("bm-1")));
        assert!(grants.covers(GrantScope::SendToPane, Some(42), None));

        // 1. Explicit Remove.
        assert!(grants.remove(&pane_key));
        assert!(!grants.covers(GrantScope::SendToPane, Some(42), None));

        // 2. Pane close / Observe toggle invalidates both pane and its bookmark grant.
        grants.grant(pane_key.clone(), "quick-host".into(), 102);
        assert!(grants.invalidate_pane(42, Some("bm-1")));
        assert!(grants.is_empty());

        // 3. Env label turning PROD invalidates matching grant only.
        grants.grant(bm_key.clone(), "staging-01".into(), 103);
        grants.grant(
            SessionGrantKey::bookmark(GrantScope::SshExec, "bm-dev"),
            "dev-01".into(),
            104,
        );
        assert!(grants.invalidate_if_prod(|bm| bm == "bm-1", |_| false));
        assert!(!grants.covers(GrantScope::SshExec, None, Some("bm-1")));
        assert!(grants.covers(GrantScope::SshExec, None, Some("bm-dev")));

        // 4. Vault lock / mode drop / Kill Switch clears all grants.
        assert_eq!(grants.clear(), 1);
        assert!(grants.is_empty());
    }

    /// Invariant 4 & 6: FIFO approval queue caps at 8 (`QueueFull` on 9th), enforces 60 s timeout
    /// (`ApprovalTimedOut`), and drops cancelled items promptly while promoting FIFO order.
    #[test]
    fn approval_queue_caps_at_8_enforces_60s_timeout_and_drops_cancelled_items() {
        let mut q: ApprovalQueue<&'static str> = ApprovalQueue::default();
        let t0 = Instant::now();
        let mut cancels = Vec::new();

        for i in 0..MAX_APPROVAL_QUEUE {
            let c = Arc::new(AtomicBool::new(false));
            cancels.push(c.clone());
            let (id, active) = q.enqueue(t0, c, "req").expect("within cap");
            assert_eq!(id, (i + 1) as u64);
            assert_eq!(active, i == 0, "only first item is active");
        }
        assert_eq!(q.total_len(), MAX_APPROVAL_QUEUE);

        // 9th returns QueueFull.
        let (err, _) = *q
            .enqueue(t0, Arc::new(AtomicBool::new(false)), "ninth")
            .unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::QueueFull);

        // Cancel active (#1) and waiting (#2): tick drops both and promotes #3 to active.
        cancels[0].store(true, Ordering::SeqCst);
        cancels[1].store(true, Ordering::SeqCst);
        let tick1 = q.tick(t0 + Duration::from_secs(5));
        assert_eq!(tick1.dropped_active_id, Some(1));
        assert_eq!(tick1.cancelled.len(), 2);
        assert!(tick1.timed_out.is_empty());
        assert_eq!(tick1.newly_active_id, Some(3));
        assert_eq!(q.active_id(), Some(3));

        // 60 s after enqueue: #4..#8 (enqueued at t0) time out; #3 was shown at t0+5s so at
        // t0+60s it has only been shown 55 s and stays active, while waiting #4..#8 expire!
        let tick2 = q.tick(t0 + APPROVAL_TIMEOUT);
        assert_eq!(tick2.dropped_active_id, None);
        assert_eq!(tick2.timed_out.len(), 5);
        assert_eq!(q.active_id(), Some(3));
        assert_eq!(q.total_len(), 1);

        // 60 s after #3 was shown (t0 + 65 s): #3 times out too.
        let tick3 = q.tick(t0 + Duration::from_secs(5) + APPROVAL_TIMEOUT);
        assert_eq!(tick3.dropped_active_id, Some(3));
        assert_eq!(tick3.timed_out.len(), 1);
        assert!(q.is_empty());
    }

    /// Invariant 5: drain_all (Kill Switch) trips every cancel flag and drains active + waiting.
    #[test]
    fn approval_queue_drain_all_revokes_and_trips_cancel_flags() {
        let mut q: ApprovalQueue<u32> = ApprovalQueue::default();
        let t0 = Instant::now();
        let c1 = Arc::new(AtomicBool::new(false));
        let c2 = Arc::new(AtomicBool::new(false));
        let _ = q.enqueue(t0, c1.clone(), 1).unwrap();
        let _ = q.enqueue(t0, c2.clone(), 2).unwrap();

        let drained = q.drain_all();
        assert_eq!(drained.len(), 2);
        assert!(q.is_empty());
        assert!(c1.load(Ordering::Acquire));
        assert!(c2.load(Ordering::Acquire));
    }

    /// Invariant 7: PROD and Prod Shield firewall matches never use session grants and require
    /// DANGER_GRACE (`danger: true`), or `ProdBlocked` when `ui.mcp_bridge_block_prod_act` is on.
    #[test]
    fn prod_and_firewall_matches_never_auto_allow_and_honor_block_prod_act() {
        let mut grants = GrantStore::default();
        grants.grant(
            SessionGrantKey::bookmark(GrantScope::SshExec, "bm-stg"),
            "stg".into(),
            1,
        );

        // Non-PROD safe command uses session grant.
        let safe = sample_target();
        assert_eq!(
            evaluate_act_policy(BridgeMode::Act, false, false, &safe, &[], &grants),
            ActPolicyDecision::AutoAllowByGrant {
                grant_key: SessionGrantKey::bookmark(GrantScope::SshExec, "bm-stg"),
            }
        );

        // Non-PROD destructive command (built-in firewall hit) NEVER uses session grant!
        let mut destructive = sample_target();
        destructive.command = Some("rm -rf /".into());
        match evaluate_act_policy(BridgeMode::Act, false, false, &destructive, &[], &grants) {
            ActPolicyDecision::Prompt {
                danger,
                quiet_period,
                allow_session_grant,
                firewall_reason,
            } => {
                assert!(danger);
                assert!(quiet_period);
                assert!(!allow_session_grant);
                assert!(firewall_reason.is_some());
            }
            other => panic!("expected dangerous prompt, got {other:?}"),
        }

        // Non-PROD command matching a user custom Prod Shield rule NEVER uses session grant!
        let mut custom_hit = sample_target();
        custom_hit.command = Some("deploy-prod-db --force".into());
        match evaluate_act_policy(
            BridgeMode::Act,
            false,
            false,
            &custom_hit,
            &["deploy-prod-db".into()],
            &grants,
        ) {
            ActPolicyDecision::Prompt {
                danger,
                quiet_period,
                allow_session_grant,
                firewall_reason,
            } => {
                assert!(danger);
                assert!(quiet_period);
                assert!(!allow_session_grant);
                assert!(firewall_reason.is_some());
            }
            other => panic!("expected custom rule dangerous prompt, got {other:?}"),
        }

        // PROD safe command NEVER uses session grant, requires danger + quiet_period.
        let mut prod = sample_target();
        prod.is_prod = true;
        match evaluate_act_policy(BridgeMode::Act, false, false, &prod, &[], &grants) {
            ActPolicyDecision::Prompt {
                danger,
                quiet_period,
                allow_session_grant,
                ..
            } => {
                assert!(danger);
                assert!(quiet_period);
                assert!(!allow_session_grant);
            }
            other => panic!("expected dangerous PROD prompt, got {other:?}"),
        }

        // PROD with block_prod_act = true -> hard ProdBlocked (never prompts).
        match evaluate_act_policy(BridgeMode::Act, false, true, &prod, &[], &grants) {
            ActPolicyDecision::Block(err) => assert_eq!(err.code, BridgeErrorCode::ProdBlocked),
            other => panic!("expected ProdBlocked, got {other:?}"),
        }
    }

    #[test]
    fn audit_log_is_bounded_newest_first_and_sanitizes_control_sequences() {
        let mut log = AuditLog::default();
        for i in 0..(MAX_AUDIT_ENTRIES + 15) {
            log.record_at(
                i as u64,
                "ssh_exec",
                &format!("host-\x1b[31m{i}\x1b[0m\u{202E}"),
                AuditDecision::Approved,
                10,
            );
        }
        assert_eq!(log.len(), MAX_AUDIT_ENTRIES);
        let recent = log.recent();
        assert_eq!(recent.len(), MAX_AUDIT_ENTRIES);
        assert_eq!(
            recent[0].target_summary,
            format!("host-{}", MAX_AUDIT_ENTRIES + 14)
        );
        assert!(!recent[0].target_summary.contains('\x1b'));
        assert!(!recent[0].target_summary.contains('\u{202E}'));
    }

    #[test]
    fn approval_modal_close_distinguishes_confirm_or_alt_from_cancel_or_window_close() {
        let now = Instant::now();
        let mut q: ApprovalQueue<&'static str> = ApprovalQueue::default();
        let (id1, active1) = q
            .enqueue(now, Arc::new(AtomicBool::new(false)), "first")
            .expect("enq 1");
        let (id2, active2) = q
            .enqueue(now, Arc::new(AtomicBool::new(false)), "second")
            .expect("enq 2");
        assert!(active1);
        assert!(!active2);
        assert!(q.needs_modal());

        // Regression for H1: Confirm / Alt closes the modal BEFORE the deferred `then` callback
        // runs. `handle_modal_closed(id1, true, ...)` must NOT decline or drop item 1, and must
        // clear `needs_modal()` so `pump_pending_approval` does not re-open a duplicate modal.
        assert!(q.handle_modal_closed(id1, true, now).is_none());
        assert_eq!(q.active_id(), Some(id1));
        assert!(
            !q.needs_modal(),
            "accepted active item must not trigger modal re-open before deferred callback"
        );

        // Deferred `resolve_approval_approved` now runs `take_active(id1)` and succeeds, promoting id2.
        let (taken1, promoted) = q
            .take_active(id1, now)
            .expect("deferred callback must find accepted item");
        assert_eq!(taken1.payload, "first");
        assert_eq!(promoted.newly_active_id, Some(id2));
        assert_eq!(q.active_id(), Some(id2));
        assert!(
            q.needs_modal(),
            "promoted item 2 must need a modal to be opened"
        );

        // Cancel / Escape / window close passes `accepted = false`: declines item 2 immediately.
        let (taken2, promoted2) = q
            .handle_modal_closed(id2, false, now)
            .expect("cancel or window close must take item 2 immediately");
        assert_eq!(taken2.payload, "second");
        assert_eq!(promoted2.newly_active_id, None);
        assert!(q.is_empty());
    }

    #[test]
    fn deferred_modal_waiting_for_other_dialog_still_times_out_at_60s() {
        // Regression for M1 + H2: when all windows have another modal open, active stays queued
        // with `needs_modal() == true` and still expires cleanly at APPROVAL_TIMEOUT.
        let t0 = Instant::now();
        let mut q: ApprovalQueue<&'static str> = ApprovalQueue::default();
        let (id1, _) = q
            .enqueue(t0, Arc::new(AtomicBool::new(false)), "waiting-for-slot")
            .expect("enq 1");
        let (id2, _) = q
            .enqueue(
                t0 + Duration::from_secs(10),
                Arc::new(AtomicBool::new(false)),
                "second",
            )
            .expect("enq 2");
        assert!(q.needs_modal());
        let tick = q.tick(t0 + APPROVAL_TIMEOUT);
        assert_eq!(tick.dropped_active_id, Some(id1));
        assert_eq!(tick.timed_out.len(), 1);
        assert_eq!(tick.newly_active_id, Some(id2));
        assert!(q.needs_modal());
    }

    #[test]
    fn grant_store_invalidate_many_clears_tmux_gateway_children_and_shared_bookmarks() {
        let mut grants = GrantStore::default();
        grants.grant(
            SessionGrantKey::pane(GrantScope::SendToPane, 10),
            "gateway".into(),
            1,
        );
        grants.grant(
            SessionGrantKey::pane(GrantScope::SshExec, 11),
            "tmux-child-1".into(),
            2,
        );
        grants.grant(
            SessionGrantKey::pane(GrantScope::SftpWrite, 12),
            "tmux-child-2".into(),
            3,
        );
        grants.grant(
            SessionGrantKey::bookmark(GrantScope::SshExec, "bm-gw"),
            "gw".into(),
            4,
        );
        grants.grant(
            SessionGrantKey::pane(GrantScope::SendToPane, 99),
            "unrelated".into(),
            5,
        );
        grants.grant(
            SessionGrantKey::bookmark(GrantScope::OpenSession, "bm-other"),
            "other".into(),
            6,
        );

        assert!(grants.invalidate_many(&[10, 11, 12], &["bm-gw".into()]));
        assert!(!grants.covers(GrantScope::SendToPane, Some(10), None));
        assert!(!grants.covers(GrantScope::SshExec, Some(11), None));
        assert!(!grants.covers(GrantScope::SftpWrite, Some(12), None));
        assert!(!grants.covers(GrantScope::SshExec, None, Some("bm-gw")));
        assert!(grants.covers(GrantScope::SendToPane, Some(99), None));
        assert!(grants.covers(GrantScope::OpenSession, None, Some("bm-other")));
    }

    #[test]
    fn merge_env_prod_is_fail_safe_across_windows_and_tmux_gateway() {
        assert_eq!(
            merge_env_prod(
                false,
                Some("Staging".into()),
                true,
                Some("Production".into())
            ),
            (true, Some("Production".into()))
        );
        assert_eq!(
            merge_env_prod(true, None, false, Some("Dev".into())),
            (true, Some("Dev".into()))
        );
        assert_eq!(
            merge_env_prod(true, None, false, None),
            (true, Some("Production".into()))
        );
        assert_eq!(
            merge_env_prod(false, None, false, Some("Staging".into())),
            (false, Some("Staging".into()))
        );
    }

    #[test]
    fn observe_on_tmux_child_inheriting_gateway_conn_and_bookmark_blocks_gateway_and_sibling() {
        // Regression for M2: tmux child pane (pane 201) inherits its gateway's bookmark_id and
        // ssh_conn_id, so enabling Observe on the tmux child blocks ssh_exec targeting the gateway
        // (pane 200) or a sibling tmux pane (pane 202) or the bookmark itself.
        let open = vec![
            OpenPaneObserveInfo {
                pane_id: 200,
                bookmark_id: Some("bm-gw".into()),
                ssh_conn_id: Some(777),
                observe_mode: false,
            },
            OpenPaneObserveInfo {
                pane_id: 201,
                bookmark_id: Some("bm-gw".into()),
                ssh_conn_id: Some(777),
                observe_mode: true,
            },
            OpenPaneObserveInfo {
                pane_id: 202,
                bookmark_id: Some("bm-gw".into()),
                ssh_conn_id: Some(777),
                observe_mode: false,
            },
        ];
        assert!(any_matching_pane_observe(
            Some(200),
            Some("bm-gw"),
            Some(777),
            &open
        ));
        assert!(any_matching_pane_observe(Some(202), None, Some(777), &open));
        assert!(any_matching_pane_observe(None, Some("bm-gw"), None, &open));
    }

    #[test]
    fn send_to_pane_scopes_grants_to_pane_and_enforces_prod_shield() {
        let mut grants = GrantStore::default();
        // Bookmark or other-tool pane grants must NOT auto-allow send_to_pane.
        grants.grant(
            SessionGrantKey::bookmark(GrantScope::SshExec, "bm-stg"),
            "stg".into(),
            1,
        );
        grants.grant(
            SessionGrantKey::pane(GrantScope::SshExec, 10),
            "pane-10-exec".into(),
            1,
        );
        grants.grant(
            SessionGrantKey::pane(GrantScope::SftpWrite, 10),
            "pane-10-sftp".into(),
            1,
        );

        let mut target = sample_target();
        target.tool = ActToolKind::SendToPane;
        target.grant_key = SessionGrantKey::pane(GrantScope::SendToPane, 10);
        target.pane_id = Some(10);
        target.command = Some("echo hello".into());

        match evaluate_act_policy(BridgeMode::Act, false, false, &target, &[], &grants) {
            ActPolicyDecision::Prompt {
                danger,
                allow_session_grant,
                firewall_reason,
                ..
            } => {
                assert!(!danger);
                assert!(allow_session_grant);
                assert!(firewall_reason.is_none());
            }
            other => {
                panic!("other-tool grants must not auto-allow send_to_pane, got {other:?}")
            }
        }

        // An explicit SendToPane Pane(10) grant DOES auto-allow non-PROD, non-firewall send_to_pane.
        grants.grant(
            SessionGrantKey::pane(GrantScope::SendToPane, 10),
            "pane-10".into(),
            2,
        );
        assert_eq!(
            evaluate_act_policy(BridgeMode::Act, false, false, &target, &[], &grants),
            ActPolicyDecision::AutoAllowByGrant {
                grant_key: SessionGrantKey::pane(GrantScope::SendToPane, 10),
            }
        );

        // Destructive input matching Prod Shield NEVER uses the Pane grant!
        let mut bad = target.clone();
        bad.command = Some("rm -rf /".into());
        match evaluate_act_policy(BridgeMode::Act, false, false, &bad, &[], &grants) {
            ActPolicyDecision::Prompt {
                danger,
                allow_session_grant,
                firewall_reason,
                ..
            } => {
                assert!(danger);
                assert!(!allow_session_grant);
                assert!(firewall_reason.is_some());
            }
            other => panic!("expected dangerous prompt, got {other:?}"),
        }

        // PROD send_to_pane NEVER uses the Pane grant.
        let mut prod = target.clone();
        prod.is_prod = true;
        match evaluate_act_policy(BridgeMode::Act, false, false, &prod, &[], &grants) {
            ActPolicyDecision::Prompt {
                danger,
                allow_session_grant,
                ..
            } => {
                assert!(danger);
                assert!(!allow_session_grant);
            }
            other => panic!("expected dangerous PROD prompt, got {other:?}"),
        }
        assert!(matches!(
            evaluate_act_policy(BridgeMode::Act, false, true, &prod, &[], &grants),
            ActPolicyDecision::Block(ref e) if e.code == BridgeErrorCode::ProdBlocked
        ));
    }

    #[test]
    fn sftp_delete_always_requires_dangerous_per_call_confirmation_and_never_grants() {
        let mut grants = GrantStore::default();
        grants.grant(
            SessionGrantKey::bookmark(GrantScope::SftpWrite, "bm-stg"),
            "stg".into(),
            1,
        );
        grants.grant(
            SessionGrantKey::pane(GrantScope::SftpWrite, 10),
            "pane-10".into(),
            2,
        );

        let mut target = sample_target();
        target.tool = ActToolKind::SftpDelete;
        target.grant_key = SessionGrantKey::bookmark(GrantScope::SftpWrite, "bm-stg");
        target.command = None;

        // Even on non-PROD with active grants, sftp_delete is always dangerous & per-call.
        match evaluate_act_policy(BridgeMode::Act, false, false, &target, &[], &grants) {
            ActPolicyDecision::Prompt {
                danger,
                quiet_period,
                allow_session_grant,
                ..
            } => {
                assert!(danger);
                assert!(quiet_period);
                assert!(!allow_session_grant);
            }
            other => panic!("sftp_delete must never auto-allow, got {other:?}"),
        }

        let snap = ApprovalSnapshot {
            was_prod: false,
            was_dangerous: true,
        };
        let ok = recheck_approval_preflight(
            BridgeMode::Act,
            false,
            false,
            false,
            &target,
            &[],
            snap,
            true,
        )
        .expect("approved sftp_delete");
        assert!(
            !ok.install_session_grant,
            "sftp_delete must never install a session grant"
        );
    }

    /// Regression for High #1: session grants are strictly scoped by tool/capability so a grant
    /// for one tool never auto-allows another, and disabling a capability invalidates only that
    /// capability's grants.
    #[test]
    fn session_grants_are_isolated_across_tools_and_invalidate_per_scope() {
        let mut grants = GrantStore::default();
        // Quick-connect pane (bookmark_id: None) granted ssh_exec + sftp_write_file must NOT
        // auto-allow send_to_pane on that same pane_id.
        grants.grant(
            SessionGrantKey::pane(GrantScope::SshExec, 77),
            "quick-ssh".into(),
            1,
        );
        grants.grant(
            SessionGrantKey::pane(GrantScope::SftpWrite, 77),
            "quick-ssh".into(),
            2,
        );
        let send_quick = ActTargetInfo {
            tool: ActToolKind::SendToPane,
            target_summary: "quick-ssh".into(),
            grant_key: SessionGrantKey::pane(GrantScope::SendToPane, 77),
            pane_id: Some(77),
            bookmark_id: None,
            is_private: false,
            is_observe: false,
            is_prod: false,
            env_label: None,
            command: Some("ls".into()),
        };
        assert!(matches!(
            evaluate_act_policy(BridgeMode::Act, false, false, &send_quick, &[], &grants),
            ActPolicyDecision::Prompt {
                allow_session_grant: true,
                ..
            }
        ));

        // Granting send_to_pane on a bookmarked SSH pane must NOT auto-allow ssh_exec or
        // sftp_write_file, and granting open_session on a bookmark must NOT auto-allow ssh_exec
        // or sftp_write_file.
        let mut grants2 = GrantStore::default();
        grants2.grant(
            SessionGrantKey::pane(GrantScope::SendToPane, 10),
            "pane-10".into(),
            3,
        );
        grants2.grant(
            SessionGrantKey::bookmark(GrantScope::OpenSession, "bm-stg"),
            "bm-stg".into(),
            4,
        );
        let ssh_exec_bm = sample_target();
        assert!(matches!(
            evaluate_act_policy(BridgeMode::Act, false, false, &ssh_exec_bm, &[], &grants2),
            ActPolicyDecision::Prompt {
                allow_session_grant: true,
                ..
            }
        ));
        let mut sftp_write_bm = sample_target();
        sftp_write_bm.tool = ActToolKind::SftpWriteFile;
        sftp_write_bm.grant_key = SessionGrantKey::bookmark(GrantScope::SftpWrite, "bm-stg");
        sftp_write_bm.command = None;
        assert!(matches!(
            evaluate_act_policy(BridgeMode::Act, false, false, &sftp_write_bm, &[], &grants2),
            ActPolicyDecision::Prompt {
                allow_session_grant: true,
                ..
            }
        ));

        // Capability toggle invalidation clears only the matching tool scope.
        grants2.grant(
            SessionGrantKey::bookmark(GrantScope::SftpWrite, "bm-stg"),
            "bm-stg".into(),
            5,
        );
        assert!(grants2.invalidate_scope(GrantScope::SendToPane));
        assert!(!grants2.covers(GrantScope::SendToPane, Some(10), None));
        assert!(grants2.covers(GrantScope::OpenSession, None, Some("bm-stg")));
        assert!(grants2.covers(GrantScope::SftpWrite, None, Some("bm-stg")));

        assert!(grants2.invalidate_scope(GrantScope::SftpWrite));
        assert!(!grants2.covers(GrantScope::SftpWrite, None, Some("bm-stg")));
        assert!(grants2.covers(GrantScope::OpenSession, None, Some("bm-stg")));
    }

    /// Regression for High #2: CR-separated `send_to_pane` input normalizes to LF before Prod
    /// Shield inspection and preview rendering so dangerous commands cannot hide after `\r`.
    #[test]
    fn normalized_cr_send_to_pane_hits_prod_shield_and_previews_as_two_lines() {
        let normalized = nekoterm_core::mcp::normalize_mcp_pane_input("echo ok\rrm -rf /", false)
            .expect("CR normalizes to LF");
        assert_eq!(normalized, "echo ok\nrm -rf /");

        let mut target = sample_target();
        target.tool = ActToolKind::SendToPane;
        target.grant_key = SessionGrantKey::pane(GrantScope::SendToPane, 10);
        target.command = Some(normalized.clone());

        let mut grants = GrantStore::default();
        grants.grant(
            SessionGrantKey::pane(GrantScope::SendToPane, 10),
            "pane-10".into(),
            1,
        );

        match evaluate_act_policy(BridgeMode::Act, false, false, &target, &[], &grants) {
            ActPolicyDecision::Prompt {
                danger,
                allow_session_grant,
                firewall_reason,
                ..
            } => {
                assert!(danger);
                assert!(!allow_session_grant);
                assert!(firewall_reason.is_some());
            }
            other => panic!("expected Prod Shield prompt for CR-separated command, got {other:?}"),
        }

        let rows = crate::quick_review::detail_rows(&normalized, false);
        assert!(
            rows.iter().any(|r| r.text.contains("echo ok")),
            "preview must include first line: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.text.contains("rm -rf /")),
            "preview must include second line: {rows:?}"
        );
        let cmd_rows = rows
            .iter()
            .filter(|r| r.label.starts_with("Line ") || r.label == "Command")
            .count();
        assert_eq!(cmd_rows, 2, "preview must show 2 command lines: {rows:?}");
    }

    /// Regression for Medium #4: TOCTOU session pinning refuses execution if `session_token` or
    /// `SshConnection::id()` changes while the approval dialog is open.
    #[test]
    fn verify_pinned_session_refuses_restarted_shell_or_reconnected_ssh() {
        assert!(verify_pinned_session(Some(10), Some(10), None, None).is_ok());
        assert!(verify_pinned_session(None, None, Some(500), Some(500)).is_ok());
        assert!(verify_pinned_session(Some(10), Some(10), Some(500), Some(500)).is_ok());

        let token_err = verify_pinned_session(Some(10), Some(11), None, None).unwrap_err();
        assert_eq!(token_err.code, BridgeErrorCode::NotConnected);

        let missing_token = verify_pinned_session(Some(10), None, None, None).unwrap_err();
        assert_eq!(missing_token.code, BridgeErrorCode::NotConnected);

        let conn_err = verify_pinned_session(None, None, Some(500), Some(501)).unwrap_err();
        assert_eq!(conn_err.code, BridgeErrorCode::NotConnected);
    }

    #[test]
    fn approval_queue_revoke_where_drops_matching_active_and_waiting_and_promotes_next() {
        let mut q: ApprovalQueue<ActToolKind> = ApprovalQueue::default();
        let now = Instant::now();
        let c1 = Arc::new(AtomicBool::new(false));
        let c2 = Arc::new(AtomicBool::new(false));
        let c3 = Arc::new(AtomicBool::new(false));
        let (id1, _) = q.enqueue(now, c1.clone(), ActToolKind::SendToPane).unwrap();
        let (id2, _) = q.enqueue(now, c2.clone(), ActToolKind::SshExec).unwrap();
        let _ = q.enqueue(now, c3.clone(), ActToolKind::SendToPane).unwrap();

        let tick = q.revoke_where(|k| *k == ActToolKind::SendToPane, now);
        assert_eq!(tick.dropped_active_id, Some(id1));
        assert_eq!(tick.cancelled.len(), 2);
        assert_eq!(tick.newly_active_id, Some(id2));
        assert!(c1.load(Ordering::Acquire));
        assert!(!c2.load(Ordering::Acquire));
        assert!(c3.load(Ordering::Acquire));
        assert_eq!(q.active_id(), Some(id2));
        assert_eq!(q.total_len(), 1);
    }

    #[test]
    fn sanitize_audit_json_redacts_secrets_strips_ansi_and_caps_size() {
        let payload = serde_json::json!({
            "password": "secret-value",
            "api_key": "sk-1234567890abcdef123456",
            "nested": {
                "authorization": "Bearer eyJ1234567890",
                "output": "\u{1b}[31merr\u{1b}[0m \u{202e}spoof token=abc123456789",
            },
            "huge": "x".repeat(8192),
        });
        let sanitized = sanitize_audit_json(&payload, MAX_AUDIT_TRACE_BYTES);
        assert!(sanitized.len() <= MAX_AUDIT_TRACE_BYTES + 32);
        assert!(!sanitized.contains("secret-value"));
        assert!(!sanitized.contains("sk-1234567890abcdef123456"));
        assert!(!sanitized.contains("eyJ1234567890"));
        assert!(!sanitized.contains("abc123456789"));
        assert!(!sanitized.contains('\u{202e}'));
        assert!(!sanitized.contains('\x1b'));
        assert!(sanitized.contains("[REDACTED]"));

        // L3 regression test: large JSON objects are capped at 128 keys.
        let mut huge_obj = serde_json::Map::new();
        for i in 0..300 {
            huge_obj.insert(format!("k{i:03}"), serde_json::json!(i));
        }
        let capped_val = sanitize_json_value(&serde_json::Value::Object(huge_obj), 0);
        assert_eq!(capped_val.as_object().unwrap().len(), 128);
    }
}
