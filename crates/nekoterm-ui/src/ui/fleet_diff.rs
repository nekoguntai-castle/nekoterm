//! Pure UI-free Live Broadcast "Fleet Diff" engine.
//!
//! Captures, sanitizes, normalizes, clusters, and diffs command outputs across panes participating
//! in a broadcast session. Contains zero `gpui` dependencies and zero regex dependencies: all
//! sanitization, normalization, clustering, and bounded Myers diffing run in linear/bounded pure
//! Rust.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::ui::broadcast::Scope;
use crate::ui::display::{display_text, is_hidden_format_char};
use crate::ui::panes::PaneId;

/// Maximum broadcast rounds retained in the ring buffer.
pub const MAX_ROUNDS: usize = 20;
/// Maximum captured output bytes per pane per round.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Maximum captured output lines per pane per round.
pub const MAX_OUTPUT_LINES: usize = 500;
/// Maximum Unicode scalar values per sanitized output line.
pub const MAX_LINE_CHARS: usize = 4096;
/// Maximum Unicode scalar values kept for a round's command label.
pub const MAX_COMMAND_CHARS: usize = 256;
/// Maximum trimmed middle lines fed to Myers diff before falling back to a bounded block diff.
pub const MAX_DIFF_LINES: usize = 400;
/// Maximum Myers edit distance before falling back to a bounded block diff.
pub const MAX_EDIT_DISTANCE: usize = 256;
/// Number of unchanged context lines shown around each unified diff hunk.
pub const DIFF_CONTEXT_LINES: usize = 3;

/// Normalization toggles applied when clustering and diffing pane outputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NormOptions {
    pub ignore_whitespace: bool,
    pub ignore_timestamps: bool,
    pub ignore_hosts_ips: bool,
}

impl Default for NormOptions {
    fn default() -> Self {
        Self {
            ignore_whitespace: true,
            ignore_timestamps: false,
            ignore_hosts_ips: false,
        }
    }
}

/// How OSC 133 command sequences are matched to a pane in a broadcast round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    /// Single-line submit: match the exact next monotonic `command_seq`.
    ExactSeq { target_seq: u64 },
    /// Multi-line paste / quick command / send_text: match any `command_seq >= min_seq`,
    /// advancing to the latest finished command in the batch.
    MultiLine { min_seq: u64 },
}

/// Shell-integration mark event forwarded from the terminal parser thread to the Fleet Diff store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FleetMarkEvent {
    CommandStarted {
        command_seq: u64,
        command: Option<String>,
        hidden: bool,
        timestamp_ms: u64,
    },
    CommandFinished {
        command_seq: u64,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
        output: Option<String>,
        truncated: bool,
        hidden: bool,
    },
    OrphanCommandEnd {
        orphan_seq: u64,
        exit_code: Option<i32>,
        hidden: bool,
    },
}

/// Current capture outcome for one pane inside a [`FleetRound`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneOutcome {
    Pending,
    Running {
        command_seq: u64,
        started_ms: u64,
    },
    Completed {
        command_seq: u64,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
        raw_lines: Vec<String>,
        truncated: bool,
    },
    PartialIntegration {
        exit_code: Option<i32>,
    },
    NoIntegration,
    RedactedHidden,
    PrivateCleared,
    LeftBroadcast,
    Disconnected,
    /// The command gave no exit status or signal here (no connection, a time-out, cancelled):
    /// shown as failed, never compared and never the baseline.
    Failed {
        reason: String,
    },
    /// The round closed before this pane reported a start (or, for a superseded round, before a
    /// running command finished). Final: nothing is waiting any more.
    Unfinished {
        why: UnfinishedReason,
    },
}

/// Why a pane ended as [`PaneOutcome::Unfinished`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnfinishedReason {
    /// Broadcast stopped before the pane reported a command start (no OSC 133 mark arrived, for
    /// example a nested shell without shell integration).
    BroadcastStopped,
    /// A newer round opened first.
    Superseded,
}

impl UnfinishedReason {
    pub fn label(self) -> &'static str {
        match self {
            UnfinishedReason::BroadcastStopped => {
                "Broadcast stopped before this pane reported the command."
            }
            UnfinishedReason::Superseded => {
                "A newer broadcast started before this pane reported the command."
            }
        }
    }
}

/// Why a round stopped being `Open`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    BroadcastStopped,
    Superseded,
}

impl From<CloseReason> for UnfinishedReason {
    fn from(r: CloseReason) -> Self {
        match r {
            CloseReason::BroadcastStopped => UnfinishedReason::BroadcastStopped,
            CloseReason::Superseded => UnfinishedReason::Superseded,
        }
    }
}

/// Lifecycle of one round. `Open`: accepts every mark. `Closing`: broadcast stopped, entries that
/// never started are already `Unfinished`, but commands already `Running` may still finish
/// (only `CommandFinished` is accepted). `Closed`: nothing is accepted and nothing is in progress.
/// `Closing` ends when the last `Running` entry finishes or its pane ends or leaves; there is no
/// timer, because a command that is really still running is not "unfinished". A newer round
/// closes it at once (`Running` becomes `Unfinished { Superseded }`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundPhase {
    Open,
    Closing(CloseReason),
    Closed,
}

impl PaneOutcome {
    /// Whether this pane is still waiting for output in an active round.
    pub fn is_in_progress(&self) -> bool {
        matches!(self, PaneOutcome::Pending | PaneOutcome::Running { .. })
    }

    /// Exit code if known from `Completed` or `PartialIntegration`.
    pub fn exit_code(&self) -> Option<i32> {
        match self {
            PaneOutcome::Completed { exit_code, .. }
            | PaneOutcome::PartialIntegration { exit_code } => *exit_code,
            _ => None,
        }
    }

    /// Duration in milliseconds if completed and measured.
    pub fn duration_ms(&self) -> Option<u64> {
        match self {
            PaneOutcome::Completed { duration_ms, .. } => *duration_ms,
            _ => None,
        }
    }
}

/// Descriptor for initializing one pane when opening a new broadcast round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneInit {
    pub pane_id: PaneId,
    pub label: String,
    pub host_token: Option<String>,
    pub env_badge: Option<String>,
    pub is_private: bool,
    pub session_token: u64,
    pub mode: CaptureMode,
    /// Next expected monotonic `orphan_end_seq` (`pre_orphan_seq + 1`) so an earlier round's
    /// `OrphanCommandEnd` can never replay into a later round.
    pub target_orphan_seq: u64,
    pub has_integration: bool,
    pub hidden_at_submit: bool,
}

/// One participating pane inside a [`FleetRound`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneEntry {
    pub pane_id: PaneId,
    pub label: String,
    pub host_token: Option<String>,
    pub env_badge: Option<String>,
    pub is_private: bool,
    pub session_token: u64,
    pub mode: CaptureMode,
    pub target_orphan_seq: u64,
    last_orphan_seq: u64,
    pub outcome: PaneOutcome,
}

/// One broadcast command round tracked by [`FleetDiffStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetRound {
    pub id: u64,
    pub source_pane: PaneId,
    pub scope: Scope,
    pub command_label: String,
    pub started_ms: u64,
    pub phase: RoundPhase,
    pub baseline_override: Option<PaneId>,
    pub panes: Vec<PaneEntry>,
}

/// One result of a run that was not a broadcast (the multi-host runner).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishedPane {
    pub label: String,
    pub host_token: Option<String>,
    pub env_badge: Option<String>,
    pub outcome: PaneOutcome,
}

impl FleetRound {
    /// A closed round built from finished results. Each gets a fresh pane id that no window
    /// holds, so no pane event can ever change it.
    pub fn finished(command_hint: &str, panes: Vec<FinishedPane>) -> FleetRound {
        let panes: Vec<PaneEntry> = panes
            .into_iter()
            .map(|p| PaneEntry {
                pane_id: PaneId::alloc(),
                label: display_text(&p.label, 80),
                host_token: p
                    .host_token
                    .map(|h| display_text(&h, 128))
                    .filter(|h| !h.is_empty()),
                env_badge: p.env_badge.map(|b| display_text(&b, 32)),
                is_private: false,
                session_token: 0,
                mode: CaptureMode::ExactSeq { target_seq: 0 },
                target_orphan_seq: 0,
                last_orphan_seq: 0,
                outcome: p.outcome,
            })
            .collect();
        FleetRound {
            id: 0,
            source_pane: panes.first().map_or_else(PaneId::alloc, |p| p.pane_id),
            scope: Scope::All,
            command_label: sanitize_command_label(command_hint),
            started_ms: 0,
            phase: RoundPhase::Closed,
            baseline_override: None,
            panes,
        }
    }

    pub fn pane(&self, pane_id: PaneId) -> Option<&PaneEntry> {
        self.panes.iter().find(|p| p.pane_id == pane_id)
    }

    pub fn pane_mut(&mut self, pane_id: PaneId) -> Option<&mut PaneEntry> {
        self.panes.iter_mut().find(|p| p.pane_id == pane_id)
    }

    /// Whether the round still takes new starts (broadcast is live and nothing closed it).
    pub fn is_open(&self) -> bool {
        self.phase == RoundPhase::Open
    }

    /// Whether `pane_id`'s entry may still change (`Open`, or `Closing` with a running command).
    pub fn accepts_marks(&self) -> bool {
        self.phase != RoundPhase::Closed
    }

    /// Move an `Open` (or `Closing`) round towards `Closed`: `Pending` entries become
    /// `Unfinished`; with `Superseded` running entries do too. Returns whether anything changed.
    fn close(&mut self, reason: CloseReason) -> bool {
        let before = self.phase;
        let why = UnfinishedReason::from(reason);
        let mut changed = false;
        for e in &mut self.panes {
            let hit = match e.outcome {
                PaneOutcome::Pending => true,
                PaneOutcome::Running { .. } => reason == CloseReason::Superseded,
                _ => false,
            };
            if hit {
                e.outcome = PaneOutcome::Unfinished { why };
                changed = true;
            }
        }
        self.phase = if reason == CloseReason::Superseded {
            RoundPhase::Closed
        } else if before == RoundPhase::Open {
            RoundPhase::Closing(reason)
        } else {
            before
        };
        self.settle();
        changed || self.phase != before
    }

    /// `Closing` becomes `Closed` once no entry is `Running`.
    fn settle(&mut self) {
        if matches!(self.phase, RoundPhase::Closing(_))
            && !self
                .panes
                .iter()
                .any(|e| matches!(e.outcome, PaneOutcome::Running { .. }))
        {
            self.phase = RoundPhase::Closed;
        }
    }
}

/// Classification of a pane within [`RoundAnalysis`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneClusterKind {
    /// Part of the selected baseline / majority cluster.
    Baseline,
    /// Full-output pane whose `(exit_code, normalized_lines)` differs from baseline.
    Outlier,
    /// `PartialIntegration` pane whose exit code matches the baseline exit code.
    PartialMatch,
    /// `PartialIntegration` pane whose exit code disagrees with the baseline exit code.
    ExitCodeOutlier,
    /// Still waiting (`Pending` or `Running`).
    InProgress,
    /// Excluded from clustering (`NoIntegration`, `RedactedHidden`, `PrivateCleared`,
    /// `LeftBroadcast`, `Disconnected`).
    Other,
}

/// One cluster of `Completed` panes sharing identical `(exit_code, normalized_lines)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputCluster {
    pub id: usize,
    pub exit_code: Option<i32>,
    pub normalized_lines: Vec<String>,
    pub panes: Vec<PaneId>,
    pub first_pane_idx: usize,
}

/// High-level summary for the Broadcast Bar badge and drawer header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoundSummary {
    pub badge_text: String,
    pub completed_count: usize,
    pub partial_count: usize,
    pub comparable_count: usize,
    /// Panes left out of the comparison: no shell integration, redacted, private cleared,
    /// left the broadcast, or disconnected (not those still running or unfinished).
    pub not_compared_count: usize,
    pub in_progress_count: usize,
    /// Entries that ended as [`PaneOutcome::Unfinished`] (round closed before they reported).
    pub unfinished_count: usize,
    pub baseline_count: usize,
    pub outlier_count: usize,
    pub is_split: bool,
    pub has_outliers: bool,
    pub no_integration_only: bool,
}

/// Full clustering & baseline analysis for one [`FleetRound`] under a given [`NormOptions`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoundAnalysis {
    pub clusters: Vec<OutputCluster>,
    pub baseline_cluster: Option<usize>,
    pub baseline_pane: Option<PaneId>,
    pub baseline_exit_code: Option<i32>,
    pub normalized_by_pane: HashMap<PaneId, Vec<String>>,
    pub classification: HashMap<PaneId, PaneClusterKind>,
    pub outliers: HashSet<PaneId>,
    pub summary: RoundSummary,
}

/// Bounded ring buffer of recent broadcast rounds.
#[derive(Clone, Debug, Default)]
pub struct FleetDiffStore {
    rounds: VecDeque<FleetRound>,
    next_round_id: u64,
    pub norm_options: NormOptions,
    /// Revision counter bumped on every mutation so UI caches can invalidate cheaply.
    revision: u64,
    /// Cached analysis of the latest round, refreshed on every mutation so per-frame UI reads
    /// (`is_latest_outlier`, `latest_summary_ref`, `latest_analysis_ref`) are O(1).
    cached_latest: Option<RoundAnalysis>,
}

