//! The multi-host runner's model, without gpui: which bookmarks are listed and selected, which
//! hosts a run may touch (Watch only, Production, the command firewall), how the results compare
//! (Fleet Diff) and what an export holds. The store and network half is `multi_runner_connect`,
//! the dialog `multi_runner_ui`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use nekoterm_core::ssh::{HostExecOutcome, HostExecStatus, MAX_TARGETS_PER_RUN, SshShareKey};
use nekoterm_store::model::{BookmarkSummary, Group};
use nekoterm_store::{env_label, profiles::Profile};

use crate::ui::fleet_diff::{
    FinishedPane, FleetRound, NormOptions, PaneOutcome, analyze_round_with, compute_unified_diff,
    format_unified_diff, normalize_lines, sanitize_output,
};

// ------------------------------------------------------------------ the bookmark list

/// One SSH bookmark as the picker lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRow {
    pub id: String,
    pub title: String,
    pub host: String,
    /// The bookmark's own port, for matching open panes.
    pub port: u16,
    pub username: String,
    pub tags: Vec<String>,
    pub group_id: Option<String>,
    /// "Work / Web": the folder names from the top.
    pub group_path: String,
    pub env_id: Option<String>,
    pub env_name: Option<String>,
}

impl HostRow {
    pub fn is_prod(&self) -> bool {
        self.env_id.as_deref() == Some(env_label::PRODUCTION)
    }
}

/// The folder ids from `start` up to the top. A loop in the hierarchy ends the walk.
fn ancestors<'a>(groups: &'a [Group], start: Option<&'a str>) -> Vec<&'a Group> {
    let mut out: Vec<&Group> = Vec::new();
    let mut cur = start;
    while let Some(id) = cur {
        if out.iter().any(|g| g.id == id) {
            break;
        }
        let Some(g) = groups.iter().find(|g| g.id == id) else {
            break;
        };
        out.push(g);
        cur = g.parent_id.as_deref();
    }
    out
}

/// The environment label of a saved host: its own, else the nearest folder's, else its profile's.
pub fn env_of<'a>(
    labels: &'a [env_label::EnvLabel],
    own: Option<&str>,
    group_id: Option<&str>,
    profile_id: Option<&str>,
    groups: &[Group],
    profiles: &[Profile],
) -> Option<&'a env_label::EnvLabel> {
    let mut candidates: Vec<Option<&str>> = vec![own];
    for g in ancestors(groups, group_id) {
        candidates.push(env_label::of_extra(&g.extra));
    }
    candidates.push(
        profile_id
            .and_then(|pid| profiles.iter().find(|p| p.id == pid))
            .and_then(|p| p.values.get(env_label::PROFILE_KEY))
            .and_then(|v| v.as_str()),
    );
    env_label::resolve(labels, candidates)
}

