//! Local Docker & Kubernetes container discovery dialog (`DialogKind::Containers`, `Action::Containers`).
//!
//! Lists containers/pods with refresh and live filter, Kubernetes context & namespace switcher
//! (scoped to NekoTerm without mutating global kubeconfig), live pod log tailing (`kubectl logs`
//! in a Watch-Only local PTY tab), and an ephemeral localhost-only `kubectl port-forward` manager.

use crate::app::{AppRequest, bg, bg_in};
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer_centered, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_SMALL};
use crate::ui::select::{Select, SelectEvent, SelectOption};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, checkbox, message, section_title};
use futures::StreamExt;
use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent, ListAlignment,
    ListState, ParentElement, Render, Styled, Subscription, Task, Window, div, px,
};
use nekoterm_core::containers::{
    self, AttachTarget, DEFAULT_SHELL, DiscoveryResult, DockerContainer, KubeLogOptions, KubePod,
    KubePortForwardManager, KubeQuery, PortForwardBind, PortForwardId, PortForwardSnapshot,
    PortForwardSpec, PortForwardState, PortForwardSubscription, ToolStatus, docker_context_label,
};
use std::sync::Arc;

/// What one listed container or pod offers for interactive shell attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowAttach {
    /// One button: a shell in this target.
    One(AttachTarget),
    /// A pod with several containers: one button per container, labelled with its name.
    Pick(Vec<(String, AttachTarget)>),
    /// No attach (a pod that is not running, a paused container, ...): why, shown in the row.
    Unavailable(String),
}

/// What a listed Docker container offers: attach only when it is running.
pub fn docker_row(c: &DockerContainer) -> RowAttach {
    match c.attach_target(DEFAULT_SHELL) {
        Ok(t) => RowAttach::One(t),
        Err(why) => RowAttach::Unavailable(why),
    }
}

/// What a listed pod offers: attach only when it is running; a choice when it has several
/// containers.
pub fn pod_row(pod: &KubePod) -> RowAttach {
    match pod.attach_choices(DEFAULT_SHELL) {
        Err(why) => RowAttach::Unavailable(why),
        Ok(mut targets) if targets.len() == 1 => match targets.pop() {
            Some(t) => RowAttach::One(t),
            None => RowAttach::Unavailable("no container".into()),
        },
        Ok(targets) => RowAttach::Pick(
            targets
                .into_iter()
                .map(|t| {
                    let label = match &t {
                        AttachTarget::Kubernetes {
                            container: Some(c), ..
                        } => c.clone(),
                        _ => String::new(),
                    };
                    (label, t)
                })
                .collect(),
        ),
    }
}

/// Parse user-typed remote and optional local ports for `kubectl port-forward`.
///
/// Remote port is required (`1..=65535`). Empty local port defaults to `0` (ephemeral OS port).
pub fn parse_port_forward_ports(
    remote_raw: &str,
    local_raw: &str,
) -> Result<(u16, u16), &'static str> {
    let remote: u16 = remote_raw
        .trim()
        .parse()
        .map_err(|_| "Remote port must be a number between 1 and 65535.")?;
    if remote == 0 {
        return Err("Remote port must be between 1 and 65535.");
    }
    let local_trimmed = local_raw.trim();
    let local: u16 = if local_trimmed.is_empty() {
        0
    } else {
        local_trimmed
            .parse()
            .map_err(|_| "Local port must be empty (auto) or 0..=65535.")?
    };
    Ok((local, remote))
}

/// A section title that names the context its list was made under.
fn context_heading(tool: &str, context: Option<String>) -> String {
    match context.as_deref() {
        Some(c) => format!("{tool} \u{b7} context {}", display_text(c, 48)),
        None => format!("{tool} \u{b7} no current context set"),
    }
}

/// One flattened row in the virtualized [`ContainersDialog`] list.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ContainerListRow {
    SectionTitle(String),
    Notice { text: String, warn: bool },
    Empty(&'static str),
    Docker { data_ix: usize, row_ix: usize },
    Kube { data_ix: usize, row_ix: usize },
}

#[derive(Clone, Debug, Default)]
struct ContainerRowsCache {
    has_result: bool,
    result_gen: u64,
    result_sig: (usize, usize, usize, usize),
    query: String,
    rows: Vec<ContainerListRow>,
}

fn docker_matches(c: &DockerContainer, q: &str) -> bool {
    q.is_empty()
        || c.display_name.to_lowercase().contains(q)
        || c.image.to_lowercase().contains(q)
        || c.id.to_lowercase().contains(q)
}

fn pod_matches(p: &KubePod, q: &str) -> bool {
    q.is_empty()
        || p.namespace.to_lowercase().contains(q)
        || p.name.to_lowercase().contains(q)
        || p.containers.iter().any(|c| c.to_lowercase().contains(q))
}

fn flatten_container_rows(res: &DiscoveryResult, query: &str) -> Vec<ContainerListRow> {
    let q = query.trim().to_lowercase();
    let mut rows = Vec::new();
    rows.push(ContainerListRow::SectionTitle(context_heading(
        "Docker",
        res.docker_context
            .as_deref()
            .map(|c| docker_context_label(Some(c), res.docker_host_set)),
    )));
    match &res.docker_status {
        ToolStatus::Unavailable => {
            rows.push(ContainerListRow::Notice {
                text: "Docker CLI is not installed.".into(),
                warn: false,
            });
        }
        ToolStatus::Error(err) => {
            rows.push(ContainerListRow::Notice {
                text: format!("Docker: {err}"),
                warn: true,
            });
        }
        ToolStatus::Ok => {
            if let Some(n) = containers::cut_notice(res.docker_cut) {
                rows.push(ContainerListRow::Notice {
                    text: n,
                    warn: true,
                });
            }
            let mut row_ix = 0usize;
            for (data_ix, c) in res.docker.iter().enumerate() {
                if docker_matches(c, &q) {
                    rows.push(ContainerListRow::Docker { data_ix, row_ix });
                    row_ix += 1;
                }
            }
            if row_ix == 0 {
                rows.push(ContainerListRow::Empty("No Docker containers match."));
            }
        }
    }

    let kube_heading = match (&res.kube_context, &res.kube_namespace_filter) {
        (Some(c), Some(ns)) => format!(
            "Kubernetes pods \u{b7} {} \u{b7} ns {}",
            display_text(c, 36),
            display_text(ns, 24)
        ),
        (Some(c), None) => context_heading("Kubernetes pods", Some(c.clone())),
        (None, Some(ns)) => format!("Kubernetes pods \u{b7} ns {}", display_text(ns, 24)),
        (None, None) => context_heading("Kubernetes pods", None),
    };
    rows.push(ContainerListRow::SectionTitle(kube_heading));
    match &res.kube_status {
        ToolStatus::Unavailable => {
            rows.push(ContainerListRow::Notice {
                text: "kubectl CLI is not installed.".into(),
                warn: false,
            });
        }
        ToolStatus::Error(err) => {
            rows.push(ContainerListRow::Notice {
                text: format!("kubectl: {err}"),
                warn: true,
            });
        }
        ToolStatus::Ok => {
            if let Some(n) = containers::cut_notice(res.kube_cut) {
                rows.push(ContainerListRow::Notice {
                    text: n,
                    warn: true,
                });
            }
            let mut row_ix = 0usize;
            for (data_ix, pod) in res.kube.iter().enumerate() {
                if pod_matches(pod, &q) {
                    rows.push(ContainerListRow::Kube { data_ix, row_ix });
                    row_ix += 1;
                }
            }
            if row_ix == 0 {
                rows.push(ContainerListRow::Empty("No Kubernetes pods match."));
            }
        }
    }
    rows
}