impl FleetDiffStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.saturating_add(1);
        self.cached_latest = self
            .rounds
            .back()
            .map(|r| analyze_round(r, &self.norm_options));
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn rounds(&self) -> &VecDeque<FleetRound> {
        &self.rounds
    }

    pub fn is_empty(&self) -> bool {
        self.rounds.is_empty()
    }

    pub fn len(&self) -> usize {
        self.rounds.len()
    }

    pub fn latest_round(&self) -> Option<&FleetRound> {
        self.rounds.back()
    }

    pub fn round_by_id(&self, id: u64) -> Option<&FleetRound> {
        self.rounds.iter().find(|r| r.id == id)
    }

    pub fn round_index(&self, id: u64) -> Option<usize> {
        self.rounds.iter().position(|r| r.id == id)
    }

    /// Open a new broadcast round, freezing any previously active round and evicting the oldest
    /// round once [`MAX_ROUNDS`] is exceeded. Returns the new round's id.
    pub fn open_round(
        &mut self,
        source_pane: PaneId,
        scope: Scope,
        command_hint: &str,
        started_ms: u64,
        panes: Vec<PaneInit>,
    ) -> u64 {
        for r in &mut self.rounds {
            r.close(CloseReason::Superseded);
        }
        self.next_round_id = self.next_round_id.saturating_add(1);
        let id = self.next_round_id;
        let source_is_private = panes
            .iter()
            .any(|p| p.pane_id == source_pane && p.is_private);
        let command_label = if source_is_private {
            String::new()
        } else {
            sanitize_command_label(command_hint)
        };
        let entries = panes
            .into_iter()
            .map(|p| {
                let outcome = if p.hidden_at_submit {
                    PaneOutcome::RedactedHidden
                } else if !p.has_integration {
                    PaneOutcome::NoIntegration
                } else {
                    PaneOutcome::Pending
                };
                PaneEntry {
                    pane_id: p.pane_id,
                    label: display_text(&p.label, 80),
                    host_token: p
                        .host_token
                        .map(|h| display_text(&h, 128))
                        .filter(|h| !h.is_empty()),
                    env_badge: p
                        .env_badge
                        .map(|b| display_text(&b, 32))
                        .filter(|b| !b.is_empty()),
                    is_private: p.is_private,
                    session_token: p.session_token,
                    mode: p.mode,
                    target_orphan_seq: p.target_orphan_seq,
                    last_orphan_seq: 0,
                    outcome,
                }
            })
            .collect();

        self.rounds.push_back(FleetRound {
            id,
            source_pane,
            scope,
            command_label,
            started_ms,
            phase: RoundPhase::Open,
            baseline_override: None,
            panes: entries,
        });
        while self.rounds.len() > MAX_ROUNDS {
            self.rounds.pop_front();
        }
        self.bump_revision();
        id
    }

    /// Add a [`FleetRound::finished`] round. Refused (`None`) while the latest round still takes
    /// marks: a live broadcast's round stays the latest one.
    pub fn push_finished_round(&mut self, mut round: FleetRound) -> Option<u64> {
        if self.rounds.back().is_some_and(FleetRound::accepts_marks) {
            return None;
        }
        self.next_round_id = self.next_round_id.saturating_add(1);
        round.id = self.next_round_id;
        round.phase = RoundPhase::Closed;
        self.rounds.push_back(round);
        while self.rounds.len() > MAX_ROUNDS {
            self.rounds.pop_front();
        }
        self.bump_revision();
        Some(self.next_round_id)
    }

    /// Broadcast stopped: close the latest round. Entries that never started become
    /// `Unfinished`; running commands may still finish (see [`RoundPhase`]).
    pub fn freeze_active(&mut self) {
        if let Some(last) = self.rounds.back_mut()
            && last.is_open()
            && last.close(CloseReason::BroadcastStopped)
        {
            self.bump_revision();
        }
    }

    /// Clear all recorded rounds.
    pub fn clear(&mut self) {
        if !self.rounds.is_empty() {
            self.rounds.clear();
            self.bump_revision();
        }
    }

    /// Override (or clear) the baseline pane for a specific round.
    pub fn set_baseline_override(&mut self, round_id: u64, pane_id: Option<PaneId>) -> bool {
        if let Some(round) = self.rounds.iter_mut().find(|r| r.id == round_id)
            && round.baseline_override != pane_id
        {
            round.baseline_override = pane_id;
            self.bump_revision();
            return true;
        }
        false
    }

    /// Make `pane_id` the baseline of the round, or clear the override when it already is.
    /// Decided on the round as it is now. Returns `true` if the round changed.
    pub fn toggle_baseline_override(&mut self, round_id: u64, pane_id: PaneId) -> bool {
        let Some(round) = self.rounds.iter().find(|r| r.id == round_id) else {
            return false;
        };
        let next = if round.baseline_override == Some(pane_id) {
            None
        } else {
            Some(pane_id)
        };
        self.set_baseline_override(round_id, next)
    }

    /// Update normalization options.
    pub fn set_norm_options(&mut self, opts: NormOptions) -> bool {
        if self.norm_options != opts {
            self.norm_options = opts;
            self.bump_revision();
            return true;
        }
        false
    }

    /// Apply a shell-integration mark event from `pane_id` carrying `session_token` to the active
    /// open round. Returns `true` if round state changed.
    pub fn apply_mark(
        &mut self,
        pane_id: PaneId,
        session_token: u64,
        event: FleetMarkEvent,
    ) -> bool {
        let Some(round) = self.rounds.back_mut() else {
            return false;
        };
        let closing = match round.phase {
            RoundPhase::Open => false,
            RoundPhase::Closing(_) => true,
            RoundPhase::Closed => return false,
        };
        let source_pane = round.source_pane;
        let Some(entry) = round.panes.iter_mut().find(|p| p.pane_id == pane_id) else {
            return false;
        };
        // Reject events from stale or reconnected sessions.
        if entry.session_token != session_token {
            return false;
        }
        // A closing round only lets commands that were already running report their end.
        if closing
            && !(matches!(event, FleetMarkEvent::CommandFinished { .. })
                && matches!(entry.outcome, PaneOutcome::Running { .. }))
        {
            return false;
        }
        // Terminal/redacted/left/disconnected outcomes are sticky within a round.
        if matches!(
            entry.outcome,
            PaneOutcome::RedactedHidden
                | PaneOutcome::PrivateCleared
                | PaneOutcome::LeftBroadcast
                | PaneOutcome::Disconnected
                | PaneOutcome::Failed { .. }
        ) {
            return false;
        }

        let mut command_fill: Option<String> = None;
        let changed = match event {
            FleetMarkEvent::CommandStarted {
                command_seq,
                command,
                hidden,
                timestamp_ms,
            } => {
                if !seq_matches_start(entry.mode, &entry.outcome, command_seq) {
                    false
                } else if hidden {
                    entry.outcome = PaneOutcome::RedactedHidden;
                    true
                } else {
                    if pane_id == source_pane
                        && !entry.is_private
                        && let Some(cmd) = command
                    {
                        let clean = sanitize_command_label(&cmd);
                        if !clean.is_empty() {
                            command_fill = Some(clean);
                        }
                    }
                    entry.outcome = PaneOutcome::Running {
                        command_seq,
                        started_ms: timestamp_ms,
                    };
                    true
                }
            }
            FleetMarkEvent::CommandFinished {
                command_seq,
                exit_code,
                duration_ms,
                output,
                truncated,
                hidden,
            } => {
                if !seq_matches_finish(entry.mode, &entry.outcome, command_seq) {
                    false
                } else if hidden {
                    entry.outcome = PaneOutcome::RedactedHidden;
                    true
                } else {
                    match output {
                        Some(raw) => {
                            let (raw_lines, san_truncated) = sanitize_output(&raw);
                            entry.outcome = PaneOutcome::Completed {
                                command_seq,
                                exit_code,
                                duration_ms,
                                raw_lines,
                                truncated: truncated || san_truncated,
                            };
                        }
                        None => {
                            // Output was evicted from scrollback before D arrived: record as
                            // PartialIntegration so it keeps exit-code checks without falsely
                            // matching a legitimate zero-output pane.
                            entry.outcome = PaneOutcome::PartialIntegration { exit_code };
                        }
                    }
                    true
                }
            }
            FleetMarkEvent::OrphanCommandEnd {
                orphan_seq,
                exit_code,
                hidden,
            } => {
                let seq_ok = match entry.mode {
                    CaptureMode::ExactSeq { .. } => {
                        orphan_seq == entry.target_orphan_seq
                            && matches!(
                                entry.outcome,
                                PaneOutcome::Pending | PaneOutcome::NoIntegration
                            )
                    }
                    CaptureMode::MultiLine { .. } => {
                        orphan_seq >= entry.target_orphan_seq
                            && orphan_seq > entry.last_orphan_seq
                            && matches!(
                                entry.outcome,
                                PaneOutcome::Pending
                                    | PaneOutcome::NoIntegration
                                    | PaneOutcome::PartialIntegration { .. }
                            )
                    }
                };
                if !seq_ok {
                    false
                } else if hidden {
                    entry.last_orphan_seq = orphan_seq;
                    entry.outcome = PaneOutcome::RedactedHidden;
                    true
                } else {
                    entry.last_orphan_seq = orphan_seq;
                    entry.outcome = PaneOutcome::PartialIntegration { exit_code };
                    true
                }
            }
        };

        if let Some(cmd) = command_fill
            && round.command_label.is_empty()
        {
            round.command_label = cmd;
        }

        if changed {
            round.settle();
            self.bump_revision();
        }
        changed
    }

    /// Mark panes that left the broadcast while still waiting in the active open round.
    pub fn mark_panes_left(&mut self, pane_ids: &[PaneId]) -> bool {
        let Some(round) = self.rounds.back_mut() else {
            return false;
        };
        if !round.is_open() {
            return false;
        }
        let mut changed = false;
        for entry in &mut round.panes {
            if pane_ids.contains(&entry.pane_id)
                && matches!(
                    entry.outcome,
                    PaneOutcome::Pending | PaneOutcome::Running { .. } | PaneOutcome::NoIntegration
                )
            {
                entry.outcome = PaneOutcome::LeftBroadcast;
                changed = true;
            }
        }
        if changed {
            round.settle();
            self.bump_revision();
        }
        changed
    }

    /// Mark a pane as disconnected in the active open round, and if `scrub_private` is true
    /// (or the entry is flagged `is_private`), scrub all captured output, host tokens, and labels
    /// across ALL rounds (including closed history) to [`PaneOutcome::PrivateCleared`].
    pub fn handle_pane_ended(&mut self, pane_id: PaneId, scrub_private: bool) -> bool {
        let mut changed = false;
        let last_idx = self.rounds.len().saturating_sub(1);
        for (idx, round) in self.rounds.iter_mut().enumerate() {
            let is_active = idx == last_idx && round.accepts_marks();
            let mut scrubbed_source = false;
            for entry in &mut round.panes {
                if entry.pane_id != pane_id {
                    continue;
                }
                if scrub_private || entry.is_private {
                    if entry.outcome != PaneOutcome::PrivateCleared {
                        entry.outcome = PaneOutcome::PrivateCleared;
                        changed = true;
                    }
                    if entry.host_token.take().is_some() {
                        changed = true;
                    }
                    if entry.label != "Private session" {
                        entry.label = "Private session".to_string();
                        changed = true;
                    }
                    if round.source_pane == pane_id {
                        scrubbed_source = true;
                    }
                } else if is_active
                    && matches!(
                        entry.outcome,
                        PaneOutcome::Pending
                            | PaneOutcome::Running { .. }
                            | PaneOutcome::NoIntegration
                    )
                {
                    entry.outcome = PaneOutcome::Disconnected;
                    changed = true;
                }
            }
            if scrubbed_source && !round.command_label.is_empty() {
                round.command_label.clear();
                changed = true;
            }
            round.settle();
        }
        if changed {
            self.bump_revision();
        }
        changed
    }

    /// Whether `pane_id` still needs `fleet_capture_armed` for the active open round.
    pub fn pane_needs_capture(&self, pane_id: PaneId) -> bool {
        let Some(round) = self.rounds.back() else {
            return false;
        };
        let closing = match round.phase {
            RoundPhase::Open => false,
            RoundPhase::Closing(_) => true,
            RoundPhase::Closed => return false,
        };
        round.panes.iter().any(|p| {
            p.pane_id == pane_id
                && (!closing || matches!(p.outcome, PaneOutcome::Running { .. }))
                && match p.mode {
                    CaptureMode::ExactSeq { .. } => matches!(
                        p.outcome,
                        PaneOutcome::Pending
                            | PaneOutcome::Running { .. }
                            | PaneOutcome::NoIntegration
                    ),
                    CaptureMode::MultiLine { .. } => !matches!(
                        p.outcome,
                        PaneOutcome::RedactedHidden
                            | PaneOutcome::PrivateCleared
                            | PaneOutcome::LeftBroadcast
                            | PaneOutcome::Disconnected
                    ),
                }
        })
    }

    /// Borrow the cached analysis of the latest round in O(1).
    pub fn latest_analysis_ref(&self) -> Option<&RoundAnalysis> {
        self.cached_latest.as_ref()
    }

    /// Analyze the latest round with the store's current normalization options (from cache).
    pub fn latest_analysis(&self) -> Option<RoundAnalysis> {
        self.cached_latest.clone()
    }

    /// O(1) outlier membership check against the cached latest round analysis.
    pub fn is_latest_outlier(&self, pane_id: PaneId) -> bool {
        self.cached_latest
            .as_ref()
            .is_some_and(|a| a.outliers.contains(&pane_id))
    }

    /// Query the set of outlier panes in the latest round.
    pub fn latest_outliers(&self) -> HashSet<PaneId> {
        self.cached_latest
            .as_ref()
            .map(|a| a.outliers.clone())
            .unwrap_or_default()
    }

    /// Borrow the cached badge summary for the latest round in O(1).
    pub fn latest_summary_ref(&self) -> Option<&RoundSummary> {
        self.cached_latest.as_ref().map(|a| &a.summary)
    }

    /// Query the badge summary for the latest round.
    pub fn latest_summary(&self) -> Option<RoundSummary> {
        self.cached_latest.as_ref().map(|a| a.summary.clone())
    }
}