/// The SSH bookmarks of `summaries`, in their order.
pub fn host_rows(
    summaries: &[BookmarkSummary],
    groups: &[Group],
    labels: &[env_label::EnvLabel],
    profiles: &[Profile],
    ports: &HashMap<String, u16>,
) -> Vec<HostRow> {
    summaries
        .iter()
        .filter(|s| s.kind == "ssh")
        .map(|s| {
            let env = env_of(
                labels,
                s.env_label.as_deref(),
                s.group_id.as_deref(),
                s.profile_id.as_deref(),
                groups,
                profiles,
            );
            let mut path: Vec<&str> = ancestors(groups, s.group_id.as_deref())
                .iter()
                .map(|g| g.name.as_str())
                .collect();
            path.reverse();
            HostRow {
                id: s.id.clone(),
                title: s.title.clone(),
                host: s.host.clone(),
                port: ports.get(&s.id).copied().unwrap_or(0),
                username: s.username.clone(),
                tags: s.tags.clone(),
                group_id: s.group_id.clone(),
                group_path: path.join(" / "),
                env_id: env.map(|l| l.id.clone()),
                env_name: env.map(|l| l.name.clone()),
            }
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub text: String,
    /// A folder; sub-folders count.
    pub group: Option<String>,
    pub env: Option<String>,
    pub tag: Option<String>,
}

/// The indexes of `rows` the filter shows.
pub fn filter_rows(rows: &[HostRow], groups: &[Group], f: &Filter) -> Vec<usize> {
    let words: Vec<String> = f.text.split_whitespace().map(str::to_lowercase).collect();
    rows.iter()
        .enumerate()
        .filter(|(_, r)| {
            let hay = format!(
                "{} {} {} {} {}",
                r.title,
                r.host,
                r.username,
                r.tags.join(" "),
                r.group_path
            )
            .to_lowercase();
            words.iter().all(|w| hay.contains(w))
                && f.group.as_deref().is_none_or(|want| {
                    ancestors(groups, r.group_id.as_deref())
                        .iter()
                        .any(|g| g.id == want)
                })
                && f.env
                    .as_deref()
                    .is_none_or(|want| r.env_id.as_deref() == Some(want))
                && f.tag
                    .as_deref()
                    .is_none_or(|want| r.tags.iter().any(|t| t == want))
        })
        .map(|(i, _)| i)
        .collect()
}

/// The chosen bookmarks, never more than one run takes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection(BTreeSet<String>);

impl Selection {
    pub fn contains(&self, id: &str) -> bool {
        self.0.contains(id)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Add `id`; false when the run is full.
    pub fn add(&mut self, id: &str) -> bool {
        if self.0.contains(id) {
            return true;
        }
        if self.0.len() >= MAX_TARGETS_PER_RUN {
            return false;
        }
        self.0.insert(id.to_string())
    }

    /// False when `id` could not be added (the run is full).
    pub fn toggle(&mut self, id: &str) -> bool {
        self.0.remove(id) || self.add(id)
    }

    /// Add every shown row that is not `skip`ped; false when some did not fit.
    pub fn select_shown(
        &mut self,
        rows: &[HostRow],
        shown: &[usize],
        skip: &HashSet<String>,
    ) -> bool {
        let mut all = true;
        for r in shown.iter().filter_map(|i| rows.get(*i)) {
            if !skip.contains(&r.id) {
                all &= self.add(&r.id);
            }
        }
        all
    }

    /// Keep only ids that are still listed.
    pub fn retain_listed(&mut self, rows: &[HostRow]) {
        self.0.retain(|id| rows.iter().any(|r| &r.id == id));
    }

    /// The chosen ids as the host list has them: the order of the question, the run, the
    /// results and the exports.
    pub fn in_order(&self, rows: &[HostRow]) -> Vec<String> {
        rows.iter()
            .filter(|r| self.0.contains(&r.id))
            .map(|r| r.id.clone())
            .collect()
    }
}

/// The hosts "Retry failed" selects: those that ended in an error, a time-out, a signal or a
/// non-zero exit. A cancelled host was stopped on purpose and is not retried.
pub fn retry_ids(outcomes: &[(String, HostExecStatus)]) -> Vec<String> {
    outcomes
        .iter()
        .filter(|(_, s)| s.is_failed() && !matches!(s, HostExecStatus::Cancelled))
        .map(|(id, _)| id.clone())
        .take(MAX_TARGETS_PER_RUN)
        .collect()
}

// ------------------------------------------------------------------ safety

/// One host as confirmed: what it resolved to then. Every later check compares against this.
#[derive(Clone, PartialEq, Eq)]
pub struct PlannedHost {
    pub id: String,
    pub label: String,
    /// `user@host:port` for the screen and exports.
    pub destination: String,
    /// The resolved host name or address and port, for matching open panes.
    pub host: String,
    pub port: u16,
    /// The whole transport identity (route, host key policy, known_hosts, ...).
    pub route: Option<SshShareKey>,
    /// `binding_trust`'s fingerprint of the bookmark and its jump bookmarks.
    pub fingerprint: String,
    pub is_prod: bool,
    pub env_name: Option<String>,
    /// The command firewall's rule that the command hits on this (Production) host.
    pub rule: Option<String>,
}

impl fmt::Debug for PlannedHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlannedHost")
            .field("id", &self.id)
            .field("is_prod", &self.is_prod)
            .field("rule", &self.rule.is_some())
            .finish_non_exhaustive()
    }
}

/// An open pane of any window, as far as a batch run cares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenPane {
    pub bookmark_id: Option<String>,
    pub conn_id: Option<u64>,
    pub host: Option<String>,
    pub port: u16,
    pub watch_only: bool,
    pub is_prod: bool,
}

/// Port 0 is the default, 22.
fn real_port(port: u16) -> u16 {
    if port == 0 { 22 } else { port }
}

fn same_target(p: &OpenPane, id: &str, host: &str, port: u16, conn: Option<u64>) -> bool {
    p.bookmark_id.as_deref() == Some(id)
        || (!host.is_empty()
            && real_port(p.port) == real_port(port)
            && p.host
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(host)))
        || conn.is_some_and(|c| c != 0 && p.conn_id == Some(c))
}

/// Is any open Watch only pane this host: the same bookmark, host and port, or connection?
pub fn watch_only_open(
    panes: &[OpenPane],
    id: &str,
    host: &str,
    port: u16,
    conn: Option<u64>,
) -> bool {
    panes
        .iter()
        .any(|p| p.watch_only && same_target(p, id, host, port, conn))
}

/// Why `host` may not start now, judged against the open panes. `None`: it may.
pub fn pane_refusal(
    panes: &[OpenPane],
    host: &PlannedHost,
    conn: Option<u64>,
) -> Option<&'static str> {
    if watch_only_open(panes, &host.id, &host.host, host.port, conn) {
        return Some(WATCH_ONLY_REFUSAL);
    }
    if !host.is_prod
        && panes
            .iter()
            .any(|p| p.is_prod && same_target(p, &host.id, &host.host, host.port, conn))
    {
        return Some(NOW_PROD_REFUSAL);
    }
    None
}