impl ContainerRowsCache {
    /// Rebuild flattened rows only when `result` or `query` changed.
    /// Returns `true` when rebuilt (so `ListState` should be reset).
    fn sync(&mut self, result_gen: u64, result: Option<&DiscoveryResult>, query: &str) -> bool {
        let Some(res) = result else {
            if !self.has_result {
                return false;
            }
            self.has_result = false;
            self.result_gen = result_gen;
            self.result_sig = (0, 0, 0, 0);
            self.rows.clear();
            return true;
        };
        let sig = (
            res.docker.as_ptr() as usize,
            res.docker.len(),
            res.kube.as_ptr() as usize,
            res.kube.len(),
        );
        if self.has_result
            && self.result_gen == result_gen
            && self.result_sig == sig
            && self.query == query
        {
            return false;
        }
        self.rows = flatten_container_rows(res, query);
        self.has_result = true;
        self.result_gen = result_gen;
        self.result_sig = sig;
        self.query.clear();
        self.query.push_str(query);
        true
    }
}

fn tail_select_options() -> Vec<SelectOption> {
    vec![
        SelectOption::new("100", "Last 100"),
        SelectOption::new("200", "Last 200"),
        SelectOption::new("500", "Last 500"),
        SelectOption::new("1000", "Last 1000"),
        SelectOption::new("", "All lines"),
    ]
}

fn parse_tail_value(v: &str) -> Option<u32> {
    let t = v.trim();
    if t.is_empty() {
        None
    } else {
        t.parse::<u32>().ok()
    }
}

pub struct ContainersDialog {
    filter: Entity<TextField>,
    kube_context_select: Entity<Select>,
    kube_namespace_select: Entity<Select>,
    selected_kube_context: Option<String>,
    selected_kube_namespace: Option<String>,
    log_follow: bool,
    log_timestamps: bool,
    log_previous: bool,
    log_tail_lines: Option<u32>,
    log_tail_select: Entity<Select>,
    /// Inline port-forward form state for one selected Running pod.
    forwarding_pod: Option<KubePod>,
    pf_remote_port: Entity<TextField>,
    pf_local_port: Entity<TextField>,
    pf_error: Option<String>,
    pf_submitting: bool,
    pf_manager: Arc<KubePortForwardManager>,
    forwards: Vec<PortForwardSnapshot>,
    _pf_sub: PortForwardSubscription,
    _pf_task: Task<()>,
    loading: bool,
    /// Monotonic refresh counter so stale background responses from an older context/namespace
    /// switch never overwrite a newer selection.
    refresh_gen: u64,
    attached: crate::ui::in_flight::InFlight,
    result: Option<DiscoveryResult>,
    result_gen: u64,
    cache: ContainerRowsCache,
    /// When `result` arrived: the footer says how old the listing is.
    listed_at: Option<std::time::Instant>,
    /// Redraws the footer's age line while a listing is shown.
    age_tick: Option<gpui::Task<()>>,
    list_state: ListState,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for ContainersDialog {}

impl Focusable for ContainersDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Filter Docker containers by case-insensitive substring against id, name, or image.
#[cfg(test)]
pub fn filter_docker<'a>(items: &'a [DockerContainer], query: &str) -> Vec<&'a DockerContainer> {
    let q = query.trim().to_lowercase();
    items.iter().filter(|c| docker_matches(c, &q)).collect()
}

/// Filter Kubernetes pods by case-insensitive substring against namespace, name, or containers.
#[cfg(test)]
pub fn filter_pods<'a>(items: &'a [KubePod], query: &str) -> Vec<&'a KubePod> {
    let q = query.trim().to_lowercase();
    items.iter().filter(|p| pod_matches(p, &q)).collect()
}

