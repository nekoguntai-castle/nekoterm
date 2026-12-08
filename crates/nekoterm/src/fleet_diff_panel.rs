//! Resizable collapsible bottom drawer for Live Broadcast "Fleet Diff" (`Action::ToggleFleetDiff`).
//!
//! Displays recent broadcast rounds (`◄ #N/M ►`), lets users toggle normalization (`Whitespace`,
//! `Timestamps`, `Hosts/IPs`), sort hosts with Outliers first, inspect color-coded unified diffs
//! or raw sanitized outputs, override the baseline host, jump to any host pane across tabs and
//! windows (`↗` / `Enter`), copy unified diffs (`c`), and launch Shell Integration setup for panes
//! lacking OSC 133 marks.

use gpui::{
    App, ClipboardItem, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, StatefulInteractiveElement,
    Styled, Window, WindowId, div, px,
};

use crate::ui::fleet_diff::{
    DiffLine, DiffResult, FleetDiffStore, FleetRound, NormOptions, PaneClusterKind, PaneEntry,
    PaneOutcome, RoundAnalysis, analyze_round, compute_unified_diff, format_unified_diff,
};
use crate::ui::palette::{self, Palette, hsla, hsla_a, text_on};
use crate::ui::panes::PaneId;
use crate::ui::scroll::scroll_container;
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{ButtonKind, badge, button};

/// Default bottom drawer height in logical pixels.
pub const DEFAULT_HEIGHT: f32 = 240.0;
/// Minimum bottom drawer height in logical pixels.
pub const MIN_HEIGHT: f32 = 160.0;
/// Maximum fraction of total window height the Fleet Diff drawer may occupy.
pub const MAX_HEIGHT_FRACTION: f32 = 0.5;
/// Width of the left host list column inside the drawer.
const HOST_LIST_WIDTH: f32 = 270.0;

/// Clamp the Fleet Diff drawer height to `MIN_HEIGHT..=(window_height * 0.5)`.
pub fn clamp_height(h: f32, window_height: f32) -> f32 {
    let max_h = (window_height * MAX_HEIGHT_FRACTION).max(MIN_HEIGHT);
    if !h.is_finite() {
        return DEFAULT_HEIGHT.min(max_h);
    }
    h.clamp(MIN_HEIGHT, max_h)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewMode {
    Diff,
    Raw,
}

#[derive(Clone, Debug)]
pub enum FleetDiffPanelEvent {
    Close,
    FocusPane(PaneId),
    OpenShellSetup,
    StateChanged,
    Toast(ToastLevel, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PanelCacheKey {
    revision: u64,
    selected_round_id: Option<u64>,
    selected_pane_id: Option<PaneId>,
    pinned_to_older: bool,
    view_mode: ViewMode,
}

struct PanelRenderCache {
    key: PanelCacheKey,
    norm_options: NormOptions,
    round_count: usize,
    round_pos: Option<usize>,
    round: Option<FleetRound>,
    analysis: Option<RoundAnalysis>,
    ordered_indices: Vec<usize>,
    selected_pane_id: Option<PaneId>,
    selected_diff: Option<DiffResult>,
}

pub struct FleetDiffPanel {
    focus: FocusHandle,
    window_id: WindowId,
    selected_round_id: Option<u64>,
    selected_pane_id: Option<PaneId>,
    /// True when the user explicitly stepped to an older round; cleared when stepping to latest.
    pinned_to_older: bool,
    view_mode: ViewMode,
    host_scroll: ScrollHandle,
    diff_scroll: ScrollHandle,
    render_cache: Option<PanelRenderCache>,
}

impl EventEmitter<FleetDiffPanelEvent> for FleetDiffPanel {}

impl Focusable for FleetDiffPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Sort key for host rows inside the left list:
/// Outliers first -> Majority/Baseline -> Running/Pending -> Other, preserving original index.
pub fn host_sort_rank(kind: PaneClusterKind) -> u8 {
    match kind {
        PaneClusterKind::Outlier | PaneClusterKind::ExitCodeOutlier => 0,
        PaneClusterKind::Baseline | PaneClusterKind::PartialMatch => 1,
        PaneClusterKind::InProgress => 2,
        PaneClusterKind::Other => 3,
    }
}

/// Order pane indices in `round.panes` according to [`host_sort_rank`].
pub fn sorted_pane_indices(round: &FleetRound, analysis: &RoundAnalysis) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..round.panes.len()).collect();
    indices.sort_by_key(|&idx| {
        let pid = round.panes[idx].pane_id;
        let kind = analysis
            .classification
            .get(&pid)
            .copied()
            .unwrap_or(PaneClusterKind::Other);
        (host_sort_rank(kind), idx)
    });
    indices
}

/// Resolve valid `(round_id, pane_id)` against the current store snapshot so evicted rounds or
/// missing panes never panic or leave stale selections.
pub fn resolve_selection(
    store: &FleetDiffStore,
    selected_round_id: Option<u64>,
    selected_pane_id: Option<PaneId>,
    pinned_to_older: bool,
) -> Option<(u64, PaneId)> {
    let round = if pinned_to_older {
        selected_round_id
            .and_then(|id| store.round_by_id(id))
            .or_else(|| store.latest_round())
    } else {
        store.latest_round()
    }?;
    let owned_analysis;
    let analysis = if store.latest_round().is_some_and(|r| r.id == round.id) {
        if let Some(cached) = store.latest_analysis_ref() {
            cached
        } else {
            owned_analysis = analyze_round(round, &store.norm_options);
            &owned_analysis
        }
    } else {
        owned_analysis = analyze_round(round, &store.norm_options);
        &owned_analysis
    };
    let ordered = sorted_pane_indices(round, analysis);
    let pane_id = selected_pane_id
        .filter(|pid| round.pane(*pid).is_some())
        .or_else(|| ordered.first().map(|&idx| round.panes[idx].pane_id))?;
    Some((round.id, pane_id))
}

fn baseline_role_label(round: &FleetRound) -> &'static str {
    if round.baseline_override.is_some() {
        "Baseline"
    } else {
        "Majority"
    }
}