/// An open pane marked PROD counts, whatever the bookmark says; `hit` is the firewall rule
/// the command matches, which then applies.
pub fn prod_by_pane(host: &mut PlannedHost, panes: &[OpenPane], hit: Option<String>) {
    if !host.is_prod && pane_refusal(panes, host, None) == Some(NOW_PROD_REFUSAL) {
        host.is_prod = true;
        host.rule = hit;
    }
}

pub const WATCH_ONLY_REFUSAL: &str = "Watch only is on for a pane of this host. Nothing was run.";
pub const NOW_PROD_REFUSAL: &str =
    "This host is now marked Production. Nothing was run. Run again to confirm it.";
pub const CHANGED_REFUSAL: &str =
    "This bookmark or its route changed after you confirmed. Nothing was run.";
pub const RULE_REFUSAL: &str =
    "The command firewall rules changed after you confirmed. Nothing was run.";

/// Compare a host as it resolves now with what was confirmed.
pub fn changed_since_confirmed(confirmed: &PlannedHost, now: &PlannedHost) -> Option<&'static str> {
    if now.fingerprint != confirmed.fingerprint || now.route != confirmed.route {
        return Some(CHANGED_REFUSAL);
    }
    if now.is_prod && !confirmed.is_prod {
        return Some(NOW_PROD_REFUSAL);
    }
    if now.rule.is_some() && now.rule != confirmed.rule {
        return Some(RULE_REFUSAL);
    }
    None
}

/// The text of the question before a run.
/// `started`: hosts whose command already went out in the run being retried.
pub fn confirm_message(
    command: &str,
    hosts: &[PlannedHost],
    excluded: &[String],
    started: &[String],
    sent: &[String],
) -> String {
    let prod = hosts.iter().filter(|h| h.is_prod).count();
    let lines = command.lines().count();
    let mut out = format!(
        "Run this {} on {} host{}?",
        if lines > 1 {
            format!("{lines}-line command")
        } else {
            "command".to_string()
        },
        hosts.len(),
        if hosts.len() == 1 { "" } else { "s" },
    );
    if prod > 0 {
        out.push_str(&format!(" {prod} marked PROD."));
        if prod < hosts.len() {
            out.push_str(" Production and other hosts are mixed.");
        }
    }
    if let Some(rule) = hosts.iter().find_map(|h| h.rule.as_deref()) {
        out.push_str(&format!(
            " The command firewall matched \"{rule}\" on a PROD host."
        ));
    }
    if !excluded.is_empty() {
        out.push_str(&format!(" Left out: {}.", excluded.join("; ")));
    }
    if !started.is_empty() {
        out.push_str(&format!(
            " The command had already started on: {}.",
            started.join(", ")
        ));
    }
    if !sent.is_empty() {
        out.push_str(&format!(
            " The command was sent before to: {}.",
            sent.join(", ")
        ));
    }
    out
}

// ------------------------------------------------------------------ results

/// One host of a run: queued until its outcome arrives.
#[derive(Clone)]
pub struct ResultRow {
    pub host: PlannedHost,
    pub status: HostExecStatus,
    pub outcome: Option<Arc<HostExecOutcome>>,
}

impl ResultRow {
    /// The status as shown and exported.
    pub fn label(&self) -> String {
        self.outcome
            .as_ref()
            .map_or_else(|| self.status.short_label(), |o| o.short_label())
    }
}

/// Status and sizes only: output is never put in a log.
impl fmt::Debug for ResultRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResultRow")
            .field("id", &self.host.id)
            .field("finished", &self.outcome.is_some())
            .finish_non_exhaustive()
    }
}

/// A host's output as one text: what Output shows and what Diff compares.
pub fn combined_output(o: &HostExecOutcome) -> String {
    let mut out = output_text(o);
    if let Some(e) = &o.error {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(e);
    }
    out
}

/// What the command wrote.
fn output_text(o: &HostExecOutcome) -> String {
    let mut out = o.stdout.clone();
    if !o.stderr.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("--- stderr ---\n");
        out.push_str(&o.stderr);
    }
    out
}

/// The server closed the channel without an exit status: what arrived is all there is.
pub fn closed_without_status(o: &HostExecOutcome) -> bool {
    o.command_sent && o.exit_code.is_none() && o.signal.is_none() && !o.may_still_run()
}

/// What one host brings to a comparison, scrubbed.
#[derive(Clone)]
pub enum Compared {
    /// The command ended: with an exit status, a signal, or a channel closed without either.
    Output {
        exit_code: Option<i32>,
        duration_ms: u64,
        lines: Vec<String>,
        truncated: bool,
    },
    /// It did not: why. Never compared.
    Failed(String),
    Pending,
}

/// BLOCKING for large output: scrubbing is done here.
pub fn compared(outcome: Option<&HostExecOutcome>) -> Compared {
    let Some(o) = outcome else {
        return Compared::Pending;
    };
    let closed = closed_without_status(o);
    if o.exit_code.is_none() && o.signal.is_none() && !closed {
        let mut why = o.short_label();
        if let Some(e) = &o.error {
            why = format!("{why}: {e}");
        }
        return Compared::Failed(crate::ui::display::display_text(&scrubbed(&why), 300));
    }
    let mut text = if closed {
        // The note about the missing status is not output.
        output_text(o)
    } else {
        combined_output(o)
    };
    if let Some(signal) = &o.signal {
        text.push_str(&format!("\n(signal {signal})"));
    }
    let (lines, cut) = sanitize_output(&scrubbed(&text));
    Compared::Output {
        exit_code: o.exit_code,
        duration_ms: o.duration_ms,
        lines,
        truncated: cut || o.stdout_truncated || o.stderr_truncated,
    }
}