impl ContainersDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let p = palette::current(cx);
        let filter = cx.new(|cx| {
            TextField::new("containers-filter", cx).placeholder("Filter containers and pods...")
        });
        let kube_context_select = cx.new(|cx| {
            let mut s = Select::new(
                vec![SelectOption::new("", "Context: default")],
                Some(String::new()),
                p,
                cx,
            );
            s.set_width(px(195.0));
            s
        });
        let kube_namespace_select = cx.new(|cx| {
            let mut s = Select::new(
                vec![SelectOption::new("", "All namespaces")],
                Some(String::new()),
                p,
                cx,
            );
            s.set_width(px(155.0));
            s
        });
        let log_tail_select = cx.new(|cx| {
            let mut s = Select::new(tail_select_options(), Some("200".to_string()), p, cx);
            s.set_width(px(105.0));
            s
        });
        let pf_remote_port = cx.new(|cx| {
            TextField::new("kube-pf-remote-port", cx).placeholder("Remote port (e.g. 8080)")
        });
        let pf_local_port =
            cx.new(|cx| TextField::new("kube-pf-local-port", cx).placeholder("Local port (auto)"));

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(
            &filter,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => {
                    this.sync_cache(cx);
                    cx.notify();
                }
                FieldEvent::Submit => {}
                FieldEvent::Cancel => this.cancel_pressed(window, cx),
            },
        ));
        subs.push(
            cx.subscribe(&kube_context_select, |this, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(val) = ev;
                let next = (!val.is_empty()).then(|| val.clone());
                if this.selected_kube_context != next {
                    this.selected_kube_context = next;
                    this.selected_kube_namespace = None;
                    this.forwarding_pod = None;
                    this.pf_error = None;
                    // Immediately clear stale namespaces from the old context while refreshing.
                    this.kube_namespace_select.update(cx, |s, cx| {
                        s.set_options(vec![SelectOption::new("", "All namespaces")], cx);
                        s.set_selected(Some(""), cx);
                    });
                    this.refresh_kube_only(cx);
                }
            }),
        );
        subs.push(
            cx.subscribe(&kube_namespace_select, |this, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(val) = ev;
                let next = (!val.is_empty()).then(|| val.clone());
                if this.selected_kube_namespace != next {
                    this.selected_kube_namespace = next;
                    this.forwarding_pod = None;
                    this.pf_error = None;
                    this.refresh_kube_only(cx);
                }
            }),
        );
        subs.push(
            cx.subscribe(&log_tail_select, |this, _s, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(val) = ev;
                this.log_tail_lines = parse_tail_value(val);
                cx.notify();
            }),
        );
        subs.push(cx.subscribe_in(
            &pf_remote_port,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Submit => this.submit_port_forward(window, cx),
                FieldEvent::Cancel => this.cancel_port_forward(window, cx),
                FieldEvent::Changed => {
                    this.pf_error = None;
                    cx.notify();
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &pf_local_port,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Submit => this.submit_port_forward(window, cx),
                FieldEvent::Cancel => this.cancel_port_forward(window, cx),
                FieldEvent::Changed => {
                    this.pf_error = None;
                    cx.notify();
                }
            },
        ));

        let pf_manager = crate::window_hub::kube_port_forwards(cx)
            .unwrap_or_else(|| Arc::new(KubePortForwardManager::new()));
        let forwards = pf_manager.list();
        let (pf_tx, mut pf_rx) = futures::channel::mpsc::unbounded::<()>();
        let pf_sub = pf_manager.subscribe(Arc::new(move || {
            let _ = pf_tx.unbounded_send(());
        }));
        let pf_task = cx.spawn(async move |this, cx| {
            while pf_rx.next().await.is_some() {
                // Coalesce burst updates before notifying GPUI.
                while pf_rx.try_recv().is_ok() {}
                let ok = this
                    .update(cx, |d, cx| {
                        d.forwards = d.pf_manager.list();
                        cx.notify();
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        });

        filter.update(cx, |f, _| f.focus(window));
        let mut d = ContainersDialog {
            filter,
            kube_context_select,
            kube_namespace_select,
            selected_kube_context: None,
            selected_kube_namespace: None,
            log_follow: true,
            log_timestamps: false,
            log_previous: false,
            log_tail_lines: Some(200),
            log_tail_select,
            forwarding_pod: None,
            pf_remote_port,
            pf_local_port,
            pf_error: None,
            pf_submitting: false,
            pf_manager,
            forwards,
            _pf_sub: pf_sub,
            _pf_task: pf_task,
            loading: false,
            refresh_gen: 0,
            attached: Default::default(),
            result: None,
            result_gen: 0,
            cache: ContainerRowsCache::default(),
            listed_at: None,
            age_tick: None,
            list_state: ListState::new(0, ListAlignment::Top, px(200.0)),
            focus: cx.focus_handle(),
            _subs: subs,
        };
        d.refresh(cx);
        d
    }

    fn sync_cache(&mut self, cx: &App) {
        let query = self.filter.read(cx).text().to_string();
        if self
            .cache
            .sync(self.result_gen, self.result.as_ref(), &query)
        {
            self.list_state.reset(self.cache.rows.len());
        }
    }

    fn sync_kube_selects(&mut self, cx: &mut Context<Self>) {
        let Some(res) = self.result.as_ref() else {
            return;
        };
        let mut ctx_opts: Vec<SelectOption> = res
            .kube_contexts
            .iter()
            .map(|c| SelectOption::new(c.clone(), display_text(c, 42)))
            .collect();
        let active_ctx = res.kube_context.clone().unwrap_or_default();
        if ctx_opts.is_empty() {
            ctx_opts.push(SelectOption::new(
                active_ctx.clone(),
                if active_ctx.is_empty() {
                    "No context".to_string()
                } else {
                    display_text(&active_ctx, 42)
                },
            ));
        }
        self.kube_context_select.update(cx, |s, cx| {
            s.set_options(ctx_opts, cx);
            s.set_selected(Some(&active_ctx), cx);
        });

        let mut ns_opts = vec![SelectOption::new("", "All namespaces")];
        for ns in &res.kube_namespaces {
            ns_opts.push(SelectOption::new(ns.clone(), display_text(ns, 32)));
        }
        let active_ns = res.kube_namespace_filter.clone().unwrap_or_default();
        self.kube_namespace_select.update(cx, |s, cx| {
            s.set_options(ns_opts, cx);
            s.set_selected(Some(&active_ns), cx);
        });
    }

    fn current_kube_query(&self) -> KubeQuery {
        KubeQuery {
            context: self.selected_kube_context.clone(),
            namespace: self.selected_kube_namespace.clone(),
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let generation = self.refresh_gen;
        let query = self.current_kube_query();
        self.loading = true;
        cx.notify();
        bg(
            cx,
            move || containers::discover_all_for(&query),
            move |this, result, cx| {
                if this.refresh_gen != generation {
                    return;
                }
                this.loading = false;
                this.selected_kube_context = result.kube_context.clone();
                this.selected_kube_namespace = result.kube_namespace_filter.clone();
                this.result = Some(result);
                this.recheck_forwarding_pod();
                this.result_gen = this.result_gen.wrapping_add(1);
                this.sync_kube_selects(cx);
                this.sync_cache(cx);
                this.listed_at = Some(std::time::Instant::now());
                crate::host_discovery_ui::ensure_age_tick(&mut this.age_tick, cx);
                cx.notify();
            },
        );
    }

    fn refresh_kube_only(&mut self, cx: &mut Context<Self>) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let generation = self.refresh_gen;
        let query = self.current_kube_query();
        self.loading = true;
        cx.notify();
        bg(
            cx,
            move || containers::discover_kubectl_for(&query),
            move |this, kube_res, cx| {
                if this.refresh_gen != generation {
                    return;
                }
                this.loading = false;
                this.selected_kube_context = kube_res.context.clone();
                this.selected_kube_namespace = kube_res.namespace_filter.clone();
                if let Some(res) = this.result.as_mut() {
                    res.kube_status = kube_res.status;
                    res.kube_context = kube_res.context;
                    res.kube_contexts = kube_res.contexts;
                    res.kube_namespaces = kube_res.namespaces;
                    res.kube_namespace_filter = kube_res.namespace_filter;
                    res.kube = kube_res.pods;
                    res.kube_cut = kube_res.cut;
                } else {
                    this.result = Some(DiscoveryResult {
                        docker_status: ToolStatus::Unavailable,
                        docker_context: None,
                        docker_host_set: false,
                        docker: Vec::new(),
                        docker_cut: false,
                        kube_status: kube_res.status,
                        kube_context: kube_res.context,
                        kube_contexts: kube_res.contexts,
                        kube_namespaces: kube_res.namespaces,
                        kube_namespace_filter: kube_res.namespace_filter,
                        kube: kube_res.pods,
                        kube_cut: kube_res.cut,
                    });
                }
                this.recheck_forwarding_pod();
                this.result_gen = this.result_gen.wrapping_add(1);
                this.sync_kube_selects(cx);
                this.sync_cache(cx);
                this.listed_at = Some(std::time::Instant::now());
                crate::host_discovery_ui::ensure_age_tick(&mut this.age_tick, cx);
                cx.notify();
            },
        );
    }

    /// Clear `forwarding_pod` if the pod is no longer listed as Running in the current snapshot.
    fn recheck_forwarding_pod(&mut self) {
        let Some(fp) = self.forwarding_pod.as_ref() else {
            return;
        };
        let still_running = self.result.as_ref().is_some_and(|res| {
            res.kube.iter().any(|p| {
                p.status == "Running"
                    && p.context == fp.context
                    && p.namespace == fp.namespace
                    && p.name == fp.name
            })
        });
        if !still_running {
            self.forwarding_pod = None;
            self.pf_error = None;
        }
    }

    fn attach(&mut self, target: AttachTarget, cx: &mut Context<Self>) {
        if !self.attached.begin() {
            return;
        }
        cx.emit(AppRequest::AttachContainer(target));
        cx.emit(AppRequest::CloseDialog);
    }

    fn open_pod_logs(&mut self, pod: &KubePod, container: Option<String>, cx: &mut Context<Self>) {
        if !self.attached.begin() {
            return;
        }
        let opts = KubeLogOptions {
            context: pod.context.clone(),
            namespace: pod.namespace.clone(),
            pod: pod.name.clone(),
            container,
            follow: self.log_follow,
            timestamps: self.log_timestamps,
            tail_lines: self.log_tail_lines,
            previous: self.log_previous,
        };
        cx.emit(AppRequest::TailKubeLogs(opts));
        cx.emit(AppRequest::CloseDialog);
    }

    fn begin_port_forward(&mut self, pod: KubePod, window: &mut Window, cx: &mut Context<Self>) {
        self.forwarding_pod = Some(pod);
        self.pf_error = None;
        self.pf_remote_port.update(cx, |f, cx| f.set_text("", cx));
        self.pf_local_port.update(cx, |f, cx| f.set_text("", cx));
        self.pf_remote_port.update(cx, |f, _| f.focus(window));
        cx.notify();
    }

    fn cancel_port_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.forwarding_pod = None;
        self.pf_error = None;
        self.filter.update(cx, |f, _| f.focus(window));
        cx.notify();
    }

    /// Escape dismisses an open port-forward form first (refocusing the filter); the next Escape
    /// closes the dialog.
    fn cancel_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.forwarding_pod.is_some() {
            self.cancel_port_forward(window, cx);
        } else {
            cx.emit(AppRequest::CloseDialog);
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.cancel_pressed(window, cx);
            cx.stop_propagation();
        }
    }

    fn submit_port_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pf_submitting {
            return;
        }
        let Some(pod) = self.forwarding_pod.clone() else {
            return;
        };
        let remote_raw = self.pf_remote_port.read(cx).text().to_string();
        let local_raw = self.pf_local_port.read(cx).text().to_string();
        let (local_port, remote_port) = match parse_port_forward_ports(&remote_raw, &local_raw) {
            Ok(p) => p,
            Err(msg) => {
                self.pf_error = Some(msg.to_string());
                cx.notify();
                return;
            }
        };
        let spec = PortForwardSpec {
            context: pod.context,
            namespace: pod.namespace,
            pod: pod.name,
            local_port,
            remote_port,
            bind_address: PortForwardBind::Localhost,
        };
        self.pf_submitting = true;
        self.pf_error = None;
        cx.notify();
        let mgr = Arc::clone(&self.pf_manager);
        bg_in(
            window,
            cx,
            move || mgr.start(spec),
            |this, res, window, cx| {
                this.pf_submitting = false;
                match res {
                    Ok(_) => {
                        this.forwarding_pod = None;
                        this.pf_error = None;
                        this.forwards = this.pf_manager.list();
                        this.filter.update(cx, |f, _| f.focus(window));
                        cx.notify();
                    }
                    Err(err) => {
                        this.pf_error = Some(err);
                        cx.notify();
                    }
                }
            },
        );
    }

    fn stop_port_forward(&mut self, id: PortForwardId, cx: &mut Context<Self>) {
        let mgr = Arc::clone(&self.pf_manager);
        bg(
            cx,
            move || {
                mgr.stop(id);
            },
            |this, (), cx| {
                this.forwards = this.pf_manager.list();
                cx.notify();
            },
        );
    }

    fn dismiss_port_forward(&mut self, id: PortForwardId, cx: &mut Context<Self>) {
        self.pf_manager.dismiss(id);
        self.forwards = self.pf_manager.list();
        cx.notify();
    }

    fn stop_all_port_forwards(&mut self, cx: &mut Context<Self>) {
        let mgr = Arc::clone(&self.pf_manager);
        bg(
            cx,
            move || {
                mgr.stop_all();
            },
            |this, (), cx| {
                this.forwards = this.pf_manager.list();
                cx.notify();
            },
        );
    }
}

