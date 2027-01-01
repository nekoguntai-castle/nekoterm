//! The multi-host runner dialog (`DialogKind::MultiHostRunner`, `Action::MultiHostRunner`): one
//! command on many SSH bookmarks, the results side by side. The rules are in `multi_runner`, the
//! connections in `multi_runner_connect`; here is what is shown, asked and started.
//!
//! Every run has a number. Closing the dialog cancels the run and drops the channel its
//! connector asks through, so nothing starts afterwards; progress of an older run is dropped.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use nekoterm_core::ssh::{
    DEFAULT_CONCURRENCY, DEFAULT_TIMEOUT, HostExecOutcome, HostExecProgress, HostExecStatus,
    HostStage, MAX_TARGETS_PER_RUN, MultiExecCancel, MultiExecOptions, MultiExecTarget,
    run_multi_exec, validate_command,
};
use nekoterm_store::env_label;
use nekoterm_store::model::Group;
use nekoterm_store::quick_commands::{QuickCommand, has_placeholders};

use crate::app::{AppRequest, ConfirmAlt, ConfirmPhrase, ConfirmSpec, DialogKind, bg};
use crate::multi_runner::{
    ExportKind, Filter, HostRow, OpenPane, PlannedHost, ResultRow, Selection,
    changed_since_confirmed, combined_output, confirm_message, export, filter_rows, fleet_round,
    host_rows, pane_refusal, retry_ids, tally, watch_only_open,
};
use crate::multi_runner_connect::{
    Defaults, GateAsk, Preflight, RunContext, connect, preflight, target, user_defaults,
};
use crate::ui::display::display_text;
use crate::ui::fleet_diff::{
    NormOptions, analyze_round, compute_unified_diff, format_unified_diff,
};
use crate::ui::list::virtual_list;
use crate::ui::modal::{ModalKey, dialog_footer_centered, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL, srem};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, checkbox, message};
use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    Focusable, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Task, UniformListScrollHandle, WeakEntity,
    Window, div, px,
};

const LIST_HEIGHT: f32 = 340.0;
const ROW_HEIGHT: f32 = 40.0;
const LINE_HEIGHT: f32 = 17.0;

/// Which list of choices covers the host list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choices {
    Folder,
    Environment,
    Tag,
    Quick,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Output,
    Diff,
}

/// A command and the hosts it was checked against, waiting for the answer.
#[derive(Clone)]
pub struct Plan {
    generation: u64,
    pub command: String,
    selected: Vec<String>,
    pub hosts: Vec<PlannedHost>,
    /// Hosts that cannot run, with the reason: listed with the results.
    pub failed: Vec<(PlannedHost, String)>,
    /// Hosts left out because of Watch only.
    pub excluded: Vec<String>,
}

pub struct Run {
    pub command: String,
    pub rows: Vec<ResultRow>,
    cancel: MultiExecCancel,
    /// The engine's index of each host that went to it.
    order: HashMap<String, usize>,
    notes: Arc<Mutex<HashMap<String, String>>>,
    pub finished: bool,
}