/// The rows as one Fleet Diff round, in order; `results` goes with `rows`.
fn round_of<'a>(
    command: &str,
    rows: &[ResultRow],
    results: impl Iterator<Item = &'a Compared>,
    baseline: Option<usize>,
) -> FleetRound {
    let panes = rows
        .iter()
        .zip(results)
        .map(|(r, c)| FinishedPane {
            label: r.host.label.clone(),
            host_token: Some(r.host.host.clone()),
            env_badge: r.host.is_prod.then(|| "PROD".to_string()),
            outcome: match c {
                Compared::Output {
                    exit_code,
                    duration_ms,
                    lines,
                    truncated,
                } => PaneOutcome::Completed {
                    command_seq: 0,
                    exit_code: *exit_code,
                    duration_ms: Some(*duration_ms),
                    raw_lines: lines.clone(),
                    truncated: *truncated,
                },
                Compared::Failed(reason) => PaneOutcome::Failed {
                    reason: reason.clone(),
                },
                Compared::Pending => PaneOutcome::Pending,
            },
        })
        .collect();
    // The command is scrubbed first, as the round's label can be copied.
    let mut round = FleetRound::finished(&scrubbed(command), panes);
    round.baseline_override = baseline
        .and_then(|i| round.panes.get(i))
        .filter(|p| matches!(p.outcome, PaneOutcome::Completed { .. }))
        .map(|p| p.pane_id);
    round
}

/// The run as one Fleet Diff round for the drawer. BLOCKING for large output.
pub fn fleet_round(command: &str, rows: &[ResultRow], baseline: Option<usize>) -> FleetRound {
    let results: Vec<Compared> = rows
        .iter()
        .map(|r| compared(r.outcome.as_deref()))
        .collect();
    round_of(command, rows, results.iter(), baseline)
}

/// The normalised result of each finished host of a run, by id, under one set of options.
pub type Normalised = HashMap<String, Arc<Compared>>;

/// What the Diff view shows.
pub struct Comparison {
    /// Fleet Diff's summary of the run.
    pub badge: String,
    pub lines: Vec<String>,
}

/// Compare the host `selected` with the baseline. Finished hosts not yet in `cache` are
/// normalised and added to it; the others are taken from it. BLOCKING for large output.
pub fn compare(
    command: &str,
    rows: &[ResultRow],
    cache: &mut Normalised,
    norm: &NormOptions,
    baseline: Option<usize>,
    selected: usize,
) -> Comparison {
    let hosts: Vec<String> = rows.iter().map(|r| r.host.host.clone()).collect();
    let results: Vec<Arc<Compared>> = rows
        .iter()
        .map(|r| {
            if let Some(known) = cache.get(&r.host.id) {
                return known.clone();
            }
            let mut c = compared(r.outcome.as_deref());
            if let Compared::Output { lines, .. } = &mut c {
                *lines = normalize_lines(lines, norm, &hosts);
            }
            let c = Arc::new(c);
            if r.outcome.is_some() {
                cache.insert(r.host.id.clone(), c.clone());
            }
            c
        })
        .collect();
    let round = round_of(command, rows, results.iter().map(Arc::as_ref), baseline);
    let analysis = analyze_round_with(&round, |lines, _| lines.to_vec());
    let lines_of = |id| analysis.normalized_by_pane.get(&id);
    let picked = round.panes.get(selected);
    let one = |text: &str| vec![text.to_string()];
    let lines = match (analysis.baseline_pane, picked) {
        (Some(base), Some(picked)) => match (lines_of(base), lines_of(picked.pane_id)) {
            (Some(a), Some(b)) if a != b => {
                let name = round.pane(base).map_or("baseline", |p| &p.label);
                format_unified_diff(name, &picked.label, &compute_unified_diff(a, b))
                    .lines()
                    .map(str::to_string)
                    .collect()
            }
            (Some(_), Some(_)) => one("Same output as the baseline."),
            _ => match &picked.outcome {
                PaneOutcome::Failed { reason } => vec![format!("Failed: {reason}")],
                _ => one("No output to compare."),
            },
        },
        _ => one("Nothing to compare yet."),
    };
    Comparison {
        badge: analysis.summary.badge_text,
        lines,
    }
}

// ------------------------------------------------------------------ exports