fn format_duration_pill(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

impl FleetDiffPanel {
    pub fn new(window_id: WindowId, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            window_id,
            selected_round_id: None,
            selected_pane_id: None,
            pinned_to_older: false,
            view_mode: ViewMode::Diff,
            host_scroll: ScrollHandle::new(),
            diff_scroll: ScrollHandle::new(),
            render_cache: None,
        }
    }

    pub fn focus_handles(&self) -> Vec<FocusHandle> {
        vec![self.focus.clone()]
    }

    pub fn primary_focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// Jump directly to `pane_id` inside the latest round (used when clicking a pane's `OUTLIER`
    /// header pill).
    pub fn select_latest_pane(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        self.pinned_to_older = false;
        self.selected_round_id =
            crate::window_hub::with_fleet_diff(cx, |s| s.latest_round().map(|r| r.id)).flatten();
        self.selected_pane_id = Some(pane_id);
        self.view_mode = ViewMode::Diff;
        cx.notify();
    }

    fn sync_selection(&mut self, store: &FleetDiffStore) -> Option<(u64, PaneId)> {
        let resolved = resolve_selection(
            store,
            self.selected_round_id,
            self.selected_pane_id,
            self.pinned_to_older,
        );
        match resolved {
            Some((rid, pid)) => {
                if store.latest_round().is_some_and(|r| r.id == rid) {
                    self.pinned_to_older = false;
                }
                self.selected_round_id = Some(rid);
                self.selected_pane_id = Some(pid);
                Some((rid, pid))
            }
            None => {
                self.selected_round_id = None;
                self.selected_pane_id = None;
                self.pinned_to_older = false;
                None
            }
        }
    }

    fn step_round(&mut self, delta: isize, cx: &mut Context<Self>) {
        let next = crate::window_hub::with_fleet_diff(cx, |store| {
            let (rid, _) = resolve_selection(
                store,
                self.selected_round_id,
                self.selected_pane_id,
                self.pinned_to_older,
            )?;
            let idx = store.round_index(rid)?;
            let target_idx = idx.checked_add_signed(delta)?;
            let round = store.rounds().get(target_idx)?;
            let is_latest = target_idx + 1 == store.len();
            Some((round.id, !is_latest))
        })
        .flatten();
        if let Some((rid, older)) = next {
            self.selected_round_id = Some(rid);
            self.pinned_to_older = older;
            cx.notify();
        }
    }

    fn step_host(&mut self, delta: isize, cx: &mut Context<Self>) {
        let next = crate::window_hub::with_fleet_diff(cx, |store| {
            let (rid, pid) = resolve_selection(
                store,
                self.selected_round_id,
                self.selected_pane_id,
                self.pinned_to_older,
            )?;
            let round = store.round_by_id(rid)?;
            let analysis = analyze_round(round, &store.norm_options);
            let ordered = sorted_pane_indices(round, &analysis);
            if ordered.is_empty() {
                return None;
            }
            let pos = ordered
                .iter()
                .position(|&i| round.panes[i].pane_id == pid)
                .unwrap_or(0);
            let next_pos = pos
                .saturating_add_signed(delta)
                .min(ordered.len().saturating_sub(1));
            Some(round.panes[ordered[next_pos]].pane_id)
        })
        .flatten();
        if let Some(pid) = next {
            self.selected_pane_id = Some(pid);
            cx.notify();
        }
    }

    fn copy_selected(&mut self, raw_only: bool, cx: &mut Context<Self>) {
        let payload = crate::window_hub::with_fleet_diff(cx, |store| {
            let (rid, pid) = resolve_selection(
                store,
                self.selected_round_id,
                self.selected_pane_id,
                self.pinned_to_older,
            )?;
            let round = store.round_by_id(rid)?;
            let entry = round.pane(pid)?;
            let analysis = analyze_round(round, &store.norm_options);

            if raw_only || self.view_mode == ViewMode::Raw {
                if let PaneOutcome::Completed { raw_lines, .. } = &entry.outcome {
                    return Some((raw_lines.join("\n"), "Copied raw output."));
                }
                return None;
            }

            let base_id = analysis.baseline_pane?;
            let base_entry = round.pane(base_id)?;
            let base_lines = analysis.normalized_by_pane.get(&base_id)?;
            let targ_lines = analysis.normalized_by_pane.get(&pid)?;
            if pid == base_id {
                if let PaneOutcome::Completed { raw_lines, .. } = &entry.outcome {
                    return Some((raw_lines.join("\n"), "Copied baseline output."));
                }
                return None;
            }
            let diff = compute_unified_diff(base_lines, targ_lines);
            if diff.identical {
                return Some((
                    targ_lines.join("\n"),
                    "Output matches baseline; copied normalized output.",
                ));
            }
            let role = baseline_role_label(round);
            let txt = format_unified_diff(
                &format!("{role} ({})", base_entry.label),
                &entry.label,
                &diff,
            );
            Some((txt, "Copied unified diff."))
        })
        .flatten();

        if let Some((text, msg)) = payload {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            cx.emit(FleetDiffPanelEvent::Toast(ToastLevel::Info, msg.into()));
        } else {
            cx.emit(FleetDiffPanelEvent::Toast(
                ToastLevel::Info,
                "Nothing to copy for this pane.".into(),
            ));
        }
    }

    fn toggle_norm(&mut self, which: fn(&mut NormOptions), cx: &mut Context<Self>) {
        let mut opts =
            crate::window_hub::with_fleet_diff(cx, |s| s.norm_options).unwrap_or_default();
        which(&mut opts);
        crate::window_hub::fleet_set_norm_options(Some(self.window_id), opts, cx);
        cx.emit(FleetDiffPanelEvent::StateChanged);
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let mods = &ks.modifiers;
        // Plain Esc closes; explicitly ignore Shift+Esc.
        if ks.key == "escape" {
            if !mods.control && !mods.alt && !mods.shift && !mods.platform {
                cx.emit(FleetDiffPanelEvent::Close);
                cx.stop_propagation();
            }
            return;
        }
        if mods.control || mods.alt || mods.platform || mods.shift {
            return;
        }
        match ks.key.as_str() {
            "up" | "k" => {
                self.step_host(-1, cx);
                cx.stop_propagation();
            }
            "down" | "j" => {
                self.step_host(1, cx);
                cx.stop_propagation();
            }
            "left" | "[" => {
                self.step_round(-1, cx);
                cx.stop_propagation();
            }
            "right" | "]" => {
                self.step_round(1, cx);
                cx.stop_propagation();
            }
            "enter" => {
                let target = crate::window_hub::with_fleet_diff(cx, |store| {
                    resolve_selection(
                        store,
                        self.selected_round_id,
                        self.selected_pane_id,
                        self.pinned_to_older,
                    )
                    .map(|(_, pid)| pid)
                })
                .flatten();
                if let Some(pid) = target {
                    cx.emit(FleetDiffPanelEvent::FocusPane(pid));
                    cx.stop_propagation();
                }
            }
            "c" => {
                self.copy_selected(false, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn render_norm_chip(
        &self,
        id: &'static str,
        label: &'static str,
        active: bool,
        p: &Palette,
        toggle: fn(&mut NormOptions),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let bg = if active { p.accent } else { p.raised };
        let fg = if active { p.accent_text } else { p.text_dim };
        div()
            .id(id)
            .px(px(7.0))
            .py(px(2.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(hsla(if active { p.accent } else { p.border }))
            .bg(hsla(bg))
            .text_color(hsla(fg))
            .text_size(px(11.0))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _e, _w, cx| {
                this.toggle_norm(toggle, cx);
            }))
            .child(label)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_host_row(
        &self,
        entry: &PaneEntry,
        kind: PaneClusterKind,
        selected: bool,
        is_baseline_override: bool,
        round_open: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pid = entry.pane_id;
        let dot_color = match kind {
            PaneClusterKind::Outlier | PaneClusterKind::ExitCodeOutlier => p.danger,
            PaneClusterKind::Baseline | PaneClusterKind::PartialMatch => p.ok,
            PaneClusterKind::InProgress => p.warn,
            PaneClusterKind::Other => p.text_dim,
        };
        let row_bg = if selected {
            hsla(p.selected)
        } else {
            gpui::transparent_black()
        };
        let row_fg = if selected { p.selected_text } else { p.text };

        let mut row = div()
            .id(("fleet-host-row", pid.raw()))
            .w_full()
            .px(px(8.0))
            .py(px(5.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .bg(row_bg)
            .hover(|s| if selected { s } else { s.bg(hsla(p.hover)) })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _e, _w, cx| {
                this.selected_pane_id = Some(pid);
                cx.notify();
            }))
            .child(
                div()
                    .w(px(7.0))
                    .h(px(7.0))
                    .flex_none()
                    .rounded(px(4.0))
                    .bg(hsla(dot_color)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.0))
                    .text_color(hsla(row_fg))
                    .child(entry.label.clone()),
            );

        if let Some(env_tag) = &entry.env_badge {
            let tag_bg = if env_tag == "PROD" {
                p.danger
            } else {
                p.badge_blue
            };
            let tag_fg = text_on(tag_bg);
            row = row.child(badge(env_tag.clone(), tag_bg, tag_fg));
        }
        if is_baseline_override {
            row = row.child(badge("BASE", p.accent, p.accent_text));
        }

        match &entry.outcome {
            PaneOutcome::Completed {
                exit_code,
                duration_ms,
                ..
            } => {
                if let Some(code) = exit_code {
                    let (bg, fg) = if *code == 0 {
                        (p.raised, p.text_dim)
                    } else {
                        (p.danger, text_on(p.danger))
                    };
                    row = row.child(badge(format!("exit {code}"), bg, fg));
                }
                if let Some(ms) = duration_ms {
                    row = row.child(
                        div()
                            .flex_none()
                            .text_size(px(10.0))
                            .text_color(hsla(if selected {
                                p.selected_text
                            } else {
                                p.text_dim
                            }))
                            .child(format_duration_pill(*ms)),
                    );
                }
            }
            PaneOutcome::PartialIntegration { exit_code } => {
                if let Some(code) = exit_code {
                    let (bg, fg) = if *code == 0 {
                        (p.raised, p.text_dim)
                    } else {
                        (p.danger, text_on(p.danger))
                    };
                    row = row.child(badge(format!("exit {code}"), bg, fg));
                }
            }
            PaneOutcome::Unfinished { .. } => {
                row = row.child(badge("not finished", p.text_dim, text_on(p.text_dim)));
            }
            PaneOutcome::Pending | PaneOutcome::Running { .. } => {
                row = row.child(badge(
                    if round_open { "…" } else { "no end yet" },
                    p.warn,
                    text_on(p.warn),
                ));
            }
            PaneOutcome::NoIntegration => {
                row = row.child(badge("no osc", p.raised, p.text_dim));
            }
            PaneOutcome::RedactedHidden => {
                row = row.child(badge("hidden", p.raised, p.text_dim));
            }
            PaneOutcome::PrivateCleared => {
                row = row.child(badge("cleared", p.raised, p.text_dim));
            }
            PaneOutcome::LeftBroadcast => {
                row = row.child(badge("left", p.raised, p.text_dim));
            }
            PaneOutcome::Disconnected => {
                row = row.child(badge("closed", p.raised, p.text_dim));
            }
        }

        row.child(
            div()
                .id(("fleet-focus-pane", pid.raw()))
                .flex_none()
                .px(px(4.0))
                .py(px(1.0))
                .rounded(px(3.0))
                .text_size(px(11.0))
                .text_color(hsla(if selected {
                    p.selected_text
                } else {
                    p.text_dim
                }))
                .hover(|s| s.bg(hsla(p.raised)).text_color(hsla(p.text)))
                .cursor_pointer()
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |_this, _e, _w, cx| {
                    cx.emit(FleetDiffPanelEvent::FocusPane(pid));
                }))
                .child("\u{2197}"),
        )
    }

    fn render_right_pane(
        &self,
        round: &FleetRound,
        entry: &PaneEntry,
        analysis: &RoundAnalysis,
        cached_diff: Option<&DiffResult>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let round_id = round.id;
        let pid = entry.pane_id;
        let base_id = analysis.baseline_pane;
        let base_entry = base_id.and_then(|id| round.pane(id));
        let is_override = round.baseline_override == Some(pid);
        let can_set_baseline = matches!(entry.outcome, PaneOutcome::Completed { .. });

        let exit_str = |e: Option<i32>| match e {
            Some(c) => format!("exit {c}"),
            None => "exit ?".to_string(),
        };

        let role = baseline_role_label(round);
        let header_title = match base_entry {
            Some(base) if base.pane_id != pid => format!(
                "{} ({}) vs {role} ({}, {})",
                entry.label,
                exit_str(entry.outcome.exit_code()),
                base.label,
                exit_str(analysis.baseline_exit_code),
            ),
            _ => format!("{} ({})", entry.label, exit_str(entry.outcome.exit_code())),
        };

        let mut hdr = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(10.0))
            .py(px(5.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.5))
                    .text_color(hsla(p.text))
                    .child(header_title),
            );

        let mut actions = div().flex().flex_row().items_center().gap(px(6.0));
        if can_set_baseline {
            let lbl = if is_override {
                "Reset baseline"
            } else {
                "Use as baseline"
            };
            actions = actions.child(button(
                "fleet-use-baseline",
                lbl,
                ButtonKind::Ghost,
                true,
                p,
                cx.listener(move |this, _e, _w, cx| {
                    let next = if is_override { None } else { Some(pid) };
                    crate::window_hub::fleet_set_baseline_override(
                        Some(this.window_id),
                        round_id,
                        next,
                        cx,
                    );
                    cx.emit(FleetDiffPanelEvent::StateChanged);
                    cx.notify();
                }),
            ));
            actions = actions.child(button(
                "fleet-copy-output",
                "Copy output",
                ButtonKind::Ghost,
                true,
                p,
                cx.listener(|this, _e, _w, cx| this.copy_selected(true, cx)),
            ));
        }
        hdr = hdr.child(actions);

        let mut body = div()
            .flex()
            .flex_col()
            .w_full()
            .p(px(8.0))
            .gap(px(4.0))
            .font_family("monospace")
            .text_size(px(12.0));

        match &entry.outcome {
            PaneOutcome::NoIntegration => {
                body = body
                    .child(
                        div()
                            .text_color(hsla(p.text_dim))
                            .child("Shell integration (OSC 133) was not detected in this pane, so command output could not be captured."),
                    )
                    .child(div().flex().pt(px(4.0)).child(button(
                        "fleet-setup-shell",
                        "Setup Shell Integration…",
                        ButtonKind::Primary,
                        true,
                        p,
                        cx.listener(|_this, _e, _w, cx| {
                            cx.emit(FleetDiffPanelEvent::OpenShellSetup);
                        }),
                    )));
            }
            PaneOutcome::RedactedHidden => {
                body = body.child(
                    div()
                        .text_color(hsla(p.warn))
                        .child("Output redacted: input was hidden (no-echo / password prompt)."),
                );
            }
            PaneOutcome::PrivateCleared => {
                body = body.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child("Private session closed; captured output was cleared."),
                );
            }
            PaneOutcome::LeftBroadcast => {
                body = body.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child("This pane left the broadcast before finishing the command."),
                );
            }
            PaneOutcome::Disconnected => {
                body = body.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child("This session disconnected before finishing the command."),
                );
            }
            PaneOutcome::Unfinished { why } => {
                body = body.child(div().text_color(hsla(p.text_dim)).child(why.label()));
            }
            PaneOutcome::Pending | PaneOutcome::Running { .. } => {
                body = body.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child(if round.is_open() {
                            "Waiting for command to finish…"
                        } else {
                            "Broadcast stopped; no end reported yet for this command."
                        }),
                );
            }
            PaneOutcome::PartialIntegration { exit_code } => {
                let mismatch = *exit_code != analysis.baseline_exit_code;
                let msg = if mismatch {
                    format!(
                        "Exit code mismatch ({} vs majority {}). Output was not captured because this shell did not emit OSC 133;C.",
                        exit_str(*exit_code),
                        exit_str(analysis.baseline_exit_code)
                    )
                } else {
                    format!(
                        "Exit code matches majority ({}). Output was not captured because this shell did not emit OSC 133;C.",
                        exit_str(*exit_code)
                    )
                };
                body = body
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(4.0))
                            .bg(hsla_a(if mismatch { p.danger } else { p.warn }, 0.16))
                            .text_color(hsla(p.text))
                            .child(msg),
                    )
                    .child(div().flex().pt(px(4.0)).child(button(
                        "fleet-setup-shell-partial",
                        "Setup Shell Integration…",
                        ButtonKind::Secondary,
                        true,
                        p,
                        cx.listener(|_this, _e, _w, cx| {
                            cx.emit(FleetDiffPanelEvent::OpenShellSetup);
                        }),
                    )));
            }
            PaneOutcome::Completed {
                exit_code,
                raw_lines,
                truncated,
                ..
            } => {
                if *truncated {
                    body = body.child(
                        div()
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(4.0))
                            .bg(hsla_a(p.warn, 0.18))
                            .text_color(hsla(p.text))
                            .text_size(px(11.0))
                            .child("Output truncated to capture bounds (64 KiB / 500 lines)."),
                    );
                }

                let show_diff = self.view_mode == ViewMode::Diff
                    && base_id.is_some_and(|b| b != pid)
                    && analysis.normalized_by_pane.contains_key(&pid);

                if show_diff && let Some(diff) = cached_diff {
                    if *exit_code != analysis.baseline_exit_code && diff.identical {
                        body = body.child(
                            div()
                                .px(px(8.0))
                                .py(px(5.0))
                                .rounded(px(4.0))
                                .bg(hsla_a(p.danger, 0.18))
                                .text_color(hsla(p.text))
                                .child(format!(
                                    "Exit-code mismatch only: normalized output matches baseline, but exit code is {} vs {}.",
                                    exit_str(*exit_code),
                                    exit_str(analysis.baseline_exit_code)
                                )),
                        );
                    }
                    if diff.fallback {
                        body = body.child(
                            div()
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(4.0))
                                .bg(hsla_a(p.warn, 0.16))
                                .text_color(hsla(p.text_dim))
                                .text_size(px(11.0))
                                .child("Diff exceeded edit-distance/line cap; showing bounded block diff."),
                        );
                    }
                    if diff.identical {
                        body = body.child(
                            div()
                                .text_color(hsla(p.ok))
                                .child("Output matches baseline."),
                        );
                    } else {
                        for hunk in &diff.hunks {
                            body =
                                body.child(div().px(px(4.0)).text_color(hsla(p.accent_fg)).child(
                                    format!(
                                        "@@ -{},{} +{},{} @@",
                                        hunk.old_start,
                                        hunk.old_count,
                                        hunk.new_start,
                                        hunk.new_count
                                    ),
                                ));
                            for line in &hunk.lines {
                                let (prefix, bg, fg, text) = match line {
                                    DiffLine::Context { text, .. } => {
                                        (" ", gpui::transparent_black(), hsla(p.text_dim), text)
                                    }
                                    DiffLine::Removed { text, .. } => {
                                        ("-", hsla_a(p.danger, 0.18), hsla(p.text), text)
                                    }
                                    DiffLine::Added { text, .. } => {
                                        ("+", hsla_a(p.ok, 0.18), hsla(p.text), text)
                                    }
                                };
                                body = body.child(
                                    div()
                                        .w_full()
                                        .px(px(4.0))
                                        .bg(bg)
                                        .text_color(fg)
                                        .whitespace_nowrap()
                                        .child(format!("{prefix}{text}")),
                                );
                            }
                        }
                    }
                } else if raw_lines.is_empty() {
                    body = body.child(div().text_color(hsla(p.text_dim)).child("(no output)"));
                } else {
                    for (idx, line) in raw_lines.iter().enumerate() {
                        body = body.child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(8.0))
                                .whitespace_nowrap()
                                .child(
                                    div()
                                        .w(px(32.0))
                                        .flex_none()
                                        .text_color(hsla(p.text_dim))
                                        .child(format!("{:>4}", idx + 1)),
                                )
                                .child(div().text_color(hsla(p.text)).child(line.clone())),
                        );
                    }
                }
            }
        }

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(hsla(p.bg))
            .child(hdr)
            .child(
                scroll_container("fleet-diff-body", &self.diff_scroll, p)
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(body),
            )
    }
    fn rebuild_render_cache(&mut self, store: &FleetDiffStore) {
        let resolved = self.sync_selection(store);
        let key = PanelCacheKey {
            revision: store.revision(),
            selected_round_id: self.selected_round_id,
            selected_pane_id: self.selected_pane_id,
            pinned_to_older: self.pinned_to_older,
            view_mode: self.view_mode,
        };
        let norm_options = store.norm_options;
        let round_count = store.len();
        let (round_pos, round, analysis, ordered_indices, selected_pane_id, selected_diff) =
            match resolved {
                Some((rid, pid)) => {
                    let pos = store.round_index(rid);
                    if let Some(round_ref) = store.round_by_id(rid) {
                        let analysis = if store.latest_round().is_some_and(|r| r.id == rid) {
                            store
                                .latest_analysis_ref()
                                .cloned()
                                .unwrap_or_else(|| analyze_round(round_ref, &norm_options))
                        } else {
                            analyze_round(round_ref, &norm_options)
                        };
                        let ordered = sorted_pane_indices(round_ref, &analysis);
                        let diff = if self.view_mode == ViewMode::Diff
                            && analysis.baseline_pane.is_some_and(|b| b != pid)
                            && let Some(base_id) = analysis.baseline_pane
                            && let Some(base_lines) = analysis.normalized_by_pane.get(&base_id)
                            && let Some(targ_lines) = analysis.normalized_by_pane.get(&pid)
                        {
                            Some(compute_unified_diff(base_lines, targ_lines))
                        } else {
                            None
                        };
                        (
                            pos,
                            Some(round_ref.clone()),
                            Some(analysis),
                            ordered,
                            Some(pid),
                            diff,
                        )
                    } else {
                        (pos, None, None, Vec::new(), None, None)
                    }
                }
                None => (None, None, None, Vec::new(), None, None),
            };
        self.render_cache = Some(PanelRenderCache {
            key,
            norm_options,
            round_count,
            round_pos,
            round,
            analysis,
            ordered_indices,
            selected_pane_id,
            selected_diff,
        });
    }

    fn ensure_render_cache(&mut self, cx: &App) {
        let rev = crate::window_hub::with_fleet_diff(cx, |s| s.revision()).unwrap_or(0);
        let want = PanelCacheKey {
            revision: rev,
            selected_round_id: self.selected_round_id,
            selected_pane_id: self.selected_pane_id,
            pinned_to_older: self.pinned_to_older,
            view_mode: self.view_mode,
        };
        if !self.render_cache.as_ref().is_some_and(|c| c.key == want) {
            let mut rebuilt = false;
            let _ = crate::window_hub::with_fleet_diff(cx, |store| {
                self.rebuild_render_cache(store);
                rebuilt = true;
            });
            if !rebuilt {
                let empty = FleetDiffStore::new();
                self.rebuild_render_cache(&empty);
            }
        }
    }
}