pub struct MultiRunnerDialog {
    focus: FocusHandle,
    filter: Entity<TextField>,
    command: Entity<TextField>,
    parallel: Entity<TextField>,
    limit: Entity<TextField>,
    pub rows: Vec<HostRow>,
    groups: Vec<Group>,
    env_names: Vec<(String, String)>,
    quick: Vec<QuickCommand>,
    /// The command came from a quick command with {{values}} to fill in.
    quick_has_values: bool,
    folder: Option<String>,
    env: Option<String>,
    tag: Option<String>,
    pub selection: Selection,
    /// Bookmarks with a Watch only pane open, as last looked.
    watched: HashSet<String>,
    choices: Option<Choices>,
    pub notice: Option<String>,
    /// Numbers preparations and runs; an answer or a progress report for another number is old.
    generation: u64,
    pub preparing: bool,
    pub run: Option<Run>,
    selected_result: usize,
    view: View,
    norm: NormOptions,
    baseline: Option<usize>,
    /// The right-hand lines, until something they show changes.
    lines: Option<(Rc<Vec<String>>, String)>,
    defaults: Defaults,
    host_scroll: UniformListScrollHandle,
    line_scroll: UniformListScrollHandle,
    tasks: Vec<Task<()>>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for MultiRunnerDialog {}

impl Focusable for MultiRunnerDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Closing the dialog or its window drops it: the run stops with it.
impl Drop for MultiRunnerDialog {
    fn drop(&mut self) {
        self.cancel_run();
    }
}

/// The panes open now, in every window. Call it only while no `Root` is being updated.
fn open_panes(cx: &App) -> Vec<OpenPane> {
    crate::window_hub::live_roots(cx)
        .into_iter()
        .filter_map(|(_, _, root)| root.upgrade())
        .flat_map(|root| root.read(cx).multi_runner_panes(cx))
        .collect()
}

/// A host that cannot be planned, as a row of the results.
fn unplanned(id: &str, label: String) -> PlannedHost {
    PlannedHost {
        id: id.to_string(),
        label,
        destination: String::new(),
        host: String::new(),
        route: None,
        fingerprint: String::new(),
        is_prod: false,
        env_name: None,
        rule: None,
    }
}

fn failed_row(host: PlannedHost, why: String) -> ResultRow {
    let target = MultiExecTarget {
        host_id: host.id.clone(),
        label: host.label.clone(),
        destination: host.destination.clone(),
        env_badge: None,
    };
    let outcome = HostExecOutcome::error(&target, why, 0);
    ResultRow {
        host,
        status: outcome.status.clone(),
        outcome: Some(outcome),
    }
}

impl MultiRunnerDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter =
            cx.new(|cx| TextField::new("multi-run-filter", cx).placeholder("Filter hosts"));
        let command = cx.new(|cx| {
            TextField::new("multi-run-command", cx)
                .multiline(3)
                .placeholder("Command (Ctrl+Enter to run)")
        });
        let parallel = cx.new(|cx| {
            TextField::new("multi-run-parallel", cx)
                .with_text(&DEFAULT_CONCURRENCY.to_string())
                .with_max_chars(2)
        });
        let limit = cx.new(|cx| {
            TextField::new("multi-run-limit", cx)
                .with_text(&DEFAULT_TIMEOUT.as_secs().to_string())
                .with_max_chars(3)
        });
        let mut subs = Vec::new();
        for field in [&filter, &command, &parallel, &limit] {
            let is_command = field == &command;
            subs.push(
                cx.subscribe(field, move |this, _f, ev: &FieldEvent, cx| match ev {
                    FieldEvent::Changed => cx.notify(),
                    FieldEvent::Submit if is_command => this.run_clicked(cx),
                    FieldEvent::Submit => {}
                    FieldEvent::Cancel => this.escape(cx),
                }),
            );
        }
        command.update(cx, |f, _| f.focus(window));
        let mut d = MultiRunnerDialog {
            focus: cx.focus_handle(),
            filter,
            command,
            parallel,
            limit,
            rows: Vec::new(),
            groups: Vec::new(),
            env_names: Vec::new(),
            quick: Vec::new(),
            quick_has_values: false,
            folder: None,
            env: None,
            tag: None,
            selection: Selection::default(),
            watched: HashSet::new(),
            choices: None,
            notice: None,
            generation: 0,
            preparing: false,
            run: None,
            selected_result: 0,
            view: View::Output,
            norm: NormOptions::default(),
            baseline: None,
            lines: None,
            defaults: user_defaults(),
            host_scroll: UniformListScrollHandle::new(),
            line_scroll: UniformListScrollHandle::new(),
            tasks: Vec::new(),
            _subs: subs,
        };
        d.load(cx);
        d
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        crate::app::with_store(
            cx,
            |svc| {
                let store = svc.store();
                Some((
                    store.list_summaries().ok()?,
                    store.list_groups().ok()?,
                    store.list_profiles().ok()?,
                    store.settings().ok()?,
                    store.list_quick_commands().unwrap_or_default(),
                ))
            },
            |this, loaded, cx| {
                let Some(Some((summaries, groups, profiles, settings, quick))) = loaded else {
                    this.notice = Some("The bookmarks could not be read.".to_string());
                    cx.notify();
                    return;
                };
                let labels = env_label::labels(settings.extra.get(env_label::SETTING_KEY));
                this.rows = host_rows(&summaries, &groups, &labels, &profiles);
                this.env_names = labels
                    .iter()
                    .map(|l| (l.id.clone(), l.name.clone()))
                    .collect();
                this.groups = groups;
                // A command tied to one bookmark is not for a batch.
                this.quick = quick
                    .into_iter()
                    .filter(|q| q.bookmark_id.is_none())
                    .collect();
                this.selection.retain_listed(&this.rows);
                this.look_for_watch_only(cx);
                cx.notify();
            },
        );
    }

    fn look_for_watch_only(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |this, cx| {
                let panes = open_panes(cx);
                this.watched = this
                    .rows
                    .iter()
                    .filter(|r| watch_only_open(&panes, &r.id, &r.host, None))
                    .map(|r| r.id.clone())
                    .collect();
                cx.notify();
            });
        })
        .detach();
    }

    fn filter_now(&self, cx: &App) -> Filter {
        Filter {
            text: self.filter.read(cx).text().to_string(),
            group: self.folder.clone(),
            env: self.env.clone(),
            tag: self.tag.clone(),
        }
    }

    fn shown(&self, cx: &App) -> Vec<usize> {
        filter_rows(&self.rows, &self.groups, &self.filter_now(cx))
    }

    pub fn running(&self) -> bool {
        self.run.as_ref().is_some_and(|r| !r.finished)
    }

    fn busy(&self) -> bool {
        self.preparing || self.running()
    }

    fn say(&mut self, what: impl Into<String>, cx: &mut Context<Self>) {
        self.notice = Some(what.into());
        cx.notify();
    }

    fn escape(&mut self, cx: &mut Context<Self>) {
        if self.choices.take().is_some() {
            cx.notify();
        } else if self.running() {
            self.cancel_all(cx);
        } else {
            cx.emit(AppRequest::CloseDialog);
        }
    }

    /// The vault was unlocked while this was open. Nothing starts by itself.
    pub fn vault_unlocked(&mut self, cx: &mut Context<Self>) {
        if !self.busy() {
            self.say("Unlocked. Select Run again.", cx);
        }
    }

    /// Run: check the command and each chosen host, then ask.
    pub fn run_clicked(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let command = self.command.read(cx).text().to_string();
        if let Err(e) = validate_command(&command) {
            return self.say(e.to_string(), cx);
        }
        if self.quick_has_values && has_placeholders(&command) {
            return self.say("Fill in the {{values}} in the command first.", cx);
        }
        let selected = self.selection.ids();
        if self.selection.is_empty() {
            return self.say("Select at least one host to run on.", cx);
        }
        if selected.len() > MAX_TARGETS_PER_RUN {
            return self.say(
                format!("A run takes {MAX_TARGETS_PER_RUN} hosts at most."),
                cx,
            );
        }
        let Some(services) = crate::app::services(cx) else {
            return;
        };
        self.generation += 1;
        self.preparing = true;
        self.notice = None;
        let generation = self.generation;
        let defaults = self.defaults.clone();
        let titles: HashMap<String, String> = self
            .rows
            .iter()
            .map(|r| (r.id.clone(), r.title.clone()))
            .collect();
        let (ids, text) = (selected.clone(), command.clone());
        bg(
            cx,
            move || {
                ids.into_iter()
                    .map(|id| {
                        let answer = preflight(&services, &id, &text, &defaults);
                        let label =
                            display_text(titles.get(&id).map_or("host", String::as_str), 80);
                        (id, label, answer)
                    })
                    .collect::<Vec<_>>()
            },
            move |this, answers, cx| {
                this.preflighted(generation, command, selected, answers, cx);
            },
        );
        cx.notify();
    }

    fn preflighted(
        &mut self,
        generation: u64,
        command: String,
        selected: Vec<String>,
        answers: Vec<(String, String, Preflight)>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        self.preparing = false;
        if answers
            .iter()
            .any(|(_, _, a)| matches!(a, Preflight::Locked))
        {
            self.say("Unlock the saved passwords, then select Run again.", cx);
            cx.emit(AppRequest::Open(DialogKind::Unlock {
                reason: "A selected host has a saved password.".to_string(),
            }));
            return;
        }
        let panes = open_panes(cx);
        let settings = crate::app::settings(cx);
        let mut plan = Plan {
            generation,
            command,
            selected,
            hosts: Vec::new(),
            failed: Vec::new(),
            excluded: Vec::new(),
        };
        for (id, label, answer) in answers {
            match answer {
                Preflight::Ready(host) => {
                    let mut host = *host;
                    if watch_only_open(&panes, &host.id, &host.host, None) {
                        self.watched.insert(host.id.clone());
                        plan.excluded.push(format!("{} (Watch only)", host.label));
                        continue;
                    }
                    // An open pane marked PROD counts, whatever the bookmark says.
                    if !host.is_prod && pane_refusal(&panes, &host, None).is_some() {
                        host.is_prod = true;
                        if crate::prod_shield::firewall_enabled(&settings) {
                            host.rule = crate::prod_shield::inspect_multiline(
                                &plan.command,
                                &crate::prod_shield::custom_rules(&settings),
                            )
                            .map(|h| h.rule.to_string());
                        }
                    }
                    plan.hosts.push(host);
                }
                Preflight::Failed(why) => plan.failed.push((unplanned(&id, label), why)),
                Preflight::Locked => {}
            }
        }
        if plan.hosts.is_empty() {
            let why = plan
                .excluded
                .first()
                .cloned()
                .or_else(|| {
                    plan.failed
                        .first()
                        .map(|(h, w)| format!("{}: {w}", h.label))
                })
                .unwrap_or_default();
            return self.say(format!("No host can run. {why}"), cx);
        }
        let spec = self.question(plan, cx.weak_entity());
        cx.emit(AppRequest::Open(DialogKind::Confirm(spec)));
        cx.notify();
    }

    /// The question before a run.
    fn question(&self, plan: Plan, me: WeakEntity<Self>) -> ConfirmSpec {
        let prod = plan.hosts.iter().filter(|h| h.is_prod).count();
        let mixed = prod > 0 && prod < plan.hosts.len();
        let danger = prod > 0;
        let mut left_out = plan.excluded.clone();
        left_out.extend(plan.failed.iter().map(|(h, w)| format!("{}: {w}", h.label)));
        let mut details = crate::quick_review::detail_rows(&plan.command, false);
        details.extend(plan.hosts.iter().map(|h| crate::binding_trust::DetailLine {
            label: if h.is_prod { "PROD host" } else { "Host" }.to_string(),
            text: display_text(&format!("{} ({})", h.label, h.destination), 200),
            danger: h.is_prod,
        }));
        let start = |plan: Plan, me: WeakEntity<Self>| -> crate::app::ConfirmThen {
            Rc::new(move |_w, cx| {
                let plan = plan.clone();
                let _ = me.update(cx, |this, cx| this.confirmed(plan, cx));
            })
        };
        let alt = mixed.then(|| {
            let mut without = plan.clone();
            without.hosts.retain(|h| !h.is_prod);
            ConfirmAlt {
                label: "Exclude PROD hosts".to_string(),
                then: start(without, me.clone()),
            }
        });
        let n = plan.hosts.len();
        ConfirmSpec {
            title: if danger {
                "Run on PROD hosts?".to_string()
            } else {
                "Run on these hosts?".to_string()
            },
            message: confirm_message(&plan.command, &plan.hosts, &left_out),
            confirm_label: format!("Run on {n} host{}", if n == 1 { "" } else { "s" }),
            cancel_label: None,
            danger,
            starts_on_confirm: !danger,
            unattended: false,
            quiet_period: danger,
            alt,
            details,
            require_phrase: plan
                .hosts
                .iter()
                .any(|h| h.rule.is_some())
                .then(|| ConfirmPhrase {
                    prompt: "Type run to confirm".to_string(),
                    expected: "run".to_string(),
                }),
            then: start(plan, me),
        }
    }

    /// The answer was yes: everything is looked at again before anything starts.
    pub fn confirmed(&mut self, plan: Plan, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        if plan.generation != self.generation
            || plan.command != self.command.read(cx).text()
            || plan.selected != self.selection.ids()
        {
            return self.say("The command or the hosts changed. Select Run again.", cx);
        }
        let Some(services) = crate::app::services(cx) else {
            return;
        };
        self.preparing = true;
        let defaults = self.defaults.clone();
        let checked = plan.clone();
        bg(
            cx,
            move || {
                checked.hosts.iter().find_map(|h| {
                    match target(&services, &h.id, &checked.command, &defaults) {
                        Ok((now, _)) => changed_since_confirmed(h, &now)
                            .map(|why| format!("{}: {why}", h.label)),
                        Err(why) => Some(format!("{}: {why}", h.label)),
                    }
                })
            },
            move |this, changed, cx| {
                if plan.generation != this.generation {
                    return;
                }
                this.preparing = false;
                let panes = open_panes(cx);
                let refused = changed.or_else(|| {
                    plan.hosts.iter().find_map(|h| {
                        pane_refusal(&panes, h, None).map(|why| format!("{}: {why}", h.label))
                    })
                });
                match refused {
                    Some(why) => this.say(why, cx),
                    None => this.start(plan, cx),
                }
            },
        );
        cx.notify();
    }

    fn start(&mut self, plan: Plan, cx: &mut Context<Self>) {
        let Some(services) = crate::app::services(cx) else {
            return;
        };
        self.cancel_run();
        self.tasks.clear();
        self.generation += 1;
        let generation = self.generation;
        let number = |field: &Entity<TextField>, or: u64| {
            field.read(cx).text().trim().parse::<u64>().unwrap_or(or)
        };
        let options = MultiExecOptions {
            concurrency: usize::try_from(number(&self.parallel, DEFAULT_CONCURRENCY as u64))
                .unwrap_or(DEFAULT_CONCURRENCY),
            timeout: Duration::from_secs(number(&self.limit, DEFAULT_TIMEOUT.as_secs()).max(1)),
            ..MultiExecOptions::default()
        }
        .normalized();

        let targets: Vec<MultiExecTarget> = plan
            .hosts
            .iter()
            .map(|h| MultiExecTarget {
                host_id: h.id.clone(),
                label: h.label.clone(),
                destination: h.destination.clone(),
                env_badge: h.env_name.clone(),
            })
            .collect();
        let cancel = MultiExecCancel::new(targets.len());
        let order = targets
            .iter()
            .enumerate()
            .map(|(i, t)| (t.host_id.clone(), i))
            .collect();
        let mut rows: Vec<ResultRow> = plan
            .hosts
            .iter()
            .map(|h| ResultRow {
                host: h.clone(),
                status: HostExecStatus::Queued,
                outcome: None,
            })
            .collect();
        rows.extend(plan.failed.into_iter().map(|(h, w)| failed_row(h, w)));

        let (asks, mut asked) = tokio::sync::mpsc::unbounded_channel::<GateAsk>();
        let (progress, mut reports) = tokio::sync::mpsc::unbounded_channel();
        let notes: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let context = Arc::new(RunContext {
            services,
            defaults: self.defaults.clone(),
            command: plan.command.clone(),
            hosts: plan
                .hosts
                .iter()
                .map(|h| (h.id.clone(), h.clone()))
                .collect(),
            asks,
            share: crate::app::settings(cx).ssh_connection_sharing && !crate::app::is_temporary(cx),
            notes: notes.clone(),
        });
        let command = plan.command.clone();
        let engine = run_multi_exec(
            targets,
            command,
            options,
            cancel.clone(),
            Some(progress),
            move |t, cancel| connect(context.clone(), t.host_id, cancel),
        );
        self.run = Some(Run {
            command: plan.command,
            rows,
            cancel,
            order,
            notes,
            finished: false,
        });
        self.selected_result = 0;
        self.baseline = None;
        self.lines = None;
        self.choices = None;
        self.notice =
            (!plan.excluded.is_empty()).then(|| format!("Left out: {}.", plan.excluded.join("; ")));
        if let Err(e) = nekoterm_core::ssh::runtime::spawn(engine) {
            self.finish(generation, cx);
            return self.say(e.to_string(), cx);
        }

        self.tasks.push(cx.spawn(async move |this, cx| {
            while let Some(ask) = asked.recv().await {
                let GateAsk { id, conn_id, reply } = ask;
                let Ok(answer) =
                    this.update(cx, |this, cx| this.answer(generation, &id, conn_id, cx))
                else {
                    break;
                };
                let _ = reply.send(answer);
            }
        }));
        self.tasks.push(cx.spawn(async move |this, cx| {
            while let Some(report) = reports.recv().await {
                if this
                    .update(cx, |this, cx| this.progressed(generation, report, cx))
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| this.finish(generation, cx));
        }));
        cx.notify();
    }

    /// May this host go on, going by the panes open now?
    fn answer(
        &self,
        generation: u64,
        id: &str,
        conn_id: Option<u64>,
        cx: &App,
    ) -> Result<(), &'static str> {
        let host = (generation == self.generation)
            .then_some(self.run.as_ref())
            .flatten()
            .and_then(|r| r.rows.iter().find(|row| row.host.id == id));
        let Some(row) = host else {
            return Err(crate::multi_runner_connect::CLOSED_REFUSAL);
        };
        match pane_refusal(&open_panes(cx), &row.host, conn_id) {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }

    /// A report from run `generation`; one from an older run changes nothing.
    pub fn progressed(
        &mut self,
        generation: u64,
        report: HostExecProgress,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        let Some(run) = self.run.as_mut() else {
            return;
        };
        match report {
            HostExecProgress::Started { host_id, stage, .. } => {
                if let Some(row) = run.rows.iter_mut().find(|r| r.host.id == host_id) {
                    row.status = match stage {
                        HostStage::Connecting => HostExecStatus::Connecting,
                        HostStage::Executing => HostExecStatus::Running,
                    };
                }
            }
            HostExecProgress::Finished {
                host_id, outcome, ..
            } => {
                let mut outcome = *outcome;
                let note = run
                    .notes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&host_id)
                    .cloned();
                if let Some(note) = note
                    && matches!(outcome.status, HostExecStatus::Error(_))
                {
                    outcome.status = HostExecStatus::Error(note.clone());
                    outcome.error = Some(note);
                }
                if let Some(row) = run.rows.iter_mut().find(|r| r.host.id == host_id) {
                    row.status = outcome.status.clone();
                    row.outcome = Some(outcome);
                }
                self.lines = None;
            }
        }
        cx.notify();
    }

    fn finish(&mut self, generation: u64, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        if let Some(run) = self.run.as_mut() {
            run.finished = true;
            for row in run.rows.iter_mut().filter(|r| r.outcome.is_none()) {
                *row = failed_row(
                    row.host.clone(),
                    "The run stopped unexpectedly.".to_string(),
                );
            }
        }
        self.lines = None;
        cx.notify();
    }

    /// The dialog is closing or its window is going: cancel the run, and ignore whatever is
    /// still on its way (a check that has not answered, progress).
    pub fn abandon(&mut self) {
        self.cancel_run();
        self.tasks.clear();
        self.preparing = false;
        self.generation += 1;
    }

    /// Stop every queued and running host.
    pub fn cancel_run(&self) {
        if let Some(run) = &self.run {
            run.cancel.cancel_all();
        }
    }

    fn cancel_all(&mut self, cx: &mut Context<Self>) {
        self.cancel_run();
        cx.notify();
    }

    fn cancel_host(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(run) = &self.run
            && let Some(i) = run.order.get(id)
        {
            run.cancel.cancel_host(*i);
        }
        cx.notify();
    }

    fn retry_failed(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_ref().filter(|r| r.finished) else {
            return;
        };
        let outcomes: Vec<(String, HostExecStatus)> = run
            .rows
            .iter()
            .map(|r| (r.host.id.clone(), r.status.clone()))
            .collect();
        let command = run.command.clone();
        self.selection.clear();
        for id in retry_ids(&outcomes) {
            self.selection.add(&id);
        }
        self.command.update(cx, |f, cx| f.set_text(&command, cx));
        self.run_clicked(cx);
    }

    fn back_to_hosts(&mut self, cx: &mut Context<Self>) {
        if !self.busy() {
            self.run = None;
            self.lines = None;
            self.notice = None;
            self.load(cx);
            cx.notify();
        }
    }

    /// The command to use from a saved quick command.
    fn use_quick(&mut self, id: &str, cx: &mut Context<Self>) {
        self.choices = None;
        let Some(q) = self.quick.iter().find(|q| q.id == id).cloned() else {
            return cx.notify();
        };
        if !q.reviewed {
            return self.say(
                "Review this quick command first: Settings > Quick commands.",
                cx,
            );
        }
        self.quick_has_values = has_placeholders(&q.text);
        self.command.update(cx, |f, cx| f.set_text(&q.text, cx));
        self.notice = self
            .quick_has_values
            .then(|| "Fill in the {{values}} in the command.".to_string());
        cx.notify();
    }

    fn save(&mut self, kind: ExportKind, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_ref() else {
            return;
        };
        let text = export(kind, &run.command, &run.rows);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let (y, m, d) = crate::import_export::civil_from_unix(now);
        let name = format!("multi-host-run-{y:04}{m:02}{d:02}.{}", kind.extension());
        let asked = cx.prompt_for_new_path(&nekoterm_store::default_export_dir(), Some(&name));
        cx.spawn(async move |this, cx| {
            let path = match asked.await {
                Ok(Ok(Some(path))) => path,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.say(format!("Could not open the save dialog: {e}"), cx)
                    });
                    return;
                }
                _ => return,
            };
            let to = path.clone();
            let written = cx
                .background_spawn(
                    async move { crate::settings_ui::json_view::write_atomic(&to, &text) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                let said = match written {
                    Ok(()) => "Saved.".to_string(),
                    Err(e) => format!("Could not save: {e}"),
                };
                this.say(said, cx);
            });
        })
        .detach();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_ref() else {
            return;
        };
        let text = export(ExportKind::Markdown, &run.command, &run.rows);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.say("Copied.", cx);
    }

    fn open_in_fleet_diff(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_ref().filter(|r| r.finished) else {
            return;
        };
        let round = fleet_round(&run.command, &run.rows, self.baseline);
        cx.emit(AppRequest::ShowFleetRound(Box::new(round)));
    }

    /// The lines of the right-hand side and the summary above them.
    fn inspect(&mut self) -> (Rc<Vec<String>>, String) {
        if let Some(cached) = &self.lines {
            return cached.clone();
        }
        let Some(run) = &self.run else {
            return (Rc::default(), String::new());
        };
        let (done, failed) = tally(&run.rows);
        let mut summary = format!("Completed {done}/{} \u{b7} Failed {failed}", run.rows.len());
        let lines: Vec<String> = match self.view {
            View::Output => match run
                .rows
                .get(self.selected_result)
                .and_then(|r| r.outcome.as_ref())
            {
                Some(o) => {
                    let mut text: Vec<String> =
                        combined_output(o).lines().map(str::to_string).collect();
                    if o.stdout_truncated || o.stderr_truncated {
                        text.push("(The output was cut.)".to_string());
                    }
                    if text.is_empty() {
                        text.push("(No output.)".to_string());
                    }
                    text
                }
                None => vec!["Waiting...".to_string()],
            },
            View::Diff => {
                let round = fleet_round(&run.command, &run.rows, self.baseline);
                let analysis = analyze_round(&round, &self.norm);
                summary = format!("{summary} \u{b7} {}", analysis.summary.badge_text);
                let lines_of = |id| analysis.normalized_by_pane.get(&id);
                let picked = round.panes.get(self.selected_result);
                match (analysis.baseline_pane, picked) {
                    (Some(base), Some(picked)) => {
                        match (lines_of(base), lines_of(picked.pane_id)) {
                            (Some(a), Some(b)) if a != b => {
                                let diff = compute_unified_diff(a, b);
                                let name = round.pane(base).map_or("baseline", |p| &p.label);
                                format_unified_diff(name, &picked.label, &diff)
                                    .lines()
                                    .map(str::to_string)
                                    .collect()
                            }
                            (Some(_), Some(_)) => {
                                vec!["Same output as the baseline.".to_string()]
                            }
                            _ => vec!["No output to compare.".to_string()],
                        }
                    }
                    _ => vec!["Nothing to compare yet.".to_string()],
                }
            }
        };
        let out = (Rc::new(lines), summary);
        self.lines = Some(out.clone());
        out
    }

    fn pick_choice(&mut self, choices: Choices, value: Option<String>, cx: &mut Context<Self>) {
        match choices {
            Choices::Folder => self.folder = value,
            Choices::Environment => self.env = value,
            Choices::Tag => self.tag = value,
            Choices::Quick => {
                if let Some(id) = value {
                    return self.use_quick(&id, cx);
                }
            }
        }
        self.choices = None;
        cx.notify();
    }

    fn choice_rows(&self, choices: Choices) -> Vec<(Option<String>, String)> {
        let any = |what: &str| (None, what.to_string());
        match choices {
            Choices::Folder => std::iter::once(any("All folders"))
                .chain(
                    self.groups
                        .iter()
                        .map(|g| (Some(g.id.clone()), display_text(&g.name, 80))),
                )
                .collect(),
            Choices::Environment => std::iter::once(any("All environments"))
                .chain(
                    self.env_names
                        .iter()
                        .map(|(id, name)| (Some(id.clone()), display_text(name, 80))),
                )
                .collect(),
            Choices::Tag => {
                let mut tags: Vec<&String> = self.rows.iter().flat_map(|r| &r.tags).collect();
                tags.sort();
                tags.dedup();
                std::iter::once(any("All tags"))
                    .chain(
                        tags.into_iter()
                            .map(|t| (Some(t.clone()), display_text(t, 80))),
                    )
                    .collect()
            }
            Choices::Quick => self
                .quick
                .iter()
                .map(|q| (Some(q.id.clone()), display_text(&q.name, 80)))
                .collect(),
        }
    }

    fn open_choices(&mut self, choices: Choices, cx: &mut Context<Self>) {
        self.choices = (self.choices != Some(choices)).then_some(choices);
        cx.notify();
    }

    fn render_left(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut left = div().flex().flex_col().gap_1().w(px(360.0)).flex_none();
        if let Some(choices) = self.choices {
            let items = self.choice_rows(choices);
            let empty = items.is_empty();
            return left
                .child(
                    div()
                        .id("multi-run-choices")
                        .h(px(LIST_HEIGHT))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(items.into_iter().enumerate().map(|(i, (value, name))| {
                            Btn::ghost(("multi-run-choice", i), name, p).on(cx.listener(
                                move |this, _e, _w, cx| {
                                    this.pick_choice(choices, value.clone(), cx)
                                },
                            ))
                        }))
                        .children(empty.then(|| message("No quick commands.", p.text_dim))),
                )
                .into_any_element();
        }
        if self.run.is_some() {
            return left.child(self.render_results(p, cx)).into_any_element();
        }
        let shown = Rc::new(self.shown(cx));
        let chosen = |v: &Option<String>| if v.is_some() { " (set)" } else { "" };
        let filters = div()
            .flex()
            .gap_1()
            .child(
                Btn::secondary(
                    "multi-run-folder",
                    format!("Folder{}", chosen(&self.folder)),
                    p,
                )
                .on(cx.listener(|this, _e, _w, cx| this.open_choices(Choices::Folder, cx))),
            )
            .child(
                Btn::secondary(
                    "multi-run-env",
                    format!("Environment{}", chosen(&self.env)),
                    p,
                )
                .on(cx.listener(|this, _e, _w, cx| this.open_choices(Choices::Environment, cx))),
            )
            .child(
                Btn::secondary("multi-run-tag", format!("Tag{}", chosen(&self.tag)), p)
                    .on(cx.listener(|this, _e, _w, cx| this.open_choices(Choices::Tag, cx))),
            );
        let bulk = {
            let shown = shown.clone();
            div()
                .flex()
                .gap_1()
                .items_center()
                .child(
                    Btn::secondary("multi-run-all", "Select shown", p).on(cx.listener(
                        move |this, _e, _w, cx| {
                            if !this
                                .selection
                                .select_shown(&this.rows, &shown, &this.watched)
                            {
                                this.notice = Some(format!(
                                    "A run takes {MAX_TARGETS_PER_RUN} hosts at most."
                                ));
                            }
                            cx.notify();
                        },
                    )),
                )
                .child(Btn::secondary("multi-run-none", "Clear", p).on(cx.listener(
                    |this, _e, _w, cx| {
                        this.selection.clear();
                        cx.notify();
                    },
                )))
                .child(message(
                    format!("{} selected", self.selection.len()),
                    p.text_dim,
                ))
        };
        let me = cx.entity();
        let pal = *p;
        let count = shown.len();
        let list = virtual_list(
            "multi-run-hosts",
            count,
            &self.host_scroll,
            p,
            move |range, _w, cx| {
                let this = me.read(cx);
                range
                    .filter_map(|i| {
                        let row = this.rows.get(*shown.get(i)?)?;
                        let watched = this.watched.contains(&row.id);
                        let mut name = display_text(&row.title, 60);
                        if row.is_prod() {
                            name.push_str("  PROD");
                        }
                        if watched {
                            name.push_str("  WATCH ONLY");
                        }
                        let sub = display_text(&format!("{} {}", row.group_path, row.host), 80);
                        let id = row.id.clone();
                        let me = me.clone();
                        Some(
                            div()
                                .h(px(ROW_HEIGHT))
                                .overflow_hidden()
                                .child(checkbox(
                                    ("multi-run-host", i),
                                    name,
                                    !watched && this.selection.contains(&row.id),
                                    !watched,
                                    &pal,
                                    move |_e, _w, cx| {
                                        me.update(cx, |this, cx| {
                                            if !this.selection.toggle(&id) {
                                                this.notice = Some(format!(
                                                    "A run takes {MAX_TARGETS_PER_RUN} hosts at most."
                                                ));
                                            }
                                            cx.notify();
                                        });
                                    },
                                ))
                                .child(
                                    div()
                                        .pl(px(26.0))
                                        .text_size(srem(T_CAPTION))
                                        .text_color(hsla(pal.text_dim))
                                        .child(sub),
                                )
                                .into_any_element(),
                        )
                    })
                    .collect()
            },
        );
        left = left
            .child(self.filter.clone())
            .child(filters)
            .child(bulk)
            .child(div().h(px(LIST_HEIGHT - 80.0)).child(list));
        left.into_any_element()
    }

    fn render_results(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let me = cx.entity();
        let pal = *p;
        let count = self.run.as_ref().map_or(0, |r| r.rows.len());
        let list = virtual_list(
            "multi-run-results",
            count,
            &self.host_scroll,
            p,
            move |range, _w, cx| {
                let this = me.read(cx);
                let Some(run) = &this.run else {
                    return Vec::new();
                };
                range
                    .filter_map(|i| {
                        let row = run.rows.get(i)?;
                        let color = if row.status.is_failed() {
                            pal.danger
                        } else if row.status.is_success() {
                            pal.ok
                        } else {
                            pal.text_dim
                        };
                        let mut status = row.status.short_label();
                        if let Some(o) = &row.outcome {
                            status.push_str(&format!("  {} ms", o.duration_ms));
                        }
                        let mut name = display_text(&row.host.label, 60);
                        if row.host.is_prod {
                            name.push_str("  PROD");
                        }
                        let (pick, stop) = (me.clone(), me.clone());
                        let id = row.host.id.clone();
                        let cancellable = row.outcome.is_none();
                        Some(
                            div()
                                .id(("multi-run-result", i))
                                .h(px(ROW_HEIGHT))
                                .px(px(6.0))
                                .flex()
                                .items_center()
                                .justify_between()
                                .rounded(px(R_CONTROL))
                                .cursor_pointer()
                                .tab_index(0)
                                .bg(hsla(if i == this.selected_result {
                                    pal.selected
                                } else {
                                    pal.raised
                                }))
                                .on_click(move |_e, _w, cx| {
                                    pick.update(cx, |this, cx| {
                                        this.selected_result = i;
                                        this.lines = None;
                                        cx.notify();
                                    });
                                })
                                .child(
                                    div().min_w_0().overflow_hidden().child(name).child(
                                        div()
                                            .text_size(srem(T_CAPTION))
                                            .text_color(hsla(color))
                                            .child(status),
                                    ),
                                )
                                .children(cancellable.then(|| {
                                    Btn::secondary(("multi-run-stop", i), "Cancel", &pal).on(
                                        move |_e, _w, cx| {
                                            cx.stop_propagation();
                                            stop.update(cx, |this, cx| this.cancel_host(&id, cx));
                                        },
                                    )
                                }))
                                .into_any_element(),
                        )
                    })
                    .collect()
            },
        );
        div().h(px(LIST_HEIGHT)).child(list).into_any_element()
    }

    fn render_right(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (lines, summary) = self.inspect();
        let mut right = div().flex().flex_col().gap_1().flex_1().min_w_0();
        if self.run.is_none() {
            return right
                .child(message(
                    "Select hosts, type a command and select Run. A host with a Watch only pane open is left out.",
                    p.text_dim,
                ))
                .into_any_element();
        }
        let view = self.view;
        let tab = |id: &'static str, label: &'static str, mine: View| {
            let kind = if view == mine {
                Btn::primary(id, label, p)
            } else {
                Btn::secondary(id, label, p)
            };
            kind.on(cx.listener(move |this, _e, _w, cx| {
                this.view = mine;
                this.lines = None;
                cx.notify();
            }))
        };
        right = right.child(message(summary, p.text_dim)).child(
            div()
                .flex()
                .gap_1()
                .child(tab("multi-run-output", "Output", View::Output))
                .child(tab("multi-run-diff", "Diff", View::Diff)),
        );
        if self.view == View::Diff {
            let norm = self.norm;
            let toggle =
                |id: &'static str, label: &'static str, on: bool, change: fn(&mut NormOptions)| {
                    checkbox(id, label, on, true, p, {
                        let me = cx.entity();
                        move |_e, _w, cx| {
                            me.update(cx, |this, cx| {
                                change(&mut this.norm);
                                this.lines = None;
                                cx.notify();
                            });
                        }
                    })
                };
            right = right.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(toggle(
                        "multi-run-ws",
                        "Ignore spaces",
                        norm.ignore_whitespace,
                        |n| n.ignore_whitespace = !n.ignore_whitespace,
                    ))
                    .child(toggle(
                        "multi-run-ts",
                        "Ignore times",
                        norm.ignore_timestamps,
                        |n| n.ignore_timestamps = !n.ignore_timestamps,
                    ))
                    .child(toggle(
                        "multi-run-ips",
                        "Ignore hosts and IPs",
                        norm.ignore_hosts_ips,
                        |n| n.ignore_hosts_ips = !n.ignore_hosts_ips,
                    ))
                    .child(
                        Btn::secondary("multi-run-baseline", "Set as baseline", p).on(cx.listener(
                            |this, _e, _w, cx| {
                                this.baseline = Some(this.selected_result);
                                this.lines = None;
                                cx.notify();
                            },
                        )),
                    ),
            );
        }
        let pal = *p;
        let count = lines.len();
        let height = if self.view == View::Diff {
            250.0
        } else {
            300.0
        };
        right
            .child(div().h(px(height)).child(virtual_list(
                "multi-run-lines",
                count,
                &self.line_scroll,
                p,
                move |range, _w, _cx| {
                    range
                        .filter_map(|i| {
                            let line = lines.get(i)?;
                            let color = match line.chars().next() {
                                Some('+') => pal.ok,
                                Some('-') => pal.danger,
                                _ => pal.text,
                            };
                            Some(
                                div()
                                    .h(px(LINE_HEIGHT))
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_size(srem(T_SMALL))
                                    .font_family("monospace")
                                    .text_color(hsla(color))
                                    .child(display_text(line, 400))
                                    .into_any_element(),
                            )
                        })
                        .collect()
                },
            )))
            .into_any_element()
    }
}