/// Text that may leave the app: no escapes or spoofing characters, no recognisable secrets.
pub fn scrubbed(text: &str) -> String {
    nekoterm_core::ai::scrub_secrets(&nekoterm_core::mcp::strip_ansi_and_sanitize(text), None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportKind {
    Markdown,
    Json,
    Csv,
}

impl ExportKind {
    pub fn extension(self) -> &'static str {
        match self {
            ExportKind::Markdown => "md",
            ExportKind::Json => "json",
            ExportKind::Csv => "csv",
        }
    }
}

struct Clean {
    host: String,
    destination: String,
    env: String,
    status: String,
    exit_code: Option<i32>,
    duration_ms: Option<u64>,
    stdout: String,
    stderr: String,
    error: String,
    truncated: bool,
}

fn clean_rows(rows: &[ResultRow]) -> Vec<Clean> {
    rows.iter()
        .map(|r| {
            let o = r.outcome.as_ref();
            Clean {
                host: scrubbed(&r.host.label),
                destination: scrubbed(&r.host.destination),
                env: scrubbed(r.host.env_name.as_deref().unwrap_or("")),
                status: scrubbed(&r.label()),
                exit_code: o.and_then(|o| o.exit_code),
                duration_ms: o.map(|o| o.duration_ms),
                stdout: o.map(|o| scrubbed(&o.stdout)).unwrap_or_default(),
                stderr: o.map(|o| scrubbed(&o.stderr)).unwrap_or_default(),
                error: o
                    .and_then(|o| o.error.as_deref())
                    .map(scrubbed)
                    .unwrap_or_default(),
                truncated: o.is_some_and(|o| o.stdout_truncated || o.stderr_truncated),
            }
        })
        .collect()
}

/// A code fence longer than any run of backticks inside.
fn fenced(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    let end = if text.ends_with('\n') { "" } else { "\n" };
    format!("{fence}text\n{text}{end}{fence}\n")
}

fn cell(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('<', "&lt;")
        .replace(['\n', '\r'], " ")
}

fn markdown(command: &str, rows: &[Clean]) -> String {
    let mut out = String::from("# Multi-host run\n\n## Command\n\n");
    out.push_str(&fenced(command));
    out.push_str("\n| Host | Destination | Environment | Status | Exit code | Duration (ms) |\n");
    out.push_str("|---|---|---|---|---|---|\n");
    let num = |n: Option<String>| n.unwrap_or_default();
    for r in rows {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            cell(&r.host),
            cell(&r.destination),
            cell(&r.env),
            cell(&r.status),
            num(r.exit_code.map(|c| c.to_string())),
            num(r.duration_ms.map(|c| c.to_string())),
        ));
    }
    for r in rows {
        out.push_str(&format!("\n## {}\n", cell(&r.host)));
        for (name, text) in [
            ("stdout", &r.stdout),
            ("stderr", &r.stderr),
            ("error", &r.error),
        ] {
            if !text.is_empty() {
                out.push_str(&format!("\n{name}:\n\n"));
                out.push_str(&fenced(text));
            }
        }
        if r.truncated {
            out.push_str("\nThe output was cut.\n");
        }
    }
    out
}

fn json(command: &str, rows: &[Clean]) -> String {
    let results: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "host": r.host,
                "destination": r.destination,
                "environment": r.env,
                "status": r.status,
                "exit_code": r.exit_code,
                "duration_ms": r.duration_ms,
                "stdout": r.stdout,
                "stderr": r.stderr,
                "error": r.error,
                "truncated": r.truncated,
            })
        })
        .collect();
    let doc = serde_json::json!({ "version": 1, "command": command, "results": results });
    format!("{doc:#}\n")
}