impl Render for FleetDiffPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.ensure_render_cache(cx);
        let empty_cache;
        let cache = match self.render_cache.as_ref() {
            Some(c) => c,
            None => {
                empty_cache = PanelRenderCache {
                    key: PanelCacheKey {
                        revision: 0,
                        selected_round_id: None,
                        selected_pane_id: None,
                        pinned_to_older: false,
                        view_mode: self.view_mode,
                    },
                    norm_options: NormOptions::default(),
                    round_count: 0,
                    round_pos: None,
                    round: None,
                    analysis: None,
                    ordered_indices: Vec::new(),
                    selected_pane_id: None,
                    selected_diff: None,
                };
                &empty_cache
            }
        };
        let opts = cache.norm_options;
        let round_count = cache.round_count;
        let round_pos = cache.round_pos;
        let round_opt = cache.round.as_ref();
        let analysis_opt = cache.analysis.as_ref();
        let selected_pane_id = cache.selected_pane_id;
        let ordered_indices = &cache.ordered_indices;
        let selected_diff = cache.selected_diff.as_ref();

        let can_prev = round_pos.is_some_and(|i| i > 0);
        let can_next = round_pos.is_some_and(|i| i + 1 < round_count);
        let step_label = match round_pos {
            Some(i) => format!("#{}/{}", i + 1, round_count),
            None => "#0/0".to_string(),
        };
        let cmd_text = round_opt
            .map(|r| {
                if r.command_label.is_empty() {
                    "(command)".to_string()
                } else {
                    format!("$ {}", r.command_label)
                }
            })
            .unwrap_or_else(|| "Run a command during broadcast to compare outputs".to_string());

        let top_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(10.0))
            .py(px(5.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .bg(p.chrome_inner(p.raised))
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text))
                    .child("Fleet Diff"),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(3.0))
                    .child(button(
                        "fleet-round-prev",
                        "\u{25C4}",
                        ButtonKind::Ghost,
                        can_prev,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.step_round(-1, cx)),
                    ))
                    .child(
                        div()
                            .px(px(4.0))
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .child(step_label),
                    )
                    .child(button(
                        "fleet-round-next",
                        "\u{25BA}",
                        ButtonKind::Ghost,
                        can_next,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.step_round(1, cx)),
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family("monospace")
                    .text_size(px(11.5))
                    .text_color(hsla(p.text_dim))
                    .child(cmd_text),
            )
            .child(self.render_norm_chip(
                "fleet-norm-ws",
                "Whitespace",
                opts.ignore_whitespace,
                &p,
                |o| o.ignore_whitespace = !o.ignore_whitespace,
                cx,
            ))
            .child(self.render_norm_chip(
                "fleet-norm-ts",
                "Timestamps",
                opts.ignore_timestamps,
                &p,
                |o| o.ignore_timestamps = !o.ignore_timestamps,
                cx,
            ))
            .child(self.render_norm_chip(
                "fleet-norm-hosts",
                "Hosts/IPs",
                opts.ignore_hosts_ips,
                &p,
                |o| o.ignore_hosts_ips = !o.ignore_hosts_ips,
                cx,
            ))
            .child(button(
                "fleet-view-mode",
                match self.view_mode {
                    ViewMode::Diff => "Diff",
                    ViewMode::Raw => "Raw",
                },
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.view_mode = match this.view_mode {
                        ViewMode::Diff => ViewMode::Raw,
                        ViewMode::Raw => ViewMode::Diff,
                    };
                    cx.notify();
                }),
            ))
            .child(button(
                "fleet-copy-diff",
                "Copy Diff",
                ButtonKind::Ghost,
                round_opt.is_some(),
                &p,
                cx.listener(|this, _e, _w, cx| this.copy_selected(false, cx)),
            ))
            .child(button(
                "fleet-clear",
                "Clear",
                ButtonKind::Ghost,
                round_count > 0,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    crate::window_hub::fleet_clear(Some(this.window_id), cx);
                    this.selected_round_id = None;
                    this.selected_pane_id = None;
                    this.pinned_to_older = false;
                    this.render_cache = None;
                    cx.emit(FleetDiffPanelEvent::StateChanged);
                    cx.notify();
                }),
            ))
            .child(button(
                "fleet-close",
                "×",
                ButtonKind::Ghost,
                true,
                &p,
                cx.listener(|_this, _e, _w, cx| cx.emit(FleetDiffPanelEvent::Close)),
            ));

        let content = match (round_opt, analysis_opt, selected_pane_id) {
            (Some(round), Some(analysis), Some(selected_pid)) => {
                let mut host_col = div().flex().flex_col().w_full();
                for &idx in ordered_indices {
                    let entry = &round.panes[idx];
                    let kind = analysis
                        .classification
                        .get(&entry.pane_id)
                        .copied()
                        .unwrap_or(PaneClusterKind::Other);
                    host_col = host_col.child(self.render_host_row(
                        entry,
                        kind,
                        entry.pane_id == selected_pid,
                        round.baseline_override == Some(entry.pane_id),
                        round.is_open(),
                        &p,
                        cx,
                    ));
                }
                let left_list = div()
                    .w(px(HOST_LIST_WIDTH))
                    .flex_none()
                    .h_full()
                    .flex()
                    .flex_col()
                    .border_r_1()
                    .border_color(hsla(p.border))
                    .child(
                        scroll_container("fleet-host-list", &self.host_scroll, &p)
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(host_col),
                    );

                let right_pane = round.pane(selected_pid).map(|entry| {
                    self.render_right_pane(round, entry, analysis, selected_diff, &p, cx)
                        .into_any_element()
                });

                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .child(left_list)
                    .children(right_pane)
                    .into_any_element()
            }
            _ => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .text_color(hsla(p.text_dim))
                .child("No broadcast rounds captured yet. Start broadcast typing and run a command to compare outputs across hosts.")
                .into_any_element(),
        };

        div()
            .id("fleet-diff-panel")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .flex()
            .flex_col()
            .bg(p.chrome(p.panel))
            .text_color(hsla(p.text))
            .child(top_bar)
            .child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::broadcast::Scope;
    use crate::ui::fleet_diff::{CaptureMode, FleetMarkEvent, MAX_ROUNDS, PaneInit};

    #[test]
    fn clamp_height_respects_floor_and_half_window_ceiling() {
        assert_eq!(clamp_height(80.0, 800.0), MIN_HEIGHT);
        assert_eq!(clamp_height(240.0, 800.0), 240.0);
        assert_eq!(clamp_height(600.0, 800.0), 400.0);
        assert_eq!(clamp_height(f32::NAN, 800.0), DEFAULT_HEIGHT);
        // Tiny window still respects MIN_HEIGHT floor.
        assert_eq!(clamp_height(200.0, 200.0), MIN_HEIGHT);
    }

    #[test]
    fn resolve_selection_recovers_cleanly_after_round_eviction() {
        let p0 = PaneId::alloc();
        let p1 = PaneId::alloc();
        let mut store = FleetDiffStore::new();
        let first_id = store.open_round(
            p0,
            Scope::Tab,
            "first",
            1,
            vec![
                PaneInit {
                    pane_id: p0,
                    label: "a".into(),
                    host_token: None,
                    env_badge: None,
                    is_private: false,
                    session_token: 1,
                    mode: CaptureMode::ExactSeq { target_seq: 1 },
                    target_orphan_seq: 1,
                    has_integration: true,
                    hidden_at_submit: false,
                },
                PaneInit {
                    pane_id: p1,
                    label: "b".into(),
                    host_token: None,
                    env_badge: None,
                    is_private: false,
                    session_token: 2,
                    mode: CaptureMode::ExactSeq { target_seq: 1 },
                    target_orphan_seq: 1,
                    has_integration: true,
                    hidden_at_submit: false,
                },
            ],
        );
        // Evict first_id by pushing MAX_ROUNDS more rounds.
        let mut last_id = first_id;
        for i in 0..MAX_ROUNDS {
            last_id = store.open_round(
                p0,
                Scope::Tab,
                &format!("cmd-{i}"),
                i as u64 + 2,
                vec![PaneInit {
                    pane_id: p0,
                    label: "a".into(),
                    host_token: None,
                    env_badge: None,
                    is_private: false,
                    session_token: 1,
                    mode: CaptureMode::ExactSeq {
                        target_seq: i as u64 + 2,
                    },
                    target_orphan_seq: 1,
                    has_integration: true,
                    hidden_at_submit: false,
                }],
            );
        }
        // Stale pinned round_id + evicted pane_id recovers safely to latest round's valid pane.
        let (rid, pid) =
            resolve_selection(&store, Some(first_id), Some(p1), true).expect("recovered");
        assert_eq!(rid, last_id);
        assert_eq!(pid, p0);
    }

    #[test]
    fn host_sorting_places_outliers_before_majority_before_running_before_other() {
        let p = [
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
        ];
        let mut store = FleetDiffStore::new();
        let mk = |id: PaneId, label: &str, tok: u64, has_int: bool| PaneInit {
            pane_id: id,
            label: label.into(),
            host_token: None,
            env_badge: None,
            is_private: false,
            session_token: tok,
            mode: CaptureMode::ExactSeq { target_seq: 1 },
            target_orphan_seq: 1,
            has_integration: has_int,
            hidden_at_submit: false,
        };
        store.open_round(
            p[0],
            Scope::Tab,
            "check",
            1,
            vec![
                mk(p[0], "noint", 1, false),
                mk(p[1], "running", 2, true),
                mk(p[2], "maj1", 3, true),
                mk(p[3], "maj2", 4, true),
                mk(p[4], "outlier", 5, true),
            ],
        );
        for (pid, tok, out, code) in [(p[2], 3, "ok", 0), (p[3], 4, "ok", 0), (p[4], 5, "bad", 1)] {
            store.apply_mark(
                pid,
                tok,
                FleetMarkEvent::CommandFinished {
                    command_seq: 1,
                    exit_code: Some(code),
                    duration_ms: Some(10),
                    output: Some(out.into()),
                    truncated: false,
                    hidden: false,
                },
            );
        }
        let round = store.latest_round().unwrap();
        let analysis = analyze_round(round, &store.norm_options);
        let ordered = sorted_pane_indices(round, &analysis);
        let labels: Vec<&str> = ordered
            .iter()
            .map(|&i| round.panes[i].label.as_str())
            .collect();
        assert_eq!(labels, vec!["outlier", "maj1", "maj2", "running", "noint"]);
    }

    #[test]
    fn baseline_role_label_reflects_manual_override() {
        let p0 = PaneId::alloc();
        let mut store = FleetDiffStore::new();
        let rid = store.open_round(
            p0,
            Scope::Tab,
            "id",
            1,
            vec![PaneInit {
                pane_id: p0,
                label: "web-01".into(),
                host_token: Some("web-01".into()),
                env_badge: None,
                is_private: false,
                session_token: 1,
                mode: CaptureMode::ExactSeq { target_seq: 1 },
                target_orphan_seq: 1,
                has_integration: true,
                hidden_at_submit: false,
            }],
        );
        assert_eq!(
            baseline_role_label(store.latest_round().unwrap()),
            "Majority"
        );
        store.set_baseline_override(rid, Some(p0));
        assert_eq!(
            baseline_role_label(store.latest_round().unwrap()),
            "Baseline"
        );
    }
}