impl Render for MultiRunnerDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for field in [&self.filter, &self.command, &self.parallel, &self.limit] {
            field.update(cx, |f, _| f.set_palette(p));
        }
        let busy = self.busy();
        let running = self.running();
        let done = self.run.as_ref().is_some_and(|r| r.finished);
        let retryable = self.run.as_ref().filter(|r| r.finished).map_or(0, |r| {
            let all: Vec<_> = r
                .rows
                .iter()
                .map(|r| (r.host.id.clone(), r.status.clone()))
                .collect();
            retry_ids(&all).len()
        });
        let small = |label: &'static str, field: &Entity<TextField>| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(label)
                .child(div().w(px(56.0)).child(field.clone()))
        };
        let mut controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                Btn::secondary("multi-run-quick", "Quick commands", &p)
                    .enabled(!busy)
                    .on(cx.listener(|this, _e, _w, cx| this.open_choices(Choices::Quick, cx))),
            )
            .child(small("Parallel", &self.parallel))
            .child(small("Time limit (s)", &self.limit))
            .child(
                Btn::primary(
                    "multi-run-go",
                    if self.preparing { "Checking..." } else { "Run" },
                    &p,
                )
                .enabled(!busy)
                .on(cx.listener(|this, _e, _w, cx| this.run_clicked(cx))),
            );
        if running {
            controls = controls.child(
                Btn::danger("multi-run-cancel", "Cancel all", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.cancel_all(cx))),
            );
        }
        if retryable > 0 {
            controls = controls.child(
                Btn::secondary("multi-run-retry", format!("Retry failed ({retryable})"), &p)
                    .on(cx.listener(|this, _e, _w, cx| this.retry_failed(cx))),
            );
        }
        let left = self.render_left(&p, cx);
        let right = self.render_right(&p, cx);
        let body = div()
            .id("multi-run-body")
            .flex()
            .flex_col()
            .gap_2()
            .min_h_0()
            .overflow_y_scroll()
            .child(self.command.clone())
            .child(controls)
            .children(
                self.notice
                    .clone()
                    .map(|n| message(display_text(&n, 400), p.warn)),
            )
            .child(div().flex().gap_2().child(left).child(right));

        let mut footer = dialog_footer_centered();
        if done {
            footer = footer
                .child(
                    Btn::secondary("multi-run-back", "Back to hosts", &p)
                        .on(cx.listener(|this, _e, _w, cx| this.back_to_hosts(cx))),
                )
                .child(
                    Btn::secondary("multi-run-md", "Export Markdown...", &p)
                        .on(cx.listener(|this, _e, _w, cx| this.save(ExportKind::Markdown, cx))),
                )
                .child(
                    Btn::secondary("multi-run-json", "Export JSON...", &p)
                        .on(cx.listener(|this, _e, _w, cx| this.save(ExportKind::Json, cx))),
                )
                .child(
                    Btn::secondary("multi-run-csv", "Export CSV...", &p)
                        .on(cx.listener(|this, _e, _w, cx| this.save(ExportKind::Csv, cx))),
                )
                .child(
                    Btn::secondary("multi-run-copy", "Copy", &p)
                        .on(cx.listener(|this, _e, _w, cx| this.copy(cx))),
                )
                .child(
                    Btn::secondary("multi-run-fleet", "Open in Fleet Diff drawer", &p)
                        .on(cx.listener(|this, _e, _w, cx| this.open_in_fleet_diff(cx))),
                );
        }
        let close = if running { "Stop and close" } else { "Close" };
        footer = footer.child(Btn::secondary("multi-run-close", close, &p).on(cx.listener(
            |this, _e, _w, cx| {
                this.cancel_run();
                cx.emit(AppRequest::CloseDialog);
            },
        )));

        dialog_root(
            "multi-host-runner",
            &self.focus,
            cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
                    this.escape(cx);
                    cx.stop_propagation();
                }
            }),
        )
        .child(modal_frame(
            &p,
            window,
            "Multi-host runner",
            900.0,
            body.into_any_element(),
            Some(footer.into_any_element()),
        ))
    }
}

#[cfg(all(test, not(windows)))]
mod tests;