/// One RFC 4180 field. A cell a spreadsheet would read as a formula gets a leading quote mark.
pub fn csv_field(text: &str) -> String {
    let formula = text.starts_with(['=', '+', '-', '@', '\t', '\r'])
        || text.trim_start().starts_with(['=', '+', '-', '@']);
    let text = if formula {
        format!("'{text}")
    } else {
        text.to_string()
    };
    if text.contains(['"', ',', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

fn csv(rows: &[Clean]) -> String {
    let mut out = String::from(
        "host,destination,environment,status,exit_code,duration_ms,stdout,stderr,error\r\n",
    );
    for r in rows {
        let fields = [
            csv_field(&r.host),
            csv_field(&r.destination),
            csv_field(&r.env),
            csv_field(&r.status),
            r.exit_code.map(|c| c.to_string()).unwrap_or_default(),
            r.duration_ms.map(|c| c.to_string()).unwrap_or_default(),
            csv_field(&r.stdout),
            csv_field(&r.stderr),
            csv_field(&r.error),
        ];
        out.push_str(&fields.join(","));
        out.push_str("\r\n");
    }
    out
}

/// The run in `kind`'s format, scrubbed. CSV holds no command.
pub fn export(kind: ExportKind, command: &str, rows: &[ResultRow]) -> String {
    let command = scrubbed(command);
    let rows = clean_rows(rows);
    match kind {
        ExportKind::Markdown => markdown(&command, &rows),
        ExportKind::Json => json(&command, &rows),
        ExportKind::Csv => csv(&rows),
    }
}

/// How many rows ended in each way, for the summary line.
pub fn tally(rows: &[ResultRow]) -> (usize, usize) {
    let done = rows.iter().filter(|r| r.outcome.is_some()).count();
    let failed = rows.iter().filter(|r| r.status.is_failed()).count();
    (done, failed)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ui::fleet_diff::{NormOptions, PaneClusterKind, analyze_round};
    use nekoterm_core::ssh::MultiExecTarget;

    pub(crate) fn planned(id: &str, host: &str, prod: bool) -> PlannedHost {
        PlannedHost {
            id: id.into(),
            label: id.into(),
            destination: format!("u@{host}:22"),
            host: host.into(),
            port: 22,
            route: None,
            fingerprint: format!("fp-{id}"),
            is_prod: prod,
            env_name: prod.then(|| "Production".into()),
            rule: None,
        }
    }

    pub(crate) fn finished(id: &str, stdout: &str, code: i32) -> ResultRow {
        let host = planned(id, &format!("{id}.test"), false);
        let mut o = HostExecOutcome::cancelled(
            &MultiExecTarget {
                host_id: id.into(),
                label: id.into(),
                destination: host.destination.clone(),
                env_badge: None,
            },
            5,
        );
        o.cancelled = false;
        o.exit_code = Some(code);
        o.stdout = stdout.into();
        o.status = if code == 0 {
            HostExecStatus::Succeeded
        } else {
            HostExecStatus::FailedExit(code)
        };
        ResultRow {
            host,
            status: o.status.clone(),
            outcome: Some(Arc::new(o)),
        }
    }

    fn group(id: &str, parent: Option<&str>, env: Option<&str>) -> Group {
        let mut extra = serde_json::Map::new();
        env_label::set_extra(&mut extra, env);
        Group {
            id: id.into(),
            name: id.to_uppercase(),
            parent_id: parent.map(str::to_string),
            color: None,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            extra,
        }
    }

    fn summary(id: &str, kind: &str, group: Option<&str>, tags: &[&str]) -> BookmarkSummary {
        BookmarkSummary {
            id: id.into(),
            title: format!("title-{id}"),
            group_id: group.map(str::to_string),
            kind: kind.into(),
            host: format!("{id}.example"),
            username: "ops".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            color: None,
            env_label: None,
            profile_id: None,
            sort_order: 0,
            last_used_at: None,
            use_count: 0,
        }
    }

    #[test]
    fn the_filter_takes_text_nested_folder_environment_and_tag() {
        let groups = vec![
            group("work", None, Some(env_label::PRODUCTION)),
            group("web", Some("work"), None),
        ];
        let rows = host_rows(
            &[
                summary("a", "ssh", Some("web"), &["blue"]),
                summary("b", "ssh", None, &["green"]),
                summary("c", "telnet", None, &[]),
            ],
            &groups,
            &env_label::labels(None),
            &[],
            &HashMap::new(),
        );
        assert_eq!(rows.len(), 2, "only SSH bookmarks");
        assert!(rows[0].is_prod(), "inherited from the folder above");
        assert_eq!(rows[0].group_path, "WORK / WEB");
        let pick = |f: Filter| filter_rows(&rows, &groups, &f);
        assert_eq!(pick(Filter::default()), [0, 1]);
        let text = |t: &str| Filter {
            text: t.into(),
            ..Filter::default()
        };
        assert_eq!(pick(text("b.EXAMPLE ops")), [1]);
        assert_eq!(pick(text("web")), [0]);
        let work = Filter {
            group: Some("work".into()),
            ..Filter::default()
        };
        assert_eq!(pick(work), [0], "a sub-folder counts");
        let prod = Filter {
            env: Some(env_label::PRODUCTION.into()),
            ..Filter::default()
        };
        assert_eq!(pick(prod), [0]);
        let tag = Filter {
            tag: Some("green".into()),
            ..Filter::default()
        };
        assert_eq!(pick(tag), [1]);
    }

    #[test]
    fn a_selection_stops_at_the_cap() {
        let mut s = Selection::default();
        for i in 0..MAX_TARGETS_PER_RUN {
            assert!(s.toggle(&format!("h{i}")));
        }
        assert_eq!(MAX_TARGETS_PER_RUN, 128);
        assert!(!s.toggle("one-more"));
        assert_eq!(s.len(), 128);
        assert!(s.toggle("h0"), "removing still works");
        assert!(s.add("one-more"));
    }

    #[test]
    fn retry_takes_the_failed_hosts_and_not_the_cancelled_ones() {
        let st = |id: &str, s: HostExecStatus| (id.to_string(), s);
        let ids = retry_ids(&[
            st("ok", HostExecStatus::Succeeded),
            st("exit", HostExecStatus::FailedExit(1)),
            st("slow", HostExecStatus::TimedOut),
            st("err", HostExecStatus::Error("x".into())),
            st("stopped", HostExecStatus::Cancelled),
            st("queued", HostExecStatus::Queued),
        ]);
        assert_eq!(ids, ["exit", "slow", "err"]);
    }

    #[test]
    fn a_watch_only_pane_excludes_its_bookmark_host_and_connection() {
        let h = planned("bm", "db.example", false);
        let pane = |p: OpenPane| vec![p];
        let w = |bookmark: Option<&str>, host: Option<&str>, conn: Option<u64>| OpenPane {
            bookmark_id: bookmark.map(str::to_string),
            host: host.map(str::to_string),
            conn_id: conn,
            port: 0,
            watch_only: true,
            is_prod: false,
        };
        for p in [
            w(Some("bm"), None, None),
            w(None, Some("DB.example"), None),
            w(None, None, Some(7)),
        ] {
            assert_eq!(
                pane_refusal(&pane(p.clone()), &h, Some(7)),
                Some(WATCH_ONLY_REFUSAL)
            );
        }
        let mut typing = w(Some("bm"), None, None);
        typing.watch_only = false;
        assert_eq!(pane_refusal(&pane(typing), &h, None), None);
        assert_eq!(
            pane_refusal(&pane(w(Some("other"), Some("x"), Some(8))), &h, Some(7)),
            None
        );
        // Another port of the same host is another server; 0 means 22.
        let mut other_port = w(None, Some("db.example"), None);
        other_port.port = 2222;
        assert_eq!(pane_refusal(&pane(other_port.clone()), &h, None), None);
        let mut there = h.clone();
        there.port = 2222;
        assert_eq!(
            pane_refusal(&pane(other_port), &there, None),
            Some(WATCH_ONLY_REFUSAL)
        );
    }

    #[test]
    fn a_change_after_the_question_stops_the_host() {
        let was = planned("a", "a.test", false);
        assert_eq!(changed_since_confirmed(&was, &was), None);
        let mut now = was.clone();
        now.is_prod = true;
        assert_eq!(changed_since_confirmed(&was, &now), Some(NOW_PROD_REFUSAL));
        now = was.clone();
        now.fingerprint = "other".into();
        assert_eq!(changed_since_confirmed(&was, &now), Some(CHANGED_REFUSAL));
        now = was.clone();
        now.rule = Some("rm -rf".into());
        assert_eq!(changed_since_confirmed(&was, &now), Some(RULE_REFUSAL));
        // An open pane marked PROD counts too.
        let prod_pane = OpenPane {
            bookmark_id: Some("a".into()),
            is_prod: true,
            ..OpenPane::default()
        };
        assert_eq!(
            pane_refusal(&[prod_pane], &was, None),
            Some(NOW_PROD_REFUSAL)
        );
    }

    #[test]
    fn a_host_that_is_prod_by_its_pane_takes_the_firewall_rule() {
        let pane = OpenPane {
            bookmark_id: Some("a".into()),
            is_prod: true,
            ..OpenPane::default()
        };
        let mut host = planned("a", "a.test", false);
        prod_by_pane(&mut host, &[], Some("reboot".into()));
        assert!(!host.is_prod && host.rule.is_none());
        prod_by_pane(&mut host, &[pane], Some("reboot".into()));
        assert!(host.is_prod);
        assert_eq!(host.rule.as_deref(), Some("reboot"));
    }

    #[test]
    fn the_question_names_the_count_prod_mix_rule_and_what_is_left_out() {
        let mut p = planned("p", "p.test", true);
        p.rule = Some("reboot".into());
        let m = confirm_message(
            "reboot",
            &[p, planned("d", "d.test", false)],
            &["w (Watch only)".into()],
            &["d".into()],
            &[],
        );
        assert!(m.contains("2 hosts") && m.contains("1 marked PROD"), "{m}");
        assert!(m.contains("mixed") && m.contains("\"reboot\""), "{m}");
        assert!(m.contains("w (Watch only)"), "{m}");
        assert!(m.contains("already started on: d."), "{m}");
    }

    #[test]
    fn results_cluster_in_fleet_diff_with_normalising_and_a_chosen_baseline() {
        let rows = [
            finished("a", "up 2026-01-01T10:00:00Z  ok\n", 0),
            finished("b", "up 2027-02-02T11:11:11Z ok\n", 0),
            finished("c", "down\n", 0),
        ];
        let opts = NormOptions {
            ignore_whitespace: true,
            ignore_timestamps: true,
            ignore_hosts_ips: true,
        };
        let round = fleet_round("uptime", &rows, None);
        let a = analyze_round(&round, &opts);
        let c = round.panes[2].pane_id;
        assert_eq!(a.summary.outlier_count, 1);
        assert_eq!(a.classification.get(&c), Some(&PaneClusterKind::Outlier));
        let based = fleet_round("uptime", &rows, Some(2));
        let a = analyze_round(&based, &opts);
        assert_eq!(a.baseline_pane, Some(based.panes[2].pane_id));
        assert_eq!(a.summary.outlier_count, 2);
    }

    fn failed(id: &str, error: &str) -> ResultRow {
        let mut row = finished(id, "", 0);
        if let Some(o) = row.outcome.as_mut().map(Arc::make_mut) {
            o.exit_code = None;
            o.status = HostExecStatus::Error(error.into());
            o.error = Some(error.into());
        }
        row.status = HostExecStatus::Error(error.into());
        row
    }

    #[test]
    fn hosts_that_did_not_finish_are_shown_as_failed_and_never_compared() {
        // Three identical failures outnumber the two hosts that ran.
        let rows = [
            failed("x", "no route"),
            failed("y", "no route"),
            failed("z", "no route"),
            finished("a", "up\n", 0),
            finished("b", "up\n", 0),
        ];
        let round = fleet_round("uptime", &rows, Some(0));
        assert_eq!(
            round.baseline_override, None,
            "a failed host is no baseline"
        );
        let a = analyze_round(&round, &NormOptions::default());
        assert_eq!(a.baseline_pane, Some(round.panes[3].pane_id));
        assert_eq!(a.summary.outlier_count, 0);
        assert_eq!(a.summary.not_compared_count, 3);
        assert!(matches!(
            &round.panes[0].outcome,
            PaneOutcome::Failed { reason } if reason.contains("no route")
        ));
        let mut cache = Normalised::new();
        let shown = compare(
            "uptime",
            &rows,
            &mut cache,
            &NormOptions::default(),
            None,
            1,
        );
        assert!(shown.lines[0].starts_with("Failed:"), "{:?}", shown.lines);
        assert_eq!(cache.len(), 5);
    }

    #[test]
    fn output_of_a_host_that_closed_without_a_status_is_compared() {
        let mut row = finished("a", "same\n", 0);
        let o = std::sync::Arc::make_mut(row.outcome.as_mut().expect("outcome"));
        o.exit_code = None;
        o.command_sent = true;
        o.error = Some("Remote command closed without an exit status.".into());
        let Compared::Output { lines, .. } = compared(row.outcome.as_deref()) else {
            panic!("not compared");
        };
        assert_eq!(lines, ["same"]);
        // Cut short, it may not be all there is.
        std::sync::Arc::make_mut(row.outcome.as_mut().expect("outcome")).interrupted = true;
        assert!(matches!(
            compared(row.outcome.as_deref()),
            Compared::Failed(_)
        ));
    }

    #[test]
    fn the_lines_handed_to_the_drawer_are_scrubbed() {
        let rows = [finished("a", "password=hunter2\n", 0)];
        let round = fleet_round("env", &rows, None);
        let PaneOutcome::Completed { raw_lines, .. } = &round.panes[0].outcome else {
            panic!("completed");
        };
        assert!(!raw_lines.join("\n").contains("hunter2"), "{raw_lines:?}");
    }

    #[test]
    fn normalised_lines_are_kept_for_each_host() {
        let mut rows = vec![finished("a", "one\n", 0), finished("b", "two\n", 0)];
        let opts = NormOptions::default();
        let mut cache = Normalised::new();
        compare("c", &rows, &mut cache, &opts, None, 1);
        // The kept lines are used, not the output again.
        if let Some(o) = rows[1].outcome.as_mut().map(Arc::make_mut) {
            o.stdout = "one\n".into();
        }
        let again = compare("c", &rows, &mut cache, &opts, None, 1);
        assert!(again.lines.iter().any(|l| l == "+two"), "{:?}", again.lines);
    }

    #[test]
    fn exports_are_scrubbed_and_the_csv_is_rfc_4180_without_formulas() {
        let nasty = "\u{1b}[31mpassword=hunter2\u{202e}\nAuthorization: Bearer abcdefghij123456\n-----BEGIN OPENSSH PRIVATE KEY-----\nKEYBODY\n-----END OPENSSH PRIVATE KEY-----\n";
        let mut row = finished("a", nasty, 1);
        if let Some(o) = row.outcome.as_mut().map(Arc::make_mut) {
            o.stderr = "token=s3cr3tvalue".into();
        }
        row.host.label = "=HYPERLINK(\"x\")".into();
        let rows = [row];
        for kind in [ExportKind::Markdown, ExportKind::Json, ExportKind::Csv] {
            let text = export(kind, "mysql --password=topsecret", &rows);
            for secret in [
                "hunter2",
                "abcdefghij123456",
                "KEYBODY",
                "s3cr3tvalue",
                "topsecret",
                "\u{1b}",
                "\u{202e}",
            ] {
                assert!(!text.contains(secret), "{kind:?} leaks {secret:?}:\n{text}");
            }
        }
        let c = export(ExportKind::Csv, "x", &rows);
        assert!(c.contains("\r\n\"'=HYPERLINK(\"\"x\"\")\","), "{c}");
        for bad in ["=1", "+1", "-1", "@a", "\tx", "  =1"] {
            assert!(
                csv_field(bad).trim_start_matches('"').starts_with('\''),
                "{bad:?}"
            );
        }
        assert_eq!(csv_field("a,b\"c\nd"), "\"a,b\"\"c\nd\"");
        assert_eq!(csv_field("plain"), "plain");
        let md = export(ExportKind::Markdown, "echo ```` x", &rows);
        assert!(md.contains("`````text\necho ```` x\n`````"), "{md}");
        let debug = format!("{:?} {:?}", rows[0], rows[0].host);
        assert!(
            !debug.contains("hunter2") && !debug.contains("s3cr3t"),
            "{debug}"
        );
    }
}