impl ContainersDialog {
    /// One listed Docker container or Kubernetes pod row.
    #[allow(clippy::too_many_arguments)]
    fn row(
        &self,
        id: (&'static str, usize),
        name: String,
        detail: String,
        what: RowAttach,
        kube_pod: Option<&KubePod>,
        p: &crate::ui::palette::Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let enabled = !self.attached.is_running();
        let key = format!("{}-{}", id.0, id.1);
        let mut info = div()
            .flex_1()
            .min_w_0()
            .vbox()
            .child(div().truncate().child(name))
            .child(
                div()
                    .truncate()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(detail),
            );
        let mut controls = div().hbox().flex_wrap().gap(px(6.0));
        match what {
            RowAttach::One(target) => {
                controls = controls.child(
                    Btn::secondary(
                        ElementId::Name(format!("{key}-attach").into()),
                        "Attach shell",
                        p,
                    )
                    .enabled(enabled)
                    .on(cx.listener(move |this, _e, _w, cx| this.attach(target.clone(), cx))),
                );
            }
            RowAttach::Pick(choices) => {
                info = info.child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child("Several containers: pick one for the shell."),
                );
                for (j, (label, target)) in choices.into_iter().enumerate() {
                    controls = controls.child(
                        Btn::secondary(
                            ElementId::Name(format!("{key}-attach-{j}").into()),
                            format!("Shell in {}", display_text(&label, 24)),
                            p,
                        )
                        .enabled(enabled)
                        .on(cx.listener(move |this, _e, _w, cx| this.attach(target.clone(), cx))),
                    );
                }
            }
            RowAttach::Unavailable(why) => {
                info = info.child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.warn))
                        .child(format!("No shell: {}", display_text(&why, 120))),
                );
            }
        }

        // Kubernetes-specific actions: Logs (works even on non-Running pods!) and Forward... (Running pods).
        if let Some(pod) = kube_pod {
            if pod.containers.len() <= 1 {
                let pod_cl = pod.clone();
                let container = pod.containers.first().cloned();
                controls = controls.child(
                    Btn::secondary(ElementId::Name(format!("{key}-logs").into()), "Logs", p)
                        .enabled(enabled)
                        .on(cx.listener(move |this, _e, _w, cx| {
                            this.open_pod_logs(&pod_cl, container.clone(), cx);
                        })),
                );
            } else {
                for (j, cname) in pod.containers.iter().enumerate() {
                    let pod_cl = pod.clone();
                    let cname_cl = cname.clone();
                    controls = controls.child(
                        Btn::secondary(
                            ElementId::Name(format!("{key}-logs-{j}").into()),
                            format!("Logs {}", display_text(cname, 20)),
                            p,
                        )
                        .enabled(enabled)
                        .on(cx.listener(move |this, _e, _w, cx| {
                            this.open_pod_logs(&pod_cl, Some(cname_cl.clone()), cx);
                        })),
                    );
                }
            }

            if pod.status == "Running" {
                let pod_cl = pod.clone();
                controls = controls.child(
                    Btn::secondary(
                        ElementId::Name(format!("{key}-forward").into()),
                        "Forward...",
                        p,
                    )
                    .enabled(enabled)
                    .on(cx.listener(move |this, _e, window, cx| {
                        this.begin_port_forward(pod_cl.clone(), window, cx);
                    })),
                );
            }
        }

        div()
            .id(id)
            .hbox_center()
            .gap(px(8.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.border))
            .child(info)
            .child(controls)
            .into_any_element()
    }

    fn render_kube_toolbar(
        &self,
        p: &crate::ui::palette::Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let res = self.result.as_ref()?;
        if matches!(res.kube_status, ToolStatus::Unavailable) {
            return None;
        }
        let ctx_bar = div()
            .hbox_center()
            .flex_wrap()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("Context:"),
            )
            .child(self.kube_context_select.clone())
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("NS:"),
            )
            .child(self.kube_namespace_select.clone());

        let log_bar = div()
            .hbox_center()
            .flex_wrap()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("Logs:"),
            )
            .child(checkbox(
                "kube-logs-follow",
                "Follow",
                self.log_follow,
                true,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.log_follow = !this.log_follow;
                    cx.notify();
                }),
            ))
            .child(checkbox(
                "kube-logs-ts",
                "Timestamps",
                self.log_timestamps,
                true,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.log_timestamps = !this.log_timestamps;
                    cx.notify();
                }),
            ))
            .child(checkbox(
                "kube-logs-prev",
                "Previous",
                self.log_previous,
                true,
                p,
                cx.listener(|this, _e, _w, cx| {
                    this.log_previous = !this.log_previous;
                    cx.notify();
                }),
            ))
            .child(self.log_tail_select.clone());

        Some(
            div()
                .id("kube-controls-bar")
                .vbox()
                .gap(px(4.0))
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.border))
                .child(ctx_bar)
                .child(log_bar)
                .into_any_element(),
        )
    }

    fn render_port_forward_form(
        &self,
        p: &crate::ui::palette::Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pod = self.forwarding_pod.as_ref()?;
        let ctx_label = match pod.context.as_deref() {
            Some(c) => display_text(c, 32),
            None => "current context".to_string(),
        };
        let mut box_el = div()
            .id("kube-pf-form")
            .vbox()
            .gap(px(6.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.accent))
            .child(div().text_size(px(T_SMALL)).child(format!(
                "Port-forward {}/{} @ {} (bound to 127.0.0.1 only)",
                display_text(&pod.namespace, 32),
                display_text(&pod.name, 48),
                ctx_label
            )))
            .child(
                div()
                    .hbox_center()
                    .gap(px(6.0))
                    .child(div().flex_1().child(self.pf_remote_port.clone()))
                    .child(div().flex_1().child(self.pf_local_port.clone()))
                    .child(
                        Btn::primary(
                            "kube-pf-start",
                            if self.pf_submitting {
                                "Starting..."
                            } else {
                                "Start"
                            },
                            p,
                        )
                        .enabled(!self.pf_submitting)
                        .on(cx
                            .listener(|this, _e, window, cx| this.submit_port_forward(window, cx))),
                    )
                    .child(
                        Btn::secondary("kube-pf-cancel", "Cancel", p)
                            .enabled(!self.pf_submitting)
                            .on(cx.listener(|this, _e, window, cx| {
                                this.cancel_port_forward(window, cx)
                            })),
                    ),
            );
        if let Some(err) = &self.pf_error {
            box_el = box_el.child(message(err.clone(), p.danger));
        }
        Some(box_el.into_any_element())
    }

    fn render_active_port_forwards(
        &self,
        p: &crate::ui::palette::Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.forwards.is_empty() {
            return None;
        }
        let live_count = self.forwards.iter().filter(|f| f.state.is_live()).count();
        let mut header = div().hbox_center().gap(px(8.0)).child(
            div()
                .flex_1()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(format!("Active port forwards ({live_count} running)")),
        );
        if live_count >= 2 {
            header = header.child(
                Btn::secondary("kube-pf-stop-all", "Stop all", p)
                    .on(cx.listener(|this, _e, _w, cx| this.stop_all_port_forwards(cx))),
            );
        }

        let mut list = div()
            .id("kube-pf-list")
            .vbox()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.border))
            .child(header);

        for snap in &self.forwards {
            let id = snap.id;
            let (status_text, status_color) = match &snap.state {
                PortForwardState::Starting => ("Starting...".to_string(), p.text_dim),
                PortForwardState::Active { bound_local_port } => {
                    (format!("127.0.0.1:{bound_local_port}"), p.accent)
                }
                PortForwardState::Failed(msg) => {
                    (format!("Failed: {}", display_text(msg, 80)), p.danger)
                }
                PortForwardState::Stopped => ("Stopped".to_string(), p.text_dim),
            };
            let target = snap.spec.target_label();
            let mut row = div()
                .id(ElementId::Name(format!("kube-pf-row-{}", id.0).into()))
                .hbox_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(status_color))
                        .child(format!("{status_text} \u{2192} {target}")),
                );
            if let Some(addr) = snap.local_address() {
                row = row.child(
                    Btn::secondary(
                        ElementId::Name(format!("kube-pf-copy-{}", id.0).into()),
                        "Copy address",
                        p,
                    )
                    .on(cx.listener(move |_this, _e, _w, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(addr.clone()));
                        cx.emit(AppRequest::Toast(
                            ToastLevel::Info,
                            format!("Copied {addr} to clipboard."),
                        ));
                    })),
                );
            }
            if snap.state.is_live() {
                row = row.child(
                    Btn::secondary(
                        ElementId::Name(format!("kube-pf-stop-{}", id.0).into()),
                        "Stop",
                        p,
                    )
                    .on(cx.listener(move |this, _e, _w, cx| this.stop_port_forward(id, cx))),
                );
            } else {
                row = row.child(
                    Btn::secondary(
                        ElementId::Name(format!("kube-pf-dismiss-{}", id.0).into()),
                        "Dismiss",
                        p,
                    )
                    .on(cx.listener(move |this, _e, _w, cx| this.dismiss_port_forward(id, cx))),
                );
            }
            list = list.child(row);
        }
        Some(list.into_any_element())
    }

    fn render_list_row(
        &self,
        ix: usize,
        p: &crate::ui::palette::Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.cache.rows.get(ix) else {
            return div().into_any_element();
        };
        let inner: AnyElement = match row {
            ContainerListRow::SectionTitle(title) => {
                section_title(title.clone(), p).into_any_element()
            }
            ContainerListRow::Notice { text, warn } => {
                message(text.clone(), if *warn { p.warn } else { p.text_dim }).into_any_element()
            }
            ContainerListRow::Empty(text) => div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(*text)
                .into_any_element(),
            ContainerListRow::Docker { data_ix, row_ix } => {
                let Some(c) = self.result.as_ref().and_then(|r| r.docker.get(*data_ix)) else {
                    return div().into_any_element();
                };
                let detail = format!(
                    "{} \u{b7} {} \u{b7} {}",
                    display_text(&c.id, 16),
                    display_text(&c.image, 48),
                    display_text(&c.status, 32),
                );
                self.row(
                    ("docker-row", *row_ix),
                    display_text(&c.display_name, 64),
                    detail,
                    docker_row(c),
                    None,
                    p,
                    cx,
                )
            }
            ContainerListRow::Kube { data_ix, row_ix } => {
                let Some(pod) = self.result.as_ref().and_then(|r| r.kube.get(*data_ix)) else {
                    return div().into_any_element();
                };
                self.row(
                    ("k8s-row", *row_ix),
                    format!(
                        "{}/{}",
                        display_text(&pod.namespace, 32),
                        display_text(&pod.name, 64)
                    ),
                    display_text(&pod.status, 32),
                    pod_row(pod),
                    Some(pod),
                    p,
                    cx,
                )
            }
        };
        div()
            .pb(px(8.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER))
            .child(inner)
            .into_any_element()
    }
}