fn seq_matches_start(mode: CaptureMode, outcome: &PaneOutcome, seq: u64) -> bool {
    match mode {
        CaptureMode::ExactSeq { target_seq } => {
            seq == target_seq
                && matches!(
                    outcome,
                    PaneOutcome::Pending | PaneOutcome::NoIntegration | PaneOutcome::Running { .. }
                )
        }
        CaptureMode::MultiLine { min_seq } => {
            if seq < min_seq {
                return false;
            }
            match outcome {
                PaneOutcome::Pending
                | PaneOutcome::NoIntegration
                | PaneOutcome::PartialIntegration { .. } => true,
                PaneOutcome::Running { command_seq, .. } => seq >= *command_seq,
                // Never regress an already-Completed command back to Running on replay.
                PaneOutcome::Completed { command_seq, .. } => seq > *command_seq,
                PaneOutcome::RedactedHidden
                | PaneOutcome::PrivateCleared
                | PaneOutcome::LeftBroadcast
                | PaneOutcome::Disconnected
                | PaneOutcome::Failed { .. }
                | PaneOutcome::Unfinished { .. } => false,
            }
        }
    }
}

fn seq_matches_finish(mode: CaptureMode, outcome: &PaneOutcome, seq: u64) -> bool {
    match mode {
        CaptureMode::ExactSeq { target_seq } => {
            seq == target_seq
                && matches!(
                    outcome,
                    PaneOutcome::Pending
                        | PaneOutcome::NoIntegration
                        | PaneOutcome::Running { .. }
                        | PaneOutcome::PartialIntegration { .. }
                )
        }
        CaptureMode::MultiLine { min_seq } => {
            if seq < min_seq {
                return false;
            }
            match outcome {
                PaneOutcome::Pending
                | PaneOutcome::NoIntegration
                | PaneOutcome::PartialIntegration { .. } => true,
                PaneOutcome::Running { command_seq, .. }
                | PaneOutcome::Completed { command_seq, .. } => seq >= *command_seq,
                PaneOutcome::RedactedHidden
                | PaneOutcome::PrivateCleared
                | PaneOutcome::LeftBroadcast
                | PaneOutcome::Disconnected
                | PaneOutcome::Failed { .. }
                | PaneOutcome::Unfinished { .. } => false,
            }
        }
    }
}

/// Sanitize a single-line command label from untrusted terminal/user input.
pub fn sanitize_command_label(raw: &str) -> String {
    let stripped = strip_escape_sequences(raw);
    display_text(&stripped, MAX_COMMAND_CHARS)
}

/// Strip residual ESC/CSI/OSC/DCS sequences from a string in linear time.
fn strip_escape_sequences(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_OUTPUT_BYTES));
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            skip_esc_sequence(&mut chars);
        } else if c == '\u{9B}' {
            skip_csi_body(&mut chars);
        } else if matches!(c, '\u{90}' | '\u{98}' | '\u{9D}' | '\u{9E}' | '\u{9F}') {
            skip_string_terminated(&mut chars);
        } else {
            out.push(c);
        }
    }
    out
}

fn skip_esc_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let Some(&next) = chars.peek() else {
        return;
    };
    match next {
        '[' => {
            chars.next();
            skip_csi_body(chars);
        }
        ']' => {
            chars.next();
            skip_string_terminated(chars);
        }
        'P' | 'X' | '^' | '_' => {
            chars.next();
            skip_string_terminated(chars);
        }
        '\x20'..='\x2F' => {
            while let Some(&c) = chars.peek() {
                if ('\x20'..='\x2F').contains(&c) {
                    chars.next();
                } else {
                    if ('\x30'..='\x7E').contains(&c) {
                        chars.next();
                    }
                    break;
                }
            }
        }
        '\x30'..='\x7E' => {
            chars.next();
        }
        _ => {}
    }
}

fn skip_csi_body(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(&c) = chars.peek() {
        let code = c as u32;
        if (0x20..=0x3F).contains(&code) {
            chars.next();
        } else {
            if (0x40..=0x7E).contains(&code) {
                chars.next();
            }
            break;
        }
    }
}

fn skip_string_terminated(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        if c == '\x07' || c == '\u{9C}' {
            break;
        }
        if c == '\x1b' && chars.peek() == Some(&'\\') {
            chars.next();
            break;
        }
    }
}

/// Sanitize raw captured terminal output into bounded, display-safe lines.
///
/// Strips residual ESC/CSI/OSC sequences, drops C0/C1 control characters (`\r` dropped, `\t`
/// expanded to 4 spaces, `\n` splits lines), removes hidden Unicode format and bidi characters,
/// and enforces [`MAX_LINE_CHARS`], [`MAX_OUTPUT_LINES`], and [`MAX_OUTPUT_BYTES`].
/// Returns `(lines, truncated)`.
pub fn sanitize_output(raw: &str) -> (Vec<String>, bool) {
    if raw.is_empty() {
        return (Vec::new(), false);
    }

    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_chars: usize = 0;
    let mut cur_line_truncated = false;
    let mut total_bytes: usize = 0;
    let mut truncated = false;
    let mut ended_with_newline = false;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            skip_esc_sequence(&mut chars);
            continue;
        }
        if c == '\u{9B}' {
            skip_csi_body(&mut chars);
            continue;
        }
        if c == '\u{9D}' {
            skip_string_terminated(&mut chars);
            continue;
        }
        if matches!(c, '\u{90}' | '\u{98}' | '\u{9E}' | '\u{9F}') {
            skip_string_terminated(&mut chars);
            continue;
        }
        if c == '\r' {
            continue;
        }
        if c == '\n' {
            lines.push(std::mem::take(&mut cur));
            cur_chars = 0;
            cur_line_truncated = false;
            ended_with_newline = true;
            // Count newline separator against byte budget.
            total_bytes = total_bytes.saturating_add(1);
            if lines.len() >= MAX_OUTPUT_LINES {
                if chars.peek().is_some() {
                    truncated = true;
                }
                break;
            }
            if total_bytes >= MAX_OUTPUT_BYTES {
                if chars.peek().is_some() {
                    truncated = true;
                }
                break;
            }
            continue;
        }

        if cur_line_truncated {
            continue;
        }

        if c == '\t' {
            ended_with_newline = false;
            for _ in 0..4 {
                if cur_chars >= MAX_LINE_CHARS {
                    cur_line_truncated = true;
                    truncated = true;
                    break;
                }
                if total_bytes.saturating_add(1) > MAX_OUTPUT_BYTES {
                    lines.push(std::mem::take(&mut cur));
                    return (lines, true);
                }
                cur.push(' ');
                cur_chars += 1;
                total_bytes += 1;
            }
            continue;
        }

        if is_hidden_format_char(c) || c.is_control() {
            continue;
        }

        ended_with_newline = false;

        if cur_chars >= MAX_LINE_CHARS {
            cur_line_truncated = true;
            truncated = true;
            continue;
        }

        let len = c.len_utf8();
        if total_bytes.saturating_add(len) > MAX_OUTPUT_BYTES {
            lines.push(std::mem::take(&mut cur));
            return (lines, true);
        }

        cur.push(c);
        cur_chars += 1;
        total_bytes += len;
    }

    if !ended_with_newline
        && (!cur.is_empty() || !lines.is_empty())
        && lines.len() < MAX_OUTPUT_LINES
    {
        lines.push(cur);
    }

    (lines, truncated)
}

/// Normalize sanitized output lines according to `opts` and `known_hosts` in linear time.
pub fn normalize_lines(raw: &[String], opts: &NormOptions, known_hosts: &[String]) -> Vec<String> {
    let hosts = if opts.ignore_hosts_ips {
        prepare_known_hosts(known_hosts)
    } else {
        Vec::new()
    };

    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    for line in raw {
        let mut s = line.clone();
        if opts.ignore_timestamps {
            s = normalize_timestamps(&s);
        }
        if opts.ignore_hosts_ips {
            s = normalize_hosts_and_ips(&s, &hosts);
        }
        if opts.ignore_whitespace {
            s = collapse_whitespace(&s);
        }
        out.push(s);
    }

    if opts.ignore_whitespace {
        while out.last().is_some_and(String::is_empty) {
            out.pop();
        }
    }
    out
}

fn prepare_known_hosts(raw_hosts: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = Vec::new();
    let mut seen_lower: HashSet<String> = HashSet::new();
    for h in raw_hosts {
        let trimmed = h.trim();
        if trimmed.len() < 3 {
            continue;
        }
        if trimmed.parse::<Ipv4Addr>().is_ok() || trimmed.parse::<Ipv6Addr>().is_ok() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen_lower.insert(lower) {
            unique.push(trimmed.to_string());
        }
    }
    unique.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    unique
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

fn is_ascii_digit(b: u8) -> bool {
    b.is_ascii_digit()
}

fn parse_2_digits(b: &[u8], i: usize) -> Option<u8> {
    if i + 2 > b.len() || !is_ascii_digit(b[i]) || !is_ascii_digit(b[i + 1]) {
        return None;
    }
    Some((b[i] - b'0') * 10 + (b[i + 1] - b'0'))
}

fn match_hms(b: &[u8], i: usize) -> Option<usize> {
    if i + 8 > b.len() {
        return None;
    }
    if b[i + 2] != b':' || b[i + 5] != b':' {
        return None;
    }
    let hh = parse_2_digits(b, i)?;
    let mm = parse_2_digits(b, i + 3)?;
    let ss = parse_2_digits(b, i + 6)?;
    if hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let mut end = i + 8;
    // Optional fractional seconds (.123456 or ,123)
    if end < b.len() && (b[end] == b'.' || b[end] == b',') {
        let frac_start = end + 1;
        let mut frac_end = frac_start;
        while frac_end < b.len() && is_ascii_digit(b[frac_end]) && frac_end - frac_start < 9 {
            frac_end += 1;
        }
        if frac_end > frac_start {
            end = frac_end;
        }
    }
    Some(end)
}

fn match_iso8601(b: &[u8], i: usize) -> Option<usize> {
    // Left boundary: not preceded by ASCII alphanumeric.
    if i > 0 && b[i - 1].is_ascii_alphanumeric() {
        return None;
    }
    // YYYY-MM-DD
    if i + 10 > b.len() {
        return None;
    }
    if !is_ascii_digit(b[i])
        || !is_ascii_digit(b[i + 1])
        || !is_ascii_digit(b[i + 2])
        || !is_ascii_digit(b[i + 3])
        || b[i + 4] != b'-'
        || b[i + 7] != b'-'
    {
        return None;
    }
    let mm = parse_2_digits(b, i + 5)?;
    let dd = parse_2_digits(b, i + 8)?;
    if !(1..=12).contains(&mm) || !(1..=31).contains(&dd) {
        return None;
    }
    // Separator: T, t, or single space followed by HH:MM:SS
    if i + 11 >= b.len() || !matches!(b[i + 10], b'T' | b't' | b' ') {
        return None;
    }
    let mut end = match_hms(b, i + 11)?;
    // Optional timezone: Z / z / ±HH:MM / ±HHMM
    if end < b.len() {
        if matches!(b[end], b'Z' | b'z') {
            end += 1;
        } else if matches!(b[end], b'+' | b'-')
            && let Some(tzh) = parse_2_digits(b, end + 1)
            && tzh <= 23
        {
            if end + 6 <= b.len() && b[end + 3] == b':' {
                if let Some(tzm) = parse_2_digits(b, end + 4)
                    && tzm <= 59
                {
                    end += 6;
                }
            } else if let Some(tzm) = parse_2_digits(b, end + 3)
                && tzm <= 59
            {
                end += 5;
            }
        }
    }
    // Right boundary: not followed by ASCII alphanumeric.
    if end < b.len() && b[end].is_ascii_alphanumeric() {
        return None;
    }
    Some(end)
}

fn is_month_abbr(b: &[u8], i: usize) -> bool {
    if i + 3 > b.len() {
        return false;
    }
    let m = [
        b[i].to_ascii_lowercase(),
        b[i + 1].to_ascii_lowercase(),
        b[i + 2].to_ascii_lowercase(),
    ];
    matches!(
        &m,
        b"jan"
            | b"feb"
            | b"mar"
            | b"apr"
            | b"may"
            | b"jun"
            | b"jul"
            | b"aug"
            | b"sep"
            | b"oct"
            | b"nov"
            | b"dec"
    )
}

fn match_syslog(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && b[i - 1].is_ascii_alphanumeric() {
        return None;
    }
    if !is_month_abbr(b, i) {
        return None;
    }
    let mut p = i + 3;
    if p >= b.len() || b[p] != b' ' {
        return None;
    }
    // 1 or 2 spaces between month and day (syslog pads single-digit day with two spaces).
    p += 1;
    if p < b.len() && b[p] == b' ' {
        p += 1;
    }
    // 1 or 2 digits for day (1..=31).
    if p >= b.len() || !is_ascii_digit(b[p]) {
        return None;
    }
    let day = if p + 1 < b.len() && is_ascii_digit(b[p + 1]) {
        let d = (b[p] - b'0') * 10 + (b[p + 1] - b'0');
        p += 2;
        d
    } else {
        let d = b[p] - b'0';
        p += 1;
        d
    };
    if !(1..=31).contains(&day) {
        return None;
    }
    if p >= b.len() || b[p] != b' ' {
        return None;
    }
    while p < b.len() && b[p] == b' ' {
        p += 1;
    }
    let end = match_hms(b, p)?;
    if end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b':') {
        return None;
    }
    Some(end)
}