const CONTAINER_ROW_ESTIMATE_H: f32 = 56.0;
const CONTAINER_LIST_MAX_H: f32 = 420.0;

impl Render for ContainersDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let locale = crate::i18n::from_settings(&crate::app::settings(cx));
        self.filter.update(cx, |f, _| f.set_palette(p));
        self.pf_remote_port.update(cx, |f, _| f.set_palette(p));
        self.pf_local_port.update(cx, |f, _| f.set_palette(p));
        self.kube_context_select.update(cx, |s, _| s.set_palette(p));
        self.kube_namespace_select
            .update(cx, |s, _| s.set_palette(p));
        self.log_tail_select.update(cx, |s, _| s.set_palette(p));
        self.sync_cache(cx);

        let list_view: AnyElement = match &self.result {
            None => div()
                .id("containers-list")
                .text_color(hsla(p.text_dim))
                .child("Discovering local containers...")
                .into_any_element(),
            Some(_) => {
                let this = cx.entity();
                let desired_h = (self.cache.rows.len() as f32 * CONTAINER_ROW_ESTIMATE_H)
                    .min(CONTAINER_LIST_MAX_H);
                div()
                    .id("containers-list")
                    .relative()
                    .flex_1()
                    .min_h(px(80.0))
                    .flex_shrink()
                    .h(px(desired_h))
                    .w_full()
                    .child(
                        gpui::list(self.list_state.clone(), move |ix, _w, cx| {
                            this.update(cx, |d, cx| d.render_list_row(ix, &p, cx))
                        })
                        .size_full(),
                    )
                    .child(crate::ui::list::list_thumb_overlay(
                        self.list_state.clone(),
                        p,
                    ))
                    .into_any_element()
            }
        };

        let mut body = div()
            .vbox()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .child(self.filter.clone());
        if let Some(kube_bar) = self.render_kube_toolbar(&p, cx) {
            body = body.child(kube_bar);
        }
        if let Some(pf_form) = self.render_port_forward_form(&p, cx) {
            body = body.child(pf_form);
        }
        if let Some(pf_list) = self.render_active_port_forwards(&p, cx) {
            body = body.child(pf_list);
        }
        body = body.child(list_view);

        let mut footer = dialog_footer_centered();
        if let Some(at) = self.listed_at {
            footer = footer.child(
                div()
                    .id("containers-age")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(crate::host_discovery_ui::listing_age_text(at.elapsed())),
            );
        }
        let footer = footer
            .child(
                Btn::secondary(
                    "containers-refresh",
                    if self.loading {
                        "Refreshing..."
                    } else {
                        crate::i18n::t(locale, crate::i18n::Msg::BtnRefresh)
                    },
                    &p,
                )
                .enabled(!self.loading)
                .on(cx.listener(|this, _e, _w, cx| this.refresh(cx))),
            )
            .child(
                Btn::primary(
                    "containers-close",
                    crate::i18n::t(locale, crate::i18n::Msg::BtnClose),
                    &p,
                )
                .on(cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
            );

        dialog_root("containers-dialog", &self.focus, cx.listener(Self::on_key)).child(modal_frame(
            &p,
            window,
            crate::i18n::t(locale, crate::i18n::Msg::ContainersTitle),
            660.0,
            body.into_any_element(),
            Some(footer.into_any_element()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_docker_and_k8s_case_insensitively() {
        let docker = vec![
            DockerContainer {
                context: None,
                id: "111".into(),
                name: nekoterm_core::containers::DockerName::parse("web-frontend")
                    .expect("valid name"),
                display_name: "web-frontend".into(),
                image: "nginx:alpine".into(),
                status: "Up".into(),
                state: "running".into(),
            },
            DockerContainer {
                context: None,
                id: "222".into(),
                name: nekoterm_core::containers::DockerName::parse("postgres-db")
                    .expect("valid name"),
                display_name: "postgres-db".into(),
                image: "postgres:16".into(),
                status: "Up".into(),
                state: "running".into(),
            },
        ];
        assert_eq!(filter_docker(&docker, "").len(), 2);
        assert_eq!(filter_docker(&docker, "NGINX").len(), 1);
        assert_eq!(filter_docker(&docker, "222")[0].display_name, "postgres-db");

        let pods = vec![
            KubePod {
                context: None,
                namespace: "prod".into(),
                name: "api-server".into(),
                status: "Running".into(),
                containers: vec!["api".into()],
            },
            KubePod {
                context: None,
                namespace: "kube-system".into(),
                name: "coredns".into(),
                status: "Running".into(),
                containers: vec!["coredns".into()],
            },
        ];
        assert_eq!(filter_pods(&pods, "PROD").len(), 1);
        assert_eq!(filter_pods(&pods, "core")[0].name, "coredns");
    }

    #[test]
    fn parses_port_forward_ports_validating_remote_and_optional_local() {
        assert_eq!(parse_port_forward_ports("8080", "").unwrap(), (0, 8080));
        assert_eq!(
            parse_port_forward_ports("5432", "15432").unwrap(),
            (15432, 5432)
        );
        assert!(parse_port_forward_ports("0", "8080").is_err());
        assert!(parse_port_forward_ports("", "8080").is_err());
        assert!(parse_port_forward_ports("abc", "").is_err());
        assert!(parse_port_forward_ports("80", "99999").is_err());
    }

    fn pod(phase: &str, containers: &[&str]) -> KubePod {
        KubePod {
            context: Some("prod".into()),
            namespace: "shop".into(),
            name: "api-0".into(),
            status: phase.into(),
            containers: containers.iter().map(|c| c.to_string()).collect(),
        }
    }

    #[test]
    fn a_pod_with_several_containers_is_a_choice_and_only_running_rows_attach() {
        match pod_row(&pod("Running", &["app"])) {
            RowAttach::One(AttachTarget::Kubernetes {
                context, container, ..
            }) => {
                assert_eq!(context.as_deref(), Some("prod"));
                assert_eq!(container.as_deref(), Some("app"));
            }
            other => panic!("one attach expected, got {other:?}"),
        }
        let RowAttach::Pick(choices) = pod_row(&pod("Running", &["api", "sidecar"])) else {
            panic!("a choice expected");
        };
        let labels: Vec<&str> = choices.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["api", "sidecar"]);
        for (label, t) in &choices {
            assert!(matches!(t, AttachTarget::Kubernetes { container: Some(c), .. } if c == label));
        }
        for phase in ["Pending", "Succeeded", "Failed"] {
            let RowAttach::Unavailable(why) = pod_row(&pod(phase, &["app", "b"])) else {
                panic!("{phase} must not be attachable");
            };
            assert!(why.contains(phase) && why.contains("running"), "{why}");
        }
        let c = |state: &str| DockerContainer {
            context: Some("desktop-linux".into()),
            id: "3f2a9c".into(),
            name: nekoterm_core::containers::DockerName::parse("web").expect("valid name"),
            display_name: "web".into(),
            image: "nginx".into(),
            status: "Up".into(),
            state: state.into(),
        };
        assert_eq!(
            docker_row(&c("running")),
            RowAttach::One(AttachTarget::Docker {
                context: Some("desktop-linux".into()),
                name: "web".into(),
                shell: DEFAULT_SHELL.into(),
            })
        );
        assert!(
            matches!(docker_row(&c("paused")), RowAttach::Unavailable(w) if w.contains("paused"))
        );
    }

    #[test]
    fn container_rows_cache_flattens_sections_and_invalidates_on_query_and_data() {
        let mut res = DiscoveryResult {
            docker_status: ToolStatus::Ok,
            docker_context: Some("desktop".into()),
            docker_host_set: false,
            docker: vec![
                DockerContainer {
                    context: Some("desktop".into()),
                    id: "aaa".into(),
                    name: nekoterm_core::containers::DockerName::parse("web").expect("valid"),
                    display_name: "web".into(),
                    image: "nginx".into(),
                    status: "Up".into(),
                    state: "running".into(),
                },
                DockerContainer {
                    context: Some("desktop".into()),
                    id: "bbb".into(),
                    name: nekoterm_core::containers::DockerName::parse("db").expect("valid"),
                    display_name: "db".into(),
                    image: "postgres".into(),
                    status: "Up".into(),
                    state: "running".into(),
                },
            ],
            docker_cut: false,
            kube_status: ToolStatus::Ok,
            kube_context: Some("prod".into()),
            kube_contexts: vec!["prod".into(), "staging".into()],
            kube_namespaces: vec!["shop".into()],
            kube_namespace_filter: None,
            kube: vec![pod("Running", &["api"])],
            kube_cut: false,
        };

        let mut cache = ContainerRowsCache::default();
        assert!(cache.sync(1, Some(&res), ""));
        assert!(!cache.sync(1, Some(&res), ""), "unchanged inputs hit cache");
        assert_eq!(cache.rows.len(), 5);

        assert!(cache.sync(1, Some(&res), "postgres"));
        assert!(!cache.sync(1, Some(&res), "postgres"));
        let docker_rows = cache
            .rows
            .iter()
            .filter(|r| matches!(r, ContainerListRow::Docker { .. }))
            .count();
        let kube_rows = cache
            .rows
            .iter()
            .filter(|r| matches!(r, ContainerListRow::Kube { .. }))
            .count();
        assert_eq!(docker_rows, filter_docker(&res.docker, "postgres").len());
        assert_eq!(kube_rows, filter_pods(&res.kube, "postgres").len());

        res.docker.clear();
        assert!(cache.sync(2, Some(&res), "postgres"));
        assert_eq!(
            cache
                .rows
                .iter()
                .filter(|r| matches!(r, ContainerListRow::Docker { .. }))
                .count(),
            0
        );
    }
}

#[cfg(all(test, not(windows)))]
mod ui_tests {
    use super::*;
    use crate::ui::modal::backdrop;
    use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, point, size};

    struct Host {
        dialog: Entity<ContainersDialog>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .relative()
                .child(backdrop(self.dialog.clone(), 0))
        }
    }

    fn inside(inner: &Bounds<Pixels>, outer: &Bounds<Pixels>) -> bool {
        let s = px(0.6);
        inner.left() >= outer.left() - s
            && inner.right() <= outer.right() + s
            && inner.top() >= outer.top() - s
            && inner.bottom() <= outer.bottom() + s
    }

    #[gpui::test]
    fn attach_twice_emits_only_once(cx: &mut TestAppContext) {
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(ContainersDialog::new);
        let attaches = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let closes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let a_c = attaches.clone();
        let c_c = closes.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| match req {
                AppRequest::AttachContainer(_) => a_c.set(a_c.get() + 1),
                AppRequest::CloseDialog => c_c.set(c_c.get() + 1),
                _ => {}
            })
            .detach();
        });

        let target = AttachTarget::Docker {
            context: None,
            name: "web".into(),
            shell: "/bin/sh".into(),
        };
        dialog.update(cx, |d, cx| {
            d.attach(target.clone(), cx);
            d.attach(target, cx);
        });
        cx.run_until_parked();
        assert_eq!(attaches.get(), 1);
        assert_eq!(closes.get(), 1);
    }

    #[gpui::test]
    fn open_pod_logs_emits_tail_kube_logs_and_closes(cx: &mut TestAppContext) {
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(ContainersDialog::new);
        let received = std::rc::Rc::new(std::cell::RefCell::new(None::<KubeLogOptions>));
        let r_c = received.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| {
                if let AppRequest::TailKubeLogs(opts) = req {
                    *r_c.borrow_mut() = Some(opts.clone());
                }
            })
            .detach();
        });

        let pod = KubePod {
            context: Some("prod".into()),
            namespace: "shop".into(),
            name: "crash-pod".into(),
            status: "CrashLoopBackOff".into(),
            containers: vec!["app".into()],
        };
        dialog.update(cx, |d, cx| {
            d.log_previous = true;
            d.log_timestamps = true;
            d.open_pod_logs(&pod, Some("app".into()), cx);
        });
        cx.run_until_parked();
        let opts = received.borrow().clone().expect("TailKubeLogs emitted");
        assert_eq!(opts.pod, "crash-pod");
        assert_eq!(opts.namespace, "shop");
        assert_eq!(opts.context.as_deref(), Some("prod"));
        assert!(opts.previous);
        assert!(opts.timestamps);
        assert!(opts.follow);
    }

    #[gpui::test]
    fn containers_dialog_fits_640x480_with_15_items(cx: &mut TestAppContext) {
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| {
                let mut d = ContainersDialog::new(window, cx);
                d.loading = false;
                d.result = Some(DiscoveryResult {
                    docker_status: ToolStatus::Ok,
                    docker_context: Some("desktop-linux".into()),
                    docker_host_set: false,
                    docker: (0..10)
                        .map(|i| DockerContainer {
                            context: Some("desktop-linux".into()),
                            id: format!("cid-{i:04}"),
                            name: nekoterm_core::containers::DockerName::parse(&format!(
                                "service-{i}"
                            ))
                            .expect("valid name"),
                            display_name: format!("service-{i}"),
                            image: "alpine:3.19".into(),
                            status: "Up 1 hour".into(),
                            state: "running".into(),
                        })
                        .collect(),
                    docker_cut: false,
                    kube_status: ToolStatus::Ok,
                    kube_context: Some("prod".into()),
                    kube_contexts: vec!["prod".into(), "dev".into()],
                    kube_namespaces: vec!["prod".into(), "default".into()],
                    kube_namespace_filter: None,
                    kube: (0..5)
                        .map(|i| KubePod {
                            context: Some("prod".into()),
                            namespace: "prod".into(),
                            name: format!("pod-{i}"),
                            status: "Running".into(),
                            containers: vec!["app".into()],
                        })
                        .collect(),
                    kube_cut: false,
                });
                d
            });
            Host { dialog }
        });
        cx.simulate_resize(size(px(640.0), px(480.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let _ = host;
        let window_bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(640.0), px(480.0)));
        let frame = cx.debug_bounds("modal-frame").expect("modal-frame drawn");
        let body = cx.debug_bounds("modal-body").expect("modal-body drawn");
        let footer = cx.debug_bounds("modal-footer").expect("modal-footer drawn");
        assert!(
            inside(&frame, &window_bounds),
            "frame {frame:?} overflows 640x480"
        );
        assert!(
            inside(&body, &frame),
            "body {body:?} overflows frame {frame:?}"
        );
        assert!(
            inside(&footer, &frame),
            "footer {footer:?} overflows frame {frame:?}"
        );
        assert!(footer.size.height > px(20.0));
    }

    #[gpui::test]
    fn escape_dismisses_port_forward_form_before_closing_dialog_and_refresh_prunes_stale_pod(
        cx: &mut TestAppContext,
    ) {
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(ContainersDialog::new);
        let closes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let c_c = closes.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| {
                if matches!(req, AppRequest::CloseDialog) {
                    c_c.set(c_c.get() + 1);
                }
            })
            .detach();
        });

        let running_pod = KubePod {
            context: Some("prod".into()),
            namespace: "shop".into(),
            name: "api-0".into(),
            status: "Running".into(),
            containers: vec!["app".into()],
        };

        dialog.update_in(cx, |d, window, cx| {
            d.begin_port_forward(running_pod.clone(), window, cx);
            assert!(d.forwarding_pod.is_some());

            // First Escape cancels only the inline port-forward form, not the whole dialog.
            d.cancel_pressed(window, cx);
            assert!(d.forwarding_pod.is_none());
        });
        cx.run_until_parked();
        assert_eq!(closes.get(), 0, "first Escape must not close the dialog");

        // Second Escape closes the dialog when no port-forward form is open.
        dialog.update_in(cx, |d, window, cx| {
            d.cancel_pressed(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(closes.get(), 1, "second Escape must close the dialog");

        // Re-open form and verify recheck_forwarding_pod clears it if the pod is no longer Running.
        dialog.update_in(cx, |d, window, cx| {
            d.begin_port_forward(running_pod, window, cx);
            d.result = Some(DiscoveryResult {
                docker_status: ToolStatus::Unavailable,
                docker_context: None,
                docker_host_set: false,
                docker: Vec::new(),
                docker_cut: false,
                kube_status: ToolStatus::Ok,
                kube_context: Some("prod".into()),
                kube_contexts: vec!["prod".into()],
                kube_namespaces: vec!["shop".into()],
                kube_namespace_filter: None,
                kube: vec![KubePod {
                    context: Some("prod".into()),
                    namespace: "shop".into(),
                    name: "api-0".into(),
                    status: "Terminating".into(),
                    containers: vec!["app".into()],
                }],
                kube_cut: false,
            });
            d.recheck_forwarding_pod();
            assert!(
                d.forwarding_pod.is_none(),
                "non-Running pod must clear forwarding_pod"
            );
        });
    }
}