fn match_bare_hms(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b':') {
        return None;
    }
    let end = match_hms(b, i)?;
    if end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b':') {
        return None;
    }
    Some(end)
}

fn normalize_timestamps(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if let Some(end) = match_iso8601(b, i)
            .or_else(|| match_syslog(b, i))
            .or_else(|| match_bare_hms(b, i))
        {
            out.push_str("<TS>");
            i = end;
            continue;
        }
        // Advance one UTF-8 char.
        let ch = s[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_ip_boundary(b: Option<u8>) -> bool {
    match b {
        None => true,
        Some(c) => !c.is_ascii_alphanumeric() && c != b'.' && c != b'_',
    }
}

fn is_host_boundary(c: Option<char>) -> bool {
    match c {
        None => true,
        Some(ch) => !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_',
    }
}

/// Match a strict IPv4 address at byte offset `i`.
fn match_ipv4(s: &str, i: usize) -> Option<usize> {
    let b = s.as_bytes();
    if !is_ip_boundary(i.checked_sub(1).map(|k| b[k])) {
        return None;
    }
    if !b[i].is_ascii_digit() {
        return None;
    }
    let mut end = i;
    let mut dots = 0usize;
    while end < b.len() && (b[end].is_ascii_digit() || b[end] == b'.') {
        if b[end] == b'.' {
            dots += 1;
            if dots > 3 {
                return None;
            }
        }
        end += 1;
        if end - i > 15 {
            return None;
        }
    }
    if dots != 3 {
        return None;
    }
    if !is_ip_boundary(b.get(end).copied()) {
        return None;
    }
    if s[i..end].parse::<Ipv4Addr>().is_ok() {
        Some(end)
    } else {
        None
    }
}

/// Match a strict IPv6 address at byte offset `i`.
fn match_ipv6(s: &str, i: usize) -> Option<usize> {
    let b = s.as_bytes();
    let prev = i.checked_sub(1).map(|k| b[k]);
    if !is_ip_boundary(prev) || prev == Some(b':') {
        return None;
    }
    if !(b[i].is_ascii_hexdigit() || b[i] == b':') {
        return None;
    }
    let mut end = i;
    let mut colons = 0usize;
    while end < b.len() && (b[end].is_ascii_hexdigit() || b[end] == b':' || b[end] == b'.') {
        if b[end] == b':' {
            colons += 1;
        }
        end += 1;
        if end - i > 45 {
            return None;
        }
    }
    if colons < 2 {
        return None;
    }
    // Trim a single trailing ':' (e.g. `fe80::1: connected`), but never trim `::`.
    let mut candidate_end = end;
    if candidate_end > i + 2 && b[candidate_end - 1] == b':' && b[candidate_end - 2] != b':' {
        candidate_end -= 1;
    }
    if !is_ip_boundary(b.get(candidate_end).copied()) {
        return None;
    }
    if s[i..candidate_end].parse::<Ipv6Addr>().is_ok() {
        Some(candidate_end)
    } else {
        None
    }
}

fn match_known_host(s: &str, i: usize, hosts: &[String]) -> Option<usize> {
    let prev = s[..i].chars().next_back();
    if !is_host_boundary(prev) {
        return None;
    }
    let rest = &s[i..];
    for host in hosts {
        let len = host.len();
        if rest.len() >= len && rest.is_char_boundary(len) && rest[..len].eq_ignore_ascii_case(host)
        {
            let next = rest[len..].chars().next();
            if is_host_boundary(next) {
                return Some(i + len);
            }
        }
    }
    None
}

fn normalize_hosts_and_ips(s: &str, hosts: &[String]) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        // Never rewrite inside already-emitted `<TS>` / `<IP>` / `<HOST>` placeholders.
        if b[i] == b'<' {
            let mut matched_tag = false;
            for tag in ["<TS>", "<IP>", "<HOST>"] {
                if s[i..].starts_with(tag) {
                    out.push_str(tag);
                    i += tag.len();
                    matched_tag = true;
                    break;
                }
            }
            if matched_tag {
                continue;
            }
        }
        if let Some(end) = match_ipv6(s, i).or_else(|| match_ipv4(s, i)) {
            out.push_str("<IP>");
            i = end;
            continue;
        }
        if let Some(end) = match_known_host(s, i, hosts) {
            out.push_str("<HOST>");
            i = end;
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Analyze a [`FleetRound`] under `opts`: cluster completed outputs, pick the baseline, identify
/// full-output and exit-code-only outliers, and format an honest [`RoundSummary`].
pub fn analyze_round(round: &FleetRound, opts: &NormOptions) -> RoundAnalysis {
    analyze_round_with(round, |raw, hosts| normalize_lines(raw, opts, hosts))
}

/// [`analyze_round`] with the normalising left to the caller, for one that keeps the
/// normalised lines of each pane. `normalize` gets a pane's lines and the round's host names.
pub fn analyze_round_with(
    round: &FleetRound,
    normalize: impl Fn(&[String], &[String]) -> Vec<String>,
) -> RoundAnalysis {
    let known_hosts: Vec<String> = round
        .panes
        .iter()
        .filter_map(|p| p.host_token.clone())
        .collect();

    let mut normalized_by_pane: HashMap<PaneId, Vec<String>> = HashMap::new();
    let mut clusters: Vec<OutputCluster> = Vec::new();
    let mut key_to_cluster: HashMap<(Option<i32>, Vec<String>), usize> = HashMap::new();

    let mut completed_count = 0usize;
    let mut partial_count = 0usize;
    let mut in_progress_count = 0usize;
    let mut unfinished_count = 0usize;
    let mut no_integration_count = 0usize;
    let mut redacted_count = 0usize;
    let mut private_cleared_count = 0usize;
    let mut left_or_gone_count = 0usize;

    for (idx, entry) in round.panes.iter().enumerate() {
        match &entry.outcome {
            PaneOutcome::Completed {
                exit_code,
                raw_lines,
                ..
            } => {
                completed_count += 1;
                let norm = normalize(raw_lines, &known_hosts);
                normalized_by_pane.insert(entry.pane_id, norm.clone());
                let key = (*exit_code, norm);
                if let Some(&cid) = key_to_cluster.get(&key) {
                    clusters[cid].panes.push(entry.pane_id);
                } else {
                    let cid = clusters.len();
                    let (ec, norm_lines) = key;
                    key_to_cluster.insert((ec, norm_lines.clone()), cid);
                    clusters.push(OutputCluster {
                        id: cid,
                        exit_code: ec,
                        normalized_lines: norm_lines,
                        panes: vec![entry.pane_id],
                        first_pane_idx: idx,
                    });
                }
            }
            PaneOutcome::PartialIntegration { .. } => {
                partial_count += 1;
            }
            PaneOutcome::Pending | PaneOutcome::Running { .. } => {
                in_progress_count += 1;
            }
            PaneOutcome::NoIntegration => {
                no_integration_count += 1;
            }
            PaneOutcome::RedactedHidden => {
                redacted_count += 1;
            }
            PaneOutcome::PrivateCleared => {
                private_cleared_count += 1;
            }
            PaneOutcome::Unfinished { .. } => {
                unfinished_count += 1;
            }
            PaneOutcome::LeftBroadcast | PaneOutcome::Disconnected | PaneOutcome::Failed { .. } => {
                left_or_gone_count += 1;
            }
        }
    }

    // Select baseline cluster among Completed clusters.
    let override_cluster = round.baseline_override.and_then(|pid| {
        clusters
            .iter()
            .find(|c| c.panes.contains(&pid))
            .map(|c| (c.id, pid))
    });

    let (baseline_cluster, baseline_pane, baseline_exit_code, is_split) =
        if let Some((cid, pid)) = override_cluster {
            (Some(cid), Some(pid), clusters[cid].exit_code, false)
        } else if !clusters.is_empty() {
            let mut order: Vec<usize> = (0..clusters.len()).collect();
            order.sort_by(|&a, &b| {
                let ca = &clusters[a];
                let cb = &clusters[b];
                cb.panes
                    .len()
                    .cmp(&ca.panes.len())
                    .then_with(|| (cb.exit_code == Some(0)).cmp(&(ca.exit_code == Some(0))))
                    .then_with(|| {
                        cb.panes
                            .contains(&round.source_pane)
                            .cmp(&ca.panes.contains(&round.source_pane))
                    })
                    .then_with(|| ca.first_pane_idx.cmp(&cb.first_pane_idx))
            });
            let best = order[0];
            let split = order.len() >= 2
                && clusters[order[0]].panes.len() == clusters[order[1]].panes.len();
            let pane = if clusters[best].panes.contains(&round.source_pane) {
                round.source_pane
            } else {
                clusters[best].panes[0]
            };
            (Some(best), Some(pane), clusters[best].exit_code, split)
        } else if partial_count > 0 {
            // No full-output completed panes, only PartialIntegration: determine majority exit code.
            let mut by_exit: Vec<(Option<i32>, Vec<PaneId>, usize)> = Vec::new();
            for (idx, entry) in round.panes.iter().enumerate() {
                if let PaneOutcome::PartialIntegration { exit_code } = entry.outcome {
                    if let Some(group) = by_exit.iter_mut().find(|g| g.0 == exit_code) {
                        group.1.push(entry.pane_id);
                    } else {
                        by_exit.push((exit_code, vec![entry.pane_id], idx));
                    }
                }
            }
            by_exit.sort_by(|a, b| {
                b.1.len()
                    .cmp(&a.1.len())
                    .then_with(|| (b.0 == Some(0)).cmp(&(a.0 == Some(0))))
                    .then_with(|| {
                        b.1.contains(&round.source_pane)
                            .cmp(&a.1.contains(&round.source_pane))
                    })
                    .then_with(|| a.2.cmp(&b.2))
            });
            let split = by_exit.len() >= 2 && by_exit[0].1.len() == by_exit[1].1.len();
            (None, None, by_exit[0].0, split)
        } else {
            (None, None, None, false)
        };

    // Classify every pane.
    let mut classification: HashMap<PaneId, PaneClusterKind> = HashMap::new();
    let mut outliers: HashSet<PaneId> = HashSet::new();
    let mut baseline_count = 0usize;

    for entry in &round.panes {
        let kind = match &entry.outcome {
            PaneOutcome::Completed { .. } => {
                let in_base = baseline_cluster
                    .is_some_and(|cid| clusters[cid].panes.contains(&entry.pane_id));
                if in_base {
                    baseline_count += 1;
                    PaneClusterKind::Baseline
                } else {
                    outliers.insert(entry.pane_id);
                    PaneClusterKind::Outlier
                }
            }
            PaneOutcome::PartialIntegration { exit_code } => {
                if *exit_code == baseline_exit_code {
                    baseline_count += 1;
                    PaneClusterKind::PartialMatch
                } else {
                    outliers.insert(entry.pane_id);
                    PaneClusterKind::ExitCodeOutlier
                }
            }
            PaneOutcome::Pending | PaneOutcome::Running { .. } => PaneClusterKind::InProgress,
            PaneOutcome::NoIntegration
            | PaneOutcome::RedactedHidden
            | PaneOutcome::PrivateCleared
            | PaneOutcome::LeftBroadcast
            | PaneOutcome::Disconnected
            | PaneOutcome::Failed { .. }
            | PaneOutcome::Unfinished { .. } => PaneClusterKind::Other,
        };
        classification.insert(entry.pane_id, kind);
    }

    let comparable_count = completed_count + partial_count;
    let not_compared_count =
        no_integration_count + redacted_count + private_cleared_count + left_or_gone_count;
    // A pane that only gave an exit code matches on that and nothing else: say so.
    let match_word = if partial_count == comparable_count {
        "exit codes match"
    } else {
        "match"
    };
    let outlier_count = outliers.len();
    let no_integration_only =
        comparable_count == 0 && in_progress_count == 0 && no_integration_count > 0;

    let mut badge_text = if in_progress_count > 0 {
        let trackable = comparable_count + in_progress_count;
        format!("Fleet Diff · {comparable_count}/{trackable} done…")
    } else if comparable_count == 0 {
        if no_integration_count > 0 {
            "Fleet Diff · no shell integration".to_string()
        } else if redacted_count > 0 {
            "Fleet Diff · redacted".to_string()
        } else if private_cleared_count > 0 {
            "Fleet Diff · private cleared".to_string()
        } else if unfinished_count > 0 {
            "Fleet Diff · not finished".to_string()
        } else {
            "Fleet Diff · no output".to_string()
        }
    } else if outlier_count == 0 {
        format!("Fleet Diff · {comparable_count}/{comparable_count} {match_word}")
    } else if is_split {
        if clusters.len() >= 2 {
            let mut sizes: Vec<usize> = clusters.iter().map(|c| c.panes.len()).collect();
            sizes.sort_unstable_by(|a, b| b.cmp(a));
            let parts: Vec<String> = sizes.iter().map(usize::to_string).collect();
            format!("Fleet Diff · {} split", parts.join(" vs "))
        } else {
            format!("Fleet Diff · {baseline_count} vs {outlier_count} split")
        }
    } else {
        let word = if outlier_count == 1 {
            "outlier"
        } else {
            "outliers"
        };
        format!(
            "Fleet Diff · {baseline_count}/{comparable_count} {match_word} · {outlier_count} {word}"
        )
    };

    if in_progress_count == 0 && partial_count > 0 && partial_count < comparable_count {
        badge_text.push_str(&format!(" · {partial_count} by exit code only"));
    }
    if comparable_count > 0 && not_compared_count > 0 {
        badge_text.push_str(&format!(" · {not_compared_count} not compared"));
    }
    if unfinished_count > 0 && !badge_text.contains("not finished") {
        badge_text.push_str(&format!(" · {unfinished_count} not finished"));
    }

    RoundAnalysis {
        clusters,
        baseline_cluster,
        baseline_pane,
        baseline_exit_code,
        normalized_by_pane,
        classification,
        outliers,
        summary: RoundSummary {
            badge_text,
            completed_count,
            partial_count,
            comparable_count,
            not_compared_count,
            in_progress_count,
            unfinished_count,
            baseline_count,
            outlier_count,
            is_split,
            has_outliers: outlier_count > 0,
            no_integration_only,
        },
    }
}

/// One line inside a unified diff hunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffLine {
    Context {
        old_line: usize,
        new_line: usize,
        text: String,
    },
    Removed {
        old_line: usize,
        text: String,
    },
    Added {
        new_line: usize,
        text: String,
    },
}

/// One unified diff hunk with 1-based line coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub lines: Vec<DiffLine>,
}

/// Result of [`compute_unified_diff`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffResult {
    pub identical: bool,
    /// `true` when input size or edit distance exceeded Myers bounds and a safe block fallback
    /// was used.
    pub fallback: bool,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

/// Compute a unified diff between `baseline` and `target` using common prefix/suffix trimming and
/// bounded Myers diffing with safe fallback and [`DIFF_CONTEXT_LINES`] context lines.
pub fn compute_unified_diff(baseline: &[String], target: &[String]) -> DiffResult {
    let min_len = baseline.len().min(target.len());
    let mut prefix = 0usize;
    while prefix < min_len && baseline[prefix] == target[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    let rem_a = baseline.len() - prefix;
    let rem_b = target.len() - prefix;
    let max_suffix = rem_a.min(rem_b);
    while suffix < max_suffix
        && baseline[baseline.len() - 1 - suffix] == target[target.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let a_mid = &baseline[prefix..baseline.len() - suffix];
    let b_mid = &target[prefix..target.len() - suffix];

    if a_mid.is_empty() && b_mid.is_empty() {
        return DiffResult {
            identical: true,
            fallback: false,
            hunks: Vec::new(),
        };
    }

    let mid_truncated = a_mid.len() > MAX_DIFF_LINES || b_mid.len() > MAX_DIFF_LINES;
    let (mid_ops, fallback) = if mid_truncated {
        (fallback_ops(a_mid.len(), b_mid.len(), prefix), true)
    } else if let Some(ops) = myers_diff(a_mid, b_mid, prefix) {
        (ops, false)
    } else {
        (fallback_ops(a_mid.len(), b_mid.len(), prefix), true)
    };

    let mut all_ops =
        Vec::with_capacity(prefix + mid_ops.len() + if mid_truncated { 0 } else { suffix });
    for i in 0..prefix {
        all_ops.push(EditOp::Equal(i, i));
    }
    all_ops.extend(mid_ops);
    // When `fallback_ops` truncated `a_mid` or `b_mid`, do NOT append `suffix` Equal ops: doing so
    // would skip omitted lines silently inside a single contiguous hunk.
    if !mid_truncated {
        let a_suf_start = baseline.len() - suffix;
        let b_suf_start = target.len() - suffix;
        for k in 0..suffix {
            all_ops.push(EditOp::Equal(a_suf_start + k, b_suf_start + k));
        }
    }

    let hunks = build_hunks(&all_ops, baseline, target, DIFF_CONTEXT_LINES);
    DiffResult {
        identical: false,
        fallback,
        hunks,
    }
}

fn fallback_ops(a_len: usize, b_len: usize, offset: usize) -> Vec<EditOp> {
    let a_cap = a_len.min(MAX_DIFF_LINES);
    let b_cap = b_len.min(MAX_DIFF_LINES);
    let mut ops = Vec::with_capacity(a_cap + b_cap);
    for i in 0..a_cap {
        ops.push(EditOp::Delete(offset + i));
    }
    for j in 0..b_cap {
        ops.push(EditOp::Insert(offset + j));
    }
    ops
}

fn myers_diff(a: &[String], b: &[String], offset: usize) -> Option<Vec<EditOp>> {
    let n = a.len();
    let m = b.len();
    let max_d = MAX_EDIT_DISTANCE.min(n + m);
    let width = 2 * max_d + 1;
    let center = max_d as isize;
    let mut v = vec![0usize; width];
    let mut trace: Vec<Vec<usize>> = Vec::new();

    let mut found_d: Option<usize> = None;
    'outer: for d in 0..=max_d {
        let d_i = d as isize;
        // Snapshot compactly for slice -d..=d? Storing full `v` up to d is bounded:
        // max_d <= 256 => width <= 513 => at most ~1 MiB worst case.
        trace.push(v.clone());
        let mut k = -d_i;
        while k <= d_i {
            let idx = (k + center) as usize;
            let mut x = if k == -d_i || (k != d_i && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = (x as isize - k) as usize;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x >= n && y >= m {
                found_d = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }

    let d_final = found_d?;
    let mut x = n;
    let mut y = m;
    let mut rev_ops: Vec<EditOp> = Vec::with_capacity(n + m);

    for d in (1..=d_final).rev() {
        let prev_v = &trace[d];
        let k = x as isize - y as isize;
        let d_i = d as isize;
        let idx = (k + center) as usize;
        let prev_k = if k == -d_i || (k != d_i && prev_v[idx - 1] < prev_v[idx + 1]) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = prev_v[(prev_k + center) as usize];
        let prev_y = (prev_x as isize - prev_k) as usize;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            rev_ops.push(EditOp::Equal(offset + x, offset + y));
        }
        if x == prev_x {
            y -= 1;
            rev_ops.push(EditOp::Insert(offset + y));
        } else {
            x -= 1;
            rev_ops.push(EditOp::Delete(offset + x));
        }
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        rev_ops.push(EditOp::Equal(offset + x, offset + y));
    }

    rev_ops.reverse();
    Some(rev_ops)
}

fn build_hunks(
    ops: &[EditOp],
    baseline: &[String],
    target: &[String],
    context: usize,
) -> Vec<DiffHunk> {
    // Collect index ranges [start..end) of non-Equal runs expanded by `context`, then merge.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < ops.len() {
        if !matches!(ops[i], EditOp::Equal(_, _)) {
            let start = i.saturating_sub(context);
            let mut j = i + 1;
            while j < ops.len() && !matches!(ops[j], EditOp::Equal(_, _)) {
                j += 1;
            }
            let end = (j + context).min(ops.len());
            if let Some(last) = ranges.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
            } else {
                ranges.push((start, end));
            }
            i = j;
        } else {
            i += 1;
        }
    }

    let mut hunks = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        let mut lines = Vec::with_capacity(end - start);
        let mut old_start: Option<usize> = None;
        let mut new_start: Option<usize> = None;
        let mut old_count = 0usize;
        let mut new_count = 0usize;

        for &op in &ops[start..end] {
            match op {
                EditOp::Equal(a_idx, b_idx) => {
                    old_start.get_or_insert(a_idx + 1);
                    new_start.get_or_insert(b_idx + 1);
                    old_count += 1;
                    new_count += 1;
                    lines.push(DiffLine::Context {
                        old_line: a_idx + 1,
                        new_line: b_idx + 1,
                        text: baseline[a_idx].clone(),
                    });
                }
                EditOp::Delete(a_idx) => {
                    old_start.get_or_insert(a_idx + 1);
                    old_count += 1;
                    lines.push(DiffLine::Removed {
                        old_line: a_idx + 1,
                        text: baseline[a_idx].clone(),
                    });
                }
                EditOp::Insert(b_idx) => {
                    new_start.get_or_insert(b_idx + 1);
                    new_count += 1;
                    lines.push(DiffLine::Added {
                        new_line: b_idx + 1,
                        text: target[b_idx].clone(),
                    });
                }
            }
        }

        hunks.push(DiffHunk {
            old_start: old_start.unwrap_or(0),
            old_count,
            new_start: new_start.unwrap_or(0),
            new_count,
            lines,
        });
    }
    hunks
}

/// Format a [`DiffResult`] as standard unified diff text suitable for clipboard copy.
pub fn format_unified_diff(baseline_label: &str, target_label: &str, diff: &DiffResult) -> String {
    let base_hdr = display_text(baseline_label, 128);
    let targ_hdr = display_text(target_label, 128);
    let mut out = format!("--- {base_hdr}\n+++ {targ_hdr}\n");
    for hunk in &diff.hunks {
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
        ));
        for line in &hunk.lines {
            match line {
                DiffLine::Context { text, .. } => {
                    out.push(' ');
                    out.push_str(text);
                    out.push('\n');
                }
                DiffLine::Removed { text, .. } => {
                    out.push('-');
                    out.push_str(text);
                    out.push('\n');
                }
                DiffLine::Added { text, .. } => {
                    out.push('+');
                    out.push_str(text);
                    out.push('\n');
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pane(id: PaneId, label: &str, host: Option<&str>, seq: u64, tok: u64) -> PaneInit {
        PaneInit {
            pane_id: id,
            label: label.to_string(),
            host_token: host.map(str::to_string),
            env_badge: None,
            is_private: false,
            session_token: tok,
            mode: CaptureMode::ExactSeq { target_seq: seq },
            target_orphan_seq: 1,
            has_integration: true,
            hidden_at_submit: false,
        }
    }

    fn started(seq: u64) -> FleetMarkEvent {
        FleetMarkEvent::CommandStarted {
            command_seq: seq,
            command: Some("sleep 5".to_string()),
            hidden: false,
            timestamp_ms: 10,
        }
    }

    fn finished(seq: u64) -> FleetMarkEvent {
        FleetMarkEvent::CommandFinished {
            command_seq: seq,
            exit_code: Some(0),
            duration_ms: Some(5),
            output: Some("ok".to_string()),
            truncated: false,
            hidden: false,
        }
    }

    fn open_three(store: &mut FleetDiffStore) -> (PaneId, PaneId, PaneId) {
        let (a, b, c) = (PaneId::alloc(), PaneId::alloc(), PaneId::alloc());
        store.open_round(
            a,
            Scope::Tab,
            "sleep 5",
            1,
            vec![
                mk_pane(a, "a", None, 1, 7),
                mk_pane(b, "b", None, 1, 7),
                mk_pane(c, "c", None, 1, 7),
            ],
        );
        (a, b, c)
    }

    #[test]
    fn freeze_resolves_pending_entries_to_unfinished() {
        let mut store = FleetDiffStore::new();
        let (a, b, c) = open_three(&mut store);
        assert!(store.apply_mark(a, 7, started(1)));
        assert!(store.apply_mark(a, 7, finished(1)));
        // b and c never reported anything (nested shell without OSC 133, say).
        store.freeze_active();
        let round = store.latest_round().unwrap();
        for id in [b, c] {
            let o = &round.pane(id).unwrap().outcome;
            assert!(!o.is_in_progress(), "{o:?}");
        }
        let sum = store.latest_summary_ref().unwrap();
        assert_eq!(sum.in_progress_count, 0);
        assert!(!sum.badge_text.contains("done…"), "{}", sum.badge_text);
    }

    #[test]
    fn running_entry_finishes_after_broadcast_stop() {
        let mut store = FleetDiffStore::new();
        let (a, b, _c) = open_three(&mut store);
        assert!(store.apply_mark(a, 7, started(1)));
        assert!(store.apply_mark(b, 7, started(1)));
        store.freeze_active();
        assert!(store.apply_mark(a, 7, finished(1)));
        assert!(matches!(
            store.latest_round().unwrap().pane(a).unwrap().outcome,
            PaneOutcome::Completed { .. }
        ));
        assert!(!store.apply_mark(b, 99, finished(1)));
        assert!(store.apply_mark(b, 7, finished(1)));
        let sum = store.latest_summary_ref().unwrap();
        assert_eq!(sum.in_progress_count, 0);
        assert!(!sum.badge_text.contains("done…"), "{}", sum.badge_text);
    }

    #[test]
    fn closing_phases_and_reasons() {
        let mut store = FleetDiffStore::new();
        let (a, b, c) = open_three(&mut store);
        assert_eq!(store.latest_round().unwrap().phase, RoundPhase::Open);
        assert!(store.apply_mark(a, 7, started(1)));
        assert!(store.apply_mark(b, 7, started(1)));
        store.freeze_active();
        let round = store.latest_round().unwrap();
        assert_eq!(
            round.phase,
            RoundPhase::Closing(CloseReason::BroadcastStopped)
        );
        assert_eq!(
            round.pane(c).unwrap().outcome,
            PaneOutcome::Unfinished {
                why: UnfinishedReason::BroadcastStopped
            }
        );
        // Running entries still count as in progress, and a start is refused while closing.
        assert_eq!(store.latest_summary_ref().unwrap().in_progress_count, 2);
        assert!(!store.apply_mark(c, 7, started(1)));
        assert!(store.pane_needs_capture(a));
        assert!(!store.pane_needs_capture(c));
        assert!(store.apply_mark(a, 7, finished(1)));
        assert_eq!(
            store.latest_round().unwrap().phase,
            RoundPhase::Closing(CloseReason::BroadcastStopped)
        );
        assert!(store.apply_mark(b, 7, finished(1)));
        let round = store.latest_round().unwrap();
        assert_eq!(round.phase, RoundPhase::Closed);
        assert!(!store.pane_needs_capture(b));
        assert!(!store.apply_mark(b, 7, finished(1)));
        let sum = store.latest_summary_ref().unwrap();
        assert_eq!(sum.unfinished_count, 1);
        assert!(
            sum.badge_text.ends_with("1 not finished"),
            "{}",
            sum.badge_text
        );
    }

    #[test]
    fn new_round_supersedes_running_entries_of_the_old_one() {
        let mut store = FleetDiffStore::new();
        let (a, b, _c) = open_three(&mut store);
        assert!(store.apply_mark(a, 7, started(1)));
        let first = store.latest_round().unwrap().id;
        store.open_round(a, Scope::Tab, "ls", 2, vec![mk_pane(a, "a", None, 2, 7)]);
        let old = store.round_by_id(first).unwrap();
        assert_eq!(old.phase, RoundPhase::Closed);
        let why = PaneOutcome::Unfinished {
            why: UnfinishedReason::Superseded,
        };
        assert_eq!(old.pane(a).unwrap().outcome, why);
        assert_eq!(old.pane(b).unwrap().outcome, why);
        let sum = analyze_round(old, &NormOptions::default()).summary;
        assert_eq!(sum.in_progress_count, 0);
        assert_eq!(sum.unfinished_count, 3);
        assert_eq!(sum.badge_text, "Fleet Diff · not finished");
    }

    #[test]
    fn closing_round_still_resolves_on_disconnect_and_scrubs_private() {
        let mut store = FleetDiffStore::new();
        let (a, b, _c) = open_three(&mut store);
        assert!(store.apply_mark(a, 7, started(1)));
        assert!(store.apply_mark(b, 7, started(1)));
        store.freeze_active();
        assert!(store.handle_pane_ended(a, false));
        assert_eq!(
            store.latest_round().unwrap().pane(a).unwrap().outcome,
            PaneOutcome::Disconnected
        );
        assert_eq!(
            store.latest_round().unwrap().phase,
            RoundPhase::Closing(CloseReason::BroadcastStopped)
        );
        assert!(store.handle_pane_ended(b, true));
        let round = store.latest_round().unwrap();
        assert_eq!(round.pane(b).unwrap().outcome, PaneOutcome::PrivateCleared);
        assert_eq!(round.phase, RoundPhase::Closed);
    }

    #[test]
    fn closing_round_is_not_changed_by_a_later_broadcast_leave() {
        let mut store = FleetDiffStore::new();
        let (a, _b, _c) = open_three(&mut store);
        assert!(store.apply_mark(a, 7, started(1)));
        store.freeze_active();
        assert!(!store.mark_panes_left(&[a]));
        assert!(matches!(
            store.latest_round().unwrap().pane(a).unwrap().outcome,
            PaneOutcome::Running { .. }
        ));
    }

    #[test]
    fn badge_reports_unfinished_in_mixed_cases() {
        // Unfinished next to a finished pane.
        let mut store = FleetDiffStore::new();
        let (a, _b, _c) = open_three(&mut store);
        store.apply_mark(a, 7, started(1));
        store.apply_mark(a, 7, finished(1));
        store.freeze_active();
        let t = store.latest_summary_ref().unwrap().badge_text.clone();
        assert!(t.ends_with("2 not finished"), "{t}");
        // Unfinished next to a pane still running (closing round).
        let mut store = FleetDiffStore::new();
        let (a, b, _c) = open_three(&mut store);
        store.apply_mark(a, 7, started(1));
        store.apply_mark(b, 7, started(1));
        store.apply_mark(b, 7, finished(1));
        store.freeze_active();
        let t = store.latest_summary_ref().unwrap().badge_text.clone();
        assert!(t.contains("done…") && t.ends_with("1 not finished"), "{t}");
        // Unfinished next to a pane without shell integration.
        let mut store = FleetDiffStore::new();
        let (a, b) = (PaneId::alloc(), PaneId::alloc());
        let mut no_int = mk_pane(b, "b", None, 1, 7);
        no_int.has_integration = false;
        store.open_round(
            a,
            Scope::Tab,
            "x",
            1,
            vec![mk_pane(a, "a", None, 1, 7), no_int],
        );
        store.freeze_active();
        let t = store.latest_summary_ref().unwrap().badge_text.clone();
        assert!(
            t.contains("no shell integration") && t.ends_with("1 not finished"),
            "{t}"
        );
        // Redacted next to unfinished.
        let mut store = FleetDiffStore::new();
        let (a, b, _c) = open_three(&mut store);
        store.apply_mark(
            a,
            7,
            FleetMarkEvent::CommandStarted {
                command_seq: 1,
                command: None,
                hidden: true,
                timestamp_ms: 1,
            },
        );
        let _ = b;
        store.freeze_active();
        let t = store.latest_summary_ref().unwrap().badge_text.clone();
        assert!(
            t.contains("redacted") && t.ends_with("2 not finished"),
            "{t}"
        );
    }

    #[test]
    fn sanitize_strips_ansi_csi_osc_controls_bidi_and_expands_tabs() {
        let raw = "\x1b[31mERROR\x1b[0m\t\x1b]0;evil title\x07ok\u{202E}gpj.exe\x07\x00\r\nline2\u{9B}32mgreen";
        let (lines, trunc) = sanitize_output(raw);
        assert!(!trunc);
        assert_eq!(lines, vec!["ERROR    okgpj.exe", "line2green"]);
    }

    #[test]
    fn sanitize_enforces_line_char_line_count_and_byte_caps() {
        // Line char cap
        let long_line = "a".repeat(MAX_LINE_CHARS + 50);
        let (lines, trunc) = sanitize_output(&long_line);
        assert!(trunc);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].chars().count(), MAX_LINE_CHARS);

        // Line count cap
        let many_lines = (0..MAX_OUTPUT_LINES + 10)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (lines, trunc) = sanitize_output(&many_lines);
        assert!(trunc);
        assert_eq!(lines.len(), MAX_OUTPUT_LINES);
        assert_eq!(lines[0], "l0");
        assert_eq!(
            lines[MAX_OUTPUT_LINES - 1],
            format!("l{}", MAX_OUTPUT_LINES - 1)
        );

        // Byte cap
        let huge = format!("{}\n", "x".repeat(2000)).repeat(50);
        let (lines, trunc) = sanitize_output(&huge);
        assert!(trunc);
        let bytes: usize = lines.iter().map(|l| l.len() + 1).sum();
        assert!(bytes <= MAX_OUTPUT_BYTES + 1);
    }

    #[test]
    fn normalize_timestamps_iso_syslog_and_bare_hms() {
        let lines = vec![
            "2026-12-07T14:22:01.123Z started".to_string(),
            "2026-12-07 14:22:01+02:00 ok".to_string(),
            "Dec  7 14:22:01 host sshd: ok".to_string(),
            "at 09:05:33.500 done".to_string(),
            "mac aa:12:34:56:78:bb stays".to_string(),
        ];
        let opts = NormOptions {
            ignore_whitespace: true,
            ignore_timestamps: true,
            ignore_hosts_ips: false,
        };
        let norm = normalize_lines(&lines, &opts, &[]);
        assert_eq!(
            norm,
            vec![
                "<TS> started",
                "<TS> ok",
                "<TS> host sshd: ok",
                "at <TS> done",
                "mac aa:12:34:56:78:bb stays",
            ]
        );
    }

    #[test]
    fn normalize_strict_ipv4_ipv6_and_boundary_checked_hosts() {
        let lines = vec![
            "addr 192.168.1.42:8080 and 999.1.1.1 and 1.2.3.4.5".to_string(),
            "v6 [2001:db8::1]:443 fe80::1: up".to_string(),
            "host web-01.prod and web-010 and myweb-01 and WEB-01:".to_string(),
            "short host ab should not replace ab".to_string(),
        ];
        let opts = NormOptions {
            ignore_whitespace: true,
            ignore_timestamps: false,
            ignore_hosts_ips: true,
        };
        let hosts = vec![
            "web-01".to_string(),
            "web-01.prod".to_string(),
            "ab".to_string(),
        ];
        let norm = normalize_lines(&lines, &opts, &hosts);
        assert_eq!(
            norm,
            vec![
                "addr <IP>:8080 and 999.1.1.1 and 1.2.3.4.5",
                "v6 [<IP>]:443 <IP>: up",
                "host <HOST> and web-010 and myweb-01 and <HOST>:",
                "short host ab should not replace ab",
            ]
        );
    }

    #[test]
    fn normalize_whitespace_collapses_and_strips_trailing_blanks() {
        let lines = vec![
            "  hello   world  ".to_string(),
            "".to_string(),
            "  second\tline ".to_string(),
            "   ".to_string(),
            "".to_string(),
        ];
        let norm = normalize_lines(&lines, &NormOptions::default(), &[]);
        assert_eq!(norm, vec!["hello world", "", "second line"]);

        let exact = normalize_lines(
            &lines,
            &NormOptions {
                ignore_whitespace: false,
                ignore_timestamps: false,
                ignore_hosts_ips: false,
            },
            &[],
        );
        assert_eq!(exact.len(), 5);
    }

    #[test]
    fn clustering_majority_and_tie_breakers() {
        let p = [
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
        ];
        let mut store = FleetDiffStore::new();
        let inits = vec![
            mk_pane(p[0], "h0", Some("h0"), 1, 10),
            mk_pane(p[1], "h1", Some("h1"), 1, 11),
            mk_pane(p[2], "h2", Some("h2"), 1, 12),
            mk_pane(p[3], "h3", Some("h3"), 1, 13),
        ];
        store.open_round(p[1], Scope::Tab, "uptime", 100, inits);

        // 2/4 done progress badge
        store.apply_mark(
            p[0],
            10,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(12),
                output: Some("ok\n".into()),
                truncated: false,
                hidden: false,
            },
        );
        store.apply_mark(
            p[1],
            11,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(15),
                output: Some("ok\n".into()),
                truncated: false,
                hidden: false,
            },
        );
        let a = store.latest_analysis().expect("analysis");
        assert_eq!(a.summary.badge_text, "Fleet Diff · 2/4 done…");

        // Complete p2 (same) and p3 (outlier)
        store.apply_mark(
            p[2],
            12,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(11),
                output: Some("ok  \n".into()),
                truncated: false,
                hidden: false,
            },
        );
        store.apply_mark(
            p[3],
            13,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(1),
                duration_ms: Some(20),
                output: Some("fail\n".into()),
                truncated: false,
                hidden: false,
            },
        );
        let a = store.latest_analysis().expect("analysis");
        assert_eq!(a.summary.badge_text, "Fleet Diff · 3/4 match · 1 outlier");
        assert_eq!(a.baseline_pane, Some(p[1])); // source_pane inside majority cluster
        assert!(a.outliers.contains(&p[3]));
        assert_eq!(a.outliers.len(), 1);
    }

    #[test]
    fn tie_breakers_prefer_exit_zero_then_source_pane_then_lowest_index() {
        let p = [PaneId::alloc(), PaneId::alloc()];

        // Tie 1 vs 1: exit_code == Some(0) wins over Some(1) even if source_pane failed.
        let mut store = FleetDiffStore::new();
        store.open_round(
            p[0],
            Scope::Tab,
            "cmd",
            1,
            vec![
                mk_pane(p[0], "a", None, 1, 1),
                mk_pane(p[1], "b", None, 1, 2),
            ],
        );
        store.apply_mark(
            p[0],
            1,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(1),
                duration_ms: None,
                output: Some("err".into()),
                truncated: false,
                hidden: false,
            },
        );
        store.apply_mark(
            p[1],
            2,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: None,
                output: Some("ok".into()),
                truncated: false,
                hidden: false,
            },
        );
        let a = store.latest_analysis().expect("analysis");
        assert_eq!(a.baseline_pane, Some(p[1]));
        assert_eq!(a.summary.badge_text, "Fleet Diff · 1 vs 1 split");

        // Tie 1 vs 1 both exit 0: source_pane (p[1]) wins over lower index p[0].
        let mut store2 = FleetDiffStore::new();
        store2.open_round(
            p[1],
            Scope::Tab,
            "cmd",
            1,
            vec![
                mk_pane(p[0], "a", None, 1, 1),
                mk_pane(p[1], "b", None, 1, 2),
            ],
        );
        store2.apply_mark(
            p[0],
            1,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: None,
                output: Some("v1".into()),
                truncated: false,
                hidden: false,
            },
        );
        store2.apply_mark(
            p[1],
            2,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: None,
                output: Some("v2".into()),
                truncated: false,
                hidden: false,
            },
        );
        let a2 = store2.latest_analysis().expect("analysis");
        assert_eq!(a2.baseline_pane, Some(p[1]));
        assert!(a2.outliers.contains(&p[0]));
    }

    #[test]
    fn partial_integration_no_integration_redacted_and_private_cleared() {
        let p = [
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
        ];
        let mut store = FleetDiffStore::new();
        let mut p4 = mk_pane(p[4], "priv", Some("secret.internal"), 1, 14);
        p4.is_private = true;
        let mut p2 = mk_pane(p[2], "noint", None, 1, 12);
        p2.has_integration = false;
        let mut p3 = mk_pane(p[3], "hidden", None, 1, 13);
        p3.hidden_at_submit = true;

        store.open_round(
            p[0],
            Scope::All,
            "check",
            100,
            vec![
                mk_pane(p[0], "full", None, 1, 10),
                mk_pane(p[1], "partial", None, 1, 11),
                p2,
                p3,
                p4,
            ],
        );
        store.apply_mark(
            p[0],
            10,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(5),
                output: Some("ok".into()),
                truncated: false,
                hidden: false,
            },
        );
        store.apply_mark(
            p[1],
            11,
            FleetMarkEvent::OrphanCommandEnd {
                orphan_seq: 1,
                exit_code: Some(2),
                hidden: false,
            },
        );
        store.apply_mark(
            p[4],
            14,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(5),
                output: Some("ok".into()),
                truncated: false,
                hidden: false,
            },
        );
        // Scrub private pane p[4] on close
        assert!(store.handle_pane_ended(p[4], true));
        let r = store.latest_round().expect("round");
        assert_eq!(r.pane(p[4]).unwrap().outcome, PaneOutcome::PrivateCleared);
        assert_eq!(r.pane(p[4]).unwrap().host_token, None);

        let a = store.latest_analysis().expect("analysis");
        // Comparable = p[0] (Completed) + p[1] (PartialIntegration exit mismatch).
        // p[2] (NoIntegration), p[3] (RedactedHidden), p[4] (PrivateCleared) excluded from denominator.
        assert_eq!(a.summary.comparable_count, 2);
        assert_eq!(a.summary.outlier_count, 1);
        assert_eq!(
            a.classification.get(&p[1]),
            Some(&PaneClusterKind::ExitCodeOutlier)
        );
        assert_eq!(a.clusters.len(), 1); // PartialIntegration did not pollute output clusters.
        assert!(a.outliers.contains(&p[1]));
    }

    #[test]
    fn no_integration_badge_is_honest() {
        let p = [PaneId::alloc(), PaneId::alloc()];
        let mut store = FleetDiffStore::new();
        let mut p0 = mk_pane(p[0], "a", None, 1, 1);
        p0.has_integration = false;
        let mut p1 = mk_pane(p[1], "b", None, 1, 2);
        p1.has_integration = false;
        store.open_round(p[0], Scope::Tab, "ls", 1, vec![p0, p1]);
        let a = store.latest_analysis().expect("analysis");
        assert_eq!(a.summary.badge_text, "Fleet Diff · no shell integration");
        assert!(a.summary.no_integration_only);
    }

    #[test]
    fn myers_diff_unified_export_and_fallback() {
        let base: Vec<String> = vec!["a", "b", "c", "d", "e", "f", "g", "h"]
            .into_iter()
            .map(String::from)
            .collect();
        let targ: Vec<String> = vec!["a", "b", "c", "X", "e", "f", "g", "h", "i"]
            .into_iter()
            .map(String::from)
            .collect();

        let d = compute_unified_diff(&base, &targ);
        assert!(!d.identical);
        assert!(!d.fallback);
        assert!(!d.hunks.is_empty());
        let txt = format_unified_diff("majority", "web-03", &d);
        assert!(txt.starts_with("--- majority\n+++ web-03\n@@ "));
        assert!(txt.contains("-d\n+X\n"));
        assert!(txt.contains("+i\n"));

        // Identical
        let same = compute_unified_diff(&base, &base);
        assert!(same.identical);
        assert!(same.hunks.is_empty());

        // Fallback when exceeding MAX_DIFF_LINES
        let big_a: Vec<String> = (0..MAX_DIFF_LINES + 50).map(|i| format!("a{i}")).collect();
        let big_b: Vec<String> = (0..MAX_DIFF_LINES + 50).map(|i| format!("b{i}")).collect();
        let fb = compute_unified_diff(&big_a, &big_b);
        assert!(!fb.identical);
        assert!(fb.fallback);
        assert_eq!(fb.hunks.len(), 1);

        // Fallback when within MAX_DIFF_LINES but exceeding MAX_EDIT_DISTANCE
        let ed_a: Vec<String> = (0..200).map(|i| format!("left-{i}")).collect();
        let ed_b: Vec<String> = (0..200).map(|i| format!("right-{i}")).collect();
        let fb2 = compute_unified_diff(&ed_a, &ed_b);
        assert!(!fb2.identical);
        assert!(fb2.fallback);
        assert_eq!(fb2.hunks.len(), 1);
    }

    #[test]
    fn split_2_vs_2_all_match_and_baseline_override() {
        let p = [
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
        ];
        let mut store = FleetDiffStore::new();
        let round_id = store.open_round(
            p[0],
            Scope::Tab,
            "uname -r",
            10,
            vec![
                mk_pane(p[0], "w0", None, 1, 1),
                mk_pane(p[1], "w1", None, 1, 2),
                mk_pane(p[2], "w2", None, 1, 3),
                mk_pane(p[3], "w3", None, 1, 4),
            ],
        );
        for (idx, (&pid, out)) in p.iter().zip(["6.1", "6.1", "6.6", "6.6"]).enumerate() {
            store.apply_mark(
                pid,
                idx as u64 + 1,
                FleetMarkEvent::CommandFinished {
                    command_seq: 1,
                    exit_code: Some(0),
                    duration_ms: Some(4),
                    output: Some(out.into()),
                    truncated: false,
                    hidden: false,
                },
            );
        }
        let a = store.latest_analysis().expect("analysis");
        assert_eq!(a.summary.badge_text, "Fleet Diff · 2 vs 2 split");
        assert!(a.summary.is_split);
        assert_eq!(a.baseline_pane, Some(p[0]));

        // Explicit baseline_override switches baseline to p[2] and clears split flag.
        assert!(store.set_baseline_override(round_id, Some(p[2])));
        let a_ovr = store.latest_analysis().expect("analysis");
        assert_eq!(a_ovr.baseline_pane, Some(p[2]));
        assert!(!a_ovr.summary.is_split);
        assert!(a_ovr.outliers.contains(&p[0]));
        assert!(a_ovr.outliers.contains(&p[1]));
        assert!(!a_ovr.outliers.contains(&p[2]));
        assert!(!a_ovr.outliers.contains(&p[3]));

        // A toggle is decided on the round as it is: twice on the same pane sets, then clears
        // (two clicks drawn from one frame cannot both "set"), another pane replaces it.
        assert!(store.toggle_baseline_override(round_id, p[2]));
        assert_eq!(store.latest_analysis().unwrap().baseline_pane, Some(p[0]));
        assert!(store.toggle_baseline_override(round_id, p[2]));
        assert_eq!(store.latest_analysis().unwrap().baseline_pane, Some(p[2]));
        assert!(store.toggle_baseline_override(round_id, p[3]));
        assert_eq!(store.latest_analysis().unwrap().baseline_pane, Some(p[3]));

        // 4/4 match round
        store.open_round(
            p[0],
            Scope::Tab,
            "true",
            20,
            vec![
                mk_pane(p[0], "w0", None, 2, 1),
                mk_pane(p[1], "w1", None, 2, 2),
                mk_pane(p[2], "w2", None, 2, 3),
                mk_pane(p[3], "w3", None, 2, 4),
            ],
        );
        for (idx, &pid) in p.iter().enumerate() {
            store.apply_mark(
                pid,
                idx as u64 + 1,
                FleetMarkEvent::CommandFinished {
                    command_seq: 2,
                    exit_code: Some(0),
                    duration_ms: Some(1),
                    output: Some("same".into()),
                    truncated: false,
                    hidden: false,
                },
            );
        }
        let a_all = store.latest_analysis().expect("analysis");
        assert_eq!(a_all.summary.badge_text, "Fleet Diff · 4/4 match");
        assert!(a_all.outliers.is_empty());
    }

    #[test]
    fn badge_names_panes_not_compared_and_exit_code_only_matches() {
        let p = [PaneId::alloc(), PaneId::alloc(), PaneId::alloc()];
        let mut store = FleetDiffStore::new();
        store.open_round(
            p[0],
            Scope::Tab,
            "true",
            1,
            vec![
                mk_pane(p[0], "a", None, 1, 1),
                mk_pane(p[1], "b", None, 1, 2),
                mk_pane(p[2], "c", None, 1, 3),
            ],
        );
        assert!(store.apply_mark(p[0], 1, finished(1)));
        assert!(store.apply_mark(p[1], 2, finished(1)));
        assert!(store.mark_panes_left(&[p[2]]));
        let a = store.latest_analysis().expect("analysis");
        assert_eq!(a.summary.not_compared_count, 1);
        assert_eq!(
            a.summary.badge_text,
            "Fleet Diff \u{b7} 2/2 match \u{b7} 1 not compared"
        );

        // Exit codes only: no pane gave output to compare.
        let q = [PaneId::alloc(), PaneId::alloc()];
        let mut store = FleetDiffStore::new();
        store.open_round(
            q[0],
            Scope::Tab,
            "true",
            1,
            vec![
                mk_pane(q[0], "a", None, 1, 1),
                mk_pane(q[1], "b", None, 1, 2),
            ],
        );
        for (i, &pid) in q.iter().enumerate() {
            assert!(store.apply_mark(
                pid,
                i as u64 + 1,
                FleetMarkEvent::OrphanCommandEnd {
                    orphan_seq: 1,
                    exit_code: Some(0),
                    hidden: false,
                }
            ));
        }
        let a = store.latest_analysis().expect("analysis");
        assert_eq!(
            a.summary.badge_text,
            "Fleet Diff \u{b7} 2/2 exit codes match"
        );

        // Mixed: one pane compared output, one only exit code.
        let r = [PaneId::alloc(), PaneId::alloc()];
        let mut store = FleetDiffStore::new();
        store.open_round(
            r[0],
            Scope::Tab,
            "true",
            1,
            vec![
                mk_pane(r[0], "a", None, 1, 1),
                mk_pane(r[1], "b", None, 1, 2),
            ],
        );
        assert!(store.apply_mark(r[0], 1, finished(1)));
        assert!(store.apply_mark(
            r[1],
            2,
            FleetMarkEvent::OrphanCommandEnd {
                orphan_seq: 1,
                exit_code: Some(0),
                hidden: false,
            }
        ));
        let a = store.latest_analysis().expect("analysis");
        assert_eq!(
            a.summary.badge_text,
            "Fleet Diff \u{b7} 2/2 match \u{b7} 1 by exit code only"
        );
    }

    #[test]
    fn multiline_mode_left_broadcast_and_disconnected_handling() {
        let p = [PaneId::alloc(), PaneId::alloc(), PaneId::alloc()];
        let mut store = FleetDiffStore::new();
        let mut m0 = mk_pane(p[0], "a", None, 5, 10);
        m0.mode = CaptureMode::MultiLine { min_seq: 5 };
        let mut m1 = mk_pane(p[1], "b", None, 5, 11);
        m1.mode = CaptureMode::MultiLine { min_seq: 5 };
        let mut m2 = mk_pane(p[2], "c", None, 5, 12);
        m2.mode = CaptureMode::MultiLine { min_seq: 5 };
        store.open_round(p[0], Scope::Tab, "cmd1; cmd2", 1, vec![m0, m1, m2]);

        // Seq 4 (< min_seq) ignored
        assert!(!store.apply_mark(
            p[0],
            10,
            FleetMarkEvent::CommandFinished {
                command_seq: 4,
                exit_code: Some(0),
                duration_ms: None,
                output: Some("old".into()),
                truncated: false,
                hidden: false,
            }
        ));
        // Seq 5 then seq 6 both accepted, latest wins
        assert!(store.apply_mark(
            p[0],
            10,
            FleetMarkEvent::CommandFinished {
                command_seq: 5,
                exit_code: Some(0),
                duration_ms: None,
                output: Some("step1".into()),
                truncated: false,
                hidden: false,
            }
        ));
        assert!(store.apply_mark(
            p[0],
            10,
            FleetMarkEvent::CommandFinished {
                command_seq: 6,
                exit_code: Some(0),
                duration_ms: None,
                output: Some("step2".into()),
                truncated: false,
                hidden: false,
            }
        ));
        assert!(store.mark_panes_left(&[p[1]]));
        assert!(store.handle_pane_ended(p[2], false));

        let r = store.latest_round().expect("round");
        assert_eq!(r.pane(p[1]).unwrap().outcome, PaneOutcome::LeftBroadcast);
        assert_eq!(r.pane(p[2]).unwrap().outcome, PaneOutcome::Disconnected);
        let a = store.latest_analysis().expect("analysis");
        assert_eq!(a.summary.comparable_count, 1);
        assert_eq!(
            a.summary.badge_text,
            "Fleet Diff · 1/1 match · 2 not compared"
        );
    }

    #[test]
    fn max_rounds_eviction_and_session_token_rejection() {
        let p0 = PaneId::alloc();
        let p1 = PaneId::alloc();
        let mut store = FleetDiffStore::new();
        for i in 0..(MAX_ROUNDS + 5) {
            store.open_round(
                p0,
                Scope::Tab,
                &format!("cmd-{i}"),
                i as u64,
                vec![
                    mk_pane(p0, "a", None, i as u64 + 1, 100),
                    mk_pane(p1, "b", None, i as u64 + 1, 200),
                ],
            );
        }
        assert_eq!(store.len(), MAX_ROUNDS);
        assert_eq!(store.rounds().front().unwrap().command_label, "cmd-5");
        assert_eq!(
            store.latest_round().unwrap().command_label,
            format!("cmd-{}", MAX_ROUNDS + 4)
        );

        // Wrong session_token is rejected.
        let last_seq = (MAX_ROUNDS + 5) as u64;
        assert!(!store.apply_mark(
            p0,
            999,
            FleetMarkEvent::CommandFinished {
                command_seq: last_seq,
                exit_code: Some(0),
                duration_ms: Some(1),
                output: Some("spoofed".into()),
                truncated: false,
                hidden: false,
            }
        ));
        assert_eq!(
            store.latest_round().unwrap().pane(p0).unwrap().outcome,
            PaneOutcome::Pending
        );
    }

    #[test]
    fn orphan_command_end_seq_prevents_replay_into_next_round_and_multiline_never_regresses() {
        let p0 = PaneId::alloc();
        let p1 = PaneId::alloc();
        let mut store = FleetDiffStore::new();

        // Round 1: p0 gets OrphanCommandEnd(orphan_seq=1, exit=1) and p1 gets hidden OrphanCommandEnd(orphan_seq=1).
        store.open_round(
            p0,
            Scope::Tab,
            "r1",
            1,
            vec![
                mk_pane(p0, "ps1", None, 1, 10),
                mk_pane(p1, "ps2", None, 1, 20),
            ],
        );
        assert!(store.apply_mark(
            p0,
            10,
            FleetMarkEvent::OrphanCommandEnd {
                orphan_seq: 1,
                exit_code: Some(1),
                hidden: false,
            }
        ));
        assert!(store.apply_mark(
            p1,
            20,
            FleetMarkEvent::OrphanCommandEnd {
                orphan_seq: 1,
                exit_code: Some(0),
                hidden: true,
            }
        ));
        assert_eq!(
            store.latest_round().unwrap().pane(p0).unwrap().outcome,
            PaneOutcome::PartialIntegration { exit_code: Some(1) }
        );
        assert_eq!(
            store.latest_round().unwrap().pane(p1).unwrap().outcome,
            PaneOutcome::RedactedHidden
        );

        // Round 2: target_orphan_seq = 2. Replaying Round 1's orphan_seq=1 MUST be rejected!
        let mut r2_p0 = mk_pane(p0, "ps1", None, 1, 10);
        r2_p0.target_orphan_seq = 2;
        let mut r2_p1 = mk_pane(p1, "ps2", None, 1, 20);
        r2_p1.target_orphan_seq = 2;
        store.open_round(p0, Scope::Tab, "r2", 2, vec![r2_p0, r2_p1]);

        assert!(!store.apply_mark(
            p0,
            10,
            FleetMarkEvent::OrphanCommandEnd {
                orphan_seq: 1,
                exit_code: Some(1),
                hidden: false,
            }
        ));
        assert!(!store.apply_mark(
            p1,
            20,
            FleetMarkEvent::OrphanCommandEnd {
                orphan_seq: 1,
                exit_code: Some(0),
                hidden: true,
            }
        ));
        assert_eq!(
            store.latest_round().unwrap().pane(p0).unwrap().outcome,
            PaneOutcome::Pending
        );
        assert_eq!(
            store.latest_round().unwrap().pane(p1).unwrap().outcome,
            PaneOutcome::Pending
        );
        // Round 2's own orphan_seq=2 succeeds cleanly.
        assert!(store.apply_mark(
            p0,
            10,
            FleetMarkEvent::OrphanCommandEnd {
                orphan_seq: 2,
                exit_code: Some(0),
                hidden: false,
            }
        ));
        assert!(store.apply_mark(
            p1,
            20,
            FleetMarkEvent::OrphanCommandEnd {
                orphan_seq: 2,
                exit_code: Some(0),
                hidden: false,
            }
        ));
        assert_eq!(
            store.latest_round().unwrap().pane(p1).unwrap().outcome,
            PaneOutcome::PartialIntegration { exit_code: Some(0) }
        );

        // MultiLine replay of CommandStarted(seq=5) after CommandFinished(seq=5) must NOT regress!
        let mut ml = mk_pane(p0, "ml", None, 5, 10);
        ml.mode = CaptureMode::MultiLine { min_seq: 5 };
        store.open_round(p0, Scope::Tab, "ml", 3, vec![ml]);
        assert!(store.apply_mark(
            p0,
            10,
            FleetMarkEvent::CommandFinished {
                command_seq: 5,
                exit_code: Some(0),
                duration_ms: Some(2),
                output: Some("done".into()),
                truncated: false,
                hidden: false,
            }
        ));
        assert!(!store.apply_mark(
            p0,
            10,
            FleetMarkEvent::CommandStarted {
                command_seq: 5,
                command: Some("ml".into()),
                hidden: false,
                timestamp_ms: 10,
            }
        ));
        assert!(matches!(
            store.latest_round().unwrap().pane(p0).unwrap().outcome,
            PaneOutcome::Completed { command_seq: 5, .. }
        ));
    }

    #[test]
    fn private_source_suppresses_command_label_and_scrubs_label_on_close() {
        let p0 = PaneId::alloc();
        let p1 = PaneId::alloc();
        let mut store = FleetDiffStore::new();
        let mut priv_src = mk_pane(
            p0,
            "secret@prod-db.internal",
            Some("prod-db.internal"),
            1,
            1,
        );
        priv_src.is_private = true;
        store.open_round(
            p0,
            Scope::Tab,
            "cat /etc/shadow",
            1,
            vec![priv_src, mk_pane(p1, "web-01", Some("web-01"), 1, 2)],
        );
        // Source is private -> command_label suppressed from the start.
        assert!(store.latest_round().unwrap().command_label.is_empty());
        assert!(store.handle_pane_ended(p0, true));
        let entry = store.latest_round().unwrap().pane(p0).unwrap();
        assert_eq!(entry.outcome, PaneOutcome::PrivateCleared);
        assert_eq!(entry.label, "Private session");
        assert_eq!(entry.host_token, None);
    }

    #[test]
    fn sanitize_output_drops_trailing_control_or_bidi_without_phantom_line_and_c1_strings() {
        assert_eq!(sanitize_output("ok\n\x07"), (vec!["ok".to_string()], false));
        assert_eq!(
            sanitize_output("ok\n\u{200B}"),
            (vec!["ok".to_string()], false)
        );
        // 8-bit DCS/APC string introducers stripped cleanly
        assert_eq!(
            sanitize_output("a\u{90}dcs-payload\u{9C}b\u{9F}apc\x1b\\c"),
            (vec!["abc".to_string()], false)
        );
        // Unclosed ESC intermediate stops before newline
        assert_eq!(
            sanitize_output("a\x1b \nb"),
            (vec!["a".to_string(), "b".to_string()], false)
        );
    }

    #[test]
    fn diff_fallback_preserves_line_continuity_and_split_badge_includes_all_clusters() {
        // Truncated fallback with non-empty common suffix must not create a line-number jump.
        let mut a: Vec<String> = vec!["hdr".into()];
        let mut b: Vec<String> = vec!["hdr".into()];
        for i in 0..(MAX_DIFF_LINES + 30) {
            a.push(format!("a-{i}"));
            b.push(format!("b-{i}"));
        }
        a.push("tail".into());
        b.push("tail".into());

        let diff = compute_unified_diff(&a, &b);
        assert!(diff.fallback);
        assert_eq!(diff.hunks.len(), 1);
        let h = &diff.hunks[0];
        let mut prev_old = None;
        let mut prev_new = None;
        for line in &h.lines {
            match line {
                DiffLine::Context {
                    old_line, new_line, ..
                } => {
                    if let Some(p) = prev_old {
                        assert_eq!(*old_line, p + 1, "old_line gap in fallback hunk");
                    }
                    if let Some(p) = prev_new {
                        assert_eq!(*new_line, p + 1, "new_line gap in fallback hunk");
                    }
                    prev_old = Some(*old_line);
                    prev_new = Some(*new_line);
                }
                DiffLine::Removed { old_line, .. } => {
                    if let Some(p) = prev_old {
                        assert_eq!(*old_line, p + 1, "old_line gap in fallback hunk");
                    }
                    prev_old = Some(*old_line);
                }
                DiffLine::Added { new_line, .. } => {
                    if let Some(p) = prev_new {
                        assert_eq!(*new_line, p + 1, "new_line gap in fallback hunk");
                    }
                    prev_new = Some(*new_line);
                }
            }
        }

        // 2 vs 2 vs 1 split badge includes minority cluster size.
        let p = [
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
        ];
        let mut store = FleetDiffStore::new();
        store.open_round(
            p[0],
            Scope::Tab,
            "uname",
            1,
            p.iter()
                .enumerate()
                .map(|(i, &id)| mk_pane(id, &format!("h{i}"), None, 1, i as u64 + 1))
                .collect(),
        );
        for (i, (&id, out)) in p.iter().zip(["a", "a", "b", "b", "c"]).enumerate() {
            store.apply_mark(
                id,
                i as u64 + 1,
                FleetMarkEvent::CommandFinished {
                    command_seq: 1,
                    exit_code: Some(0),
                    duration_ms: Some(1),
                    output: Some(out.into()),
                    truncated: false,
                    hidden: false,
                },
            );
        }
        assert_eq!(
            store.latest_summary_ref().unwrap().badge_text,
            "Fleet Diff · 2 vs 2 vs 1 split"
        );
    }

    #[test]
    fn evicted_output_none_becomes_partial_integration_not_empty_match() {
        let p0 = PaneId::alloc();
        let p1 = PaneId::alloc();
        let mut store = FleetDiffStore::new();
        store.open_round(
            p0,
            Scope::Tab,
            "dump",
            1,
            vec![
                mk_pane(p0, "empty", None, 1, 1),
                mk_pane(p1, "evicted", None, 1, 2),
            ],
        );
        store.apply_mark(
            p0,
            1,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(1),
                output: Some(String::new()),
                truncated: false,
                hidden: false,
            },
        );
        store.apply_mark(
            p1,
            2,
            FleetMarkEvent::CommandFinished {
                command_seq: 1,
                exit_code: Some(0),
                duration_ms: Some(10),
                output: None,
                truncated: false,
                hidden: false,
            },
        );
        assert_eq!(
            store.latest_round().unwrap().pane(p1).unwrap().outcome,
            PaneOutcome::PartialIntegration { exit_code: Some(0) }
        );
        // Only p0 is in full-output clusters; p1 did not falsely cluster as empty output.
        assert_eq!(store.latest_analysis_ref().unwrap().clusters.len(), 1);
    }
}
