//! Root-side orchestration for native `tmux -CC` workspace integration:
//! gateway tab banner & status view, native virtual tabs/splits mirroring `%layout-change`,
//! debounced window resizing, Prod Shield & Private inheritance, and clean detach/disconnect teardown.

use super::*;
use crate::session::SessionEnd;
use crate::tmux_ui::{
    NewTmuxPane, TmuxAdapterMsg, TmuxController, TmuxInheritedSecurity, TmuxTeardownWindow,
    TmuxUiAction,
};
use crate::ui::display::tab_title_text;
use crate::ui::tmux_rows;
use crate::ui::widgets::{ButtonKind, button};
use futures::StreamExt as _;
use nekoterm_core::tmux_cc::{TmuxPaneId, TmuxSessionId, TmuxSplitAxis, TmuxWindowId};
use nekoterm_store::Color;

/// The command typed into a local or SSH terminal to start tmux in control mode. `-A` attaches to
/// the session `main` when it exists and makes it otherwise, so repeating the action is harmless.
pub(super) const OPEN_TMUX_COMMAND: &str = "tmux -CC new-session -A -s main";

/// How long a typed start command counts as "starting" before the entry may be used again. The
/// banner (or, in Auto mode, the first control bytes) normally arrives within a second or two;
/// if tmux is missing nothing arrives, and the entry must not stay blocked.
pub(super) const START_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// Per-pane memory of what the entry did, so a second use cannot type into a tmux that is still
/// starting or still running raw. Pure: callers pass the time.
#[derive(Default)]
pub(super) struct TmuxEntryTracker {
    starting: HashMap<PaneId, std::time::Instant>,
    declined: std::collections::HashSet<PaneId>,
}

impl TmuxEntryTracker {
    /// The command was typed into `pane` at `now`.
    pub(super) fn start(&mut self, pane: PaneId, now: std::time::Instant) {
        self.starting.insert(pane, now);
    }

    /// Is a start in flight (typed less than [`START_WINDOW`] ago, nothing reported since)?
    pub(super) fn is_starting(&self, pane: PaneId, now: std::time::Instant) -> bool {
        self.starting
            .get(&pane)
            .is_some_and(|at| now.saturating_duration_since(*at) < START_WINDOW)
    }

    /// The pane's adapter offered control mode: the start arrived, and any older decline is stale
    /// (tmux was started again).
    pub(super) fn on_offer(&mut self, pane: PaneId) {
        self.starting.remove(&pane);
        self.declined.remove(&pane);
    }

    /// Control-mode bytes arrived (an Auto attach, or the answer to an offer).
    pub(super) fn on_wire(&mut self, pane: PaneId) {
        self.starting.remove(&pane);
    }

    /// The user chose "Detach / Keep raw": tmux keeps running raw in the pane.
    pub(super) fn on_declined(&mut self, pane: PaneId) {
        self.starting.remove(&pane);
        self.declined.insert(pane);
    }

    pub(super) fn is_declined(&self, pane: PaneId) -> bool {
        self.declined.contains(&pane)
    }

    /// Control mode ended or an offer was dismissed without an answer.
    pub(super) fn on_ended(&mut self, pane: PaneId) {
        self.starting.remove(&pane);
        self.declined.remove(&pane);
    }

    /// The pane closed.
    pub(super) fn forget(&mut self, pane: PaneId) {
        self.on_ended(pane);
    }
}

/// What "Open tmux session as tabs" does for one pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OpenTmuxPlan {
    /// The pane or its tab already belongs to a tmux session: say so, do nothing.
    AlreadyTmux,
    /// Not a local or SSH terminal: say so, do nothing.
    Unsupported,
    /// The pane's tmux mode is Off: the control text would fill the tab, so do nothing.
    ModeOff,
    /// The command was just typed and tmux has not answered yet.
    Starting,
    /// The user kept the raw view; tmux control mode is still running raw in the pane.
    StillRunning,
    /// The pane cannot take text now (password prompt, ended, observe mode ...).
    NotReady(crate::quick_run::Gate),
    /// Shell integration says a command is running in the pane.
    Busy,
    /// Type the command into this pane only.
    Send,
}

/// Everything [`open_tmux_plan`] decides from.
#[derive(Clone, Copy, Debug)]
pub(super) struct OpenTmuxFacts {
    /// A virtual tmux pane or tab, a tab that hosts a gateway, or an active controller.
    pub is_tmux: bool,
    /// A local or SSH terminal (with the tmux gate).
    pub supports_tmux: bool,
    /// The pane's own controller mode.
    pub mode: crate::tmux_ui::TmuxCcMode,
    pub starting: bool,
    pub declined: bool,
    /// Shell integration knows a command is running (never true without integration).
    pub busy: bool,
    pub gate: crate::quick_run::Gate,
}

/// Pick the outcome. The order is the order of the checks: what the pane is, then the setting,
/// then what the entry itself did before, then the pane's state.
pub(super) fn open_tmux_plan(f: &OpenTmuxFacts) -> OpenTmuxPlan {
    use crate::quick_run::Gate;
    if f.is_tmux {
        OpenTmuxPlan::AlreadyTmux
    } else if !f.supports_tmux {
        OpenTmuxPlan::Unsupported
    } else if f.mode == crate::tmux_ui::TmuxCcMode::Off {
        OpenTmuxPlan::ModeOff
    } else if f.starting {
        OpenTmuxPlan::Starting
    } else if f.declined {
        OpenTmuxPlan::StillRunning
    } else if f.gate != Gate::Ready {
        OpenTmuxPlan::NotReady(f.gate)
    } else if f.busy {
        OpenTmuxPlan::Busy
    } else {
        OpenTmuxPlan::Send
    }
}

/// Why a pane that cannot take text is refused (the same reasons `run_send_text` gives).
pub(super) fn gate_refusal(gate: crate::quick_run::Gate) -> &'static str {
    use crate::quick_run::Gate;
    match gate {
        Gate::Hidden => "tmux was not started: the program in this pane is asking for a password.",
        Gate::AppPrompt => {
            "tmux was not started: this pane is showing a prompt that needs an answer first."
        }
        Gate::ObserveMode => "tmux was not started: this pane is in Observe mode (read-only).",
        Gate::NotAtTerminal | Gate::Ready => {
            "tmux was not started: this pane has ended or is not at its terminal yet."
        }
    }
}

/// Lifecycle phase of a `tmux -CC` gateway tab in `Root`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TmuxGatewayPhase {
    /// `\x1bP1000p` arrived under `TmuxCcMode::Ask`; showing inline confirmation banner.
    Asking,
    /// User accepted the `Ask` banner; waiting for the first `WireBytes` chunk from the adapter.
    Attaching,
    /// Attached to tmux control mode; native virtual tabs mirror remote windows/splits.
    Attached,
}

/// Per-gateway-pane state owned by `Root`.
pub(super) struct TmuxGatewayState {
    pub phase: TmuxGatewayPhase,
    /// Original sanitized label of the gateway pane before renaming to `"tmux gateway · <host>"`.
    pub host_label: String,
    pub controller: TmuxController,
    /// The session's palette entry (`ui::tmux_rows`). A fallback until the session's name is
    /// known; then derived from host and name and fixed for that session. It is settled again
    /// when the gateway switches to another session (`color_session`); a rename never changes it.
    pub color_index: usize,
    /// `color_index` is final for `color_session` (`tmux_rows::settle_color`).
    pub color_fixed: bool,
    /// The session `color_index` was settled for (`None` until tmux has named one).
    pub color_session: Option<TmuxSessionId>,
    /// Order the gateways reached Attached in (0 until then): when several share a tab, the first attached owns its entry.
    pub attach_seq: u64,
    _cmd_task: Option<Task<()>>,
    _resize_task: Option<Task<()>>,
    resize_gen: u64,
}

/// Metadata linking a native virtual NekoTerm pane back to its tmux gateway, window, and pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TmuxVirtualPane {
    pub gateway: PaneId,
    pub window: TmuxWindowId,
    pub pane: TmuxPaneId,
}

/// Whether selecting a tab that is the tmux window `target` must send `select-window`: only when
/// tmux's current window is known and another. Unknown (not yet listed) sends nothing.
pub(super) fn select_window_needed(active: Option<TmuxWindowId>, target: TmuxWindowId) -> bool {
    active.is_some_and(|a| a != target)
}

/// Format the gateway tab title (`"tmux gateway · <host>"`) from an untrusted or local host label.
pub(super) fn gateway_tab_title(host_label: &str) -> String {
    let clean = tab_title_text(host_label, "local");
    format!("tmux gateway \u{00b7} {clean}")
}

/// The label a pane is written down with (session restore, the update restart, saved layouts):
/// what it was opened as. While tmux control mode is attached the pane's own `open_label` is the
/// gateway title (the tab shows it), so the gateway's recorded host label stands in for it.
pub(super) fn saved_pane_label<'a>(open_label: &'a str, gateway_host: Option<&'a str>) -> &'a str {
    gateway_host.unwrap_or(open_label)
}

/// Build the inherited [`Layers`] for a virtual tmux pane so Prod Shield `env_label`, profile,
/// folder, tint, and overrides carry over from the gateway pane even if the gateway closes later.
pub(super) fn inherited_layers_for_virtual(
    gateway_layers: &Layers,
    inherited: &TmuxInheritedSecurity,
) -> Layers {
    let mut layers = gateway_layers.clone();
    if layers.env_label.is_none()
        && let Some(id) = &inherited.env_label
    {
        layers.env_label = Some(id.clone());
    }
    layers
}

impl Root {
    /// What the entry would do for `pane` right now.
    fn tmux_entry_plan(&self, pane: PaneId, cx: &gpui::App) -> OpenTmuxPlan {
        // A window's tab, or a tab where a gateway (in any phase) runs in another pane: a second
        // gateway there would show its windows as plain tabs.
        let in_tmux_tab = self
            .ws
            .tab_index_of(pane)
            .and_then(|i| self.ws.tabs.get(i))
            .is_some_and(|t| {
                self.is_tmux_tab(t.id)
                    || t.all_panes()
                        .iter()
                        .any(|p| self.tmux_gateways.contains_key(p))
            });
        let terminal = self.ws.pane(pane).and_then(|p| p.view.terminal(cx));
        let control = terminal.as_ref().and_then(|t| t.read(cx).tmux_control());
        let is_tmux = self.is_tmux_pane(pane)
            || self.tmux_gateways.contains_key(&pane)
            || in_tmux_tab
            || control.as_ref().is_some_and(|c| c.is_active());
        // Telnet and serial panes carry a control handle too (always Off), so the pane kind
        // decides: only local shells and SSH terminals can start tmux control mode.
        let supports_tmux = self
            .ws
            .pane(pane)
            .is_some_and(|p| matches!(p.view, Pane::Local(_) | Pane::Ssh(_)))
            && control.is_some();
        open_tmux_plan(&OpenTmuxFacts {
            is_tmux,
            supports_tmux,
            // The pane's own controller: it follows Settings live and is what the gate obeys.
            mode: control
                .as_ref()
                .map_or(crate::tmux_ui::mode(&self.settings), |c| c.mode()),
            starting: self.tmux_entry.is_starting(pane, std::time::Instant::now()),
            declined: self.tmux_entry.is_declined(pane),
            busy: terminal.is_some_and(|t| t.read(cx).command_is_running()),
            gate: self.quick_gate(pane, cx),
        })
    }

    /// Whether the tab at `idx` offers "Open tmux session as tabs": its shown pane is a local or
    /// SSH terminal that can take text and is not tmux (the entry then explains anything else).
    pub(super) fn tab_offers_tmux_entry(&self, idx: usize, cx: &gpui::App) -> bool {
        self.ws
            .tabs
            .get(idx)
            .is_some_and(|t| self.pane_offers_tmux_entry(t.active, cx))
    }

    /// Whether the right-click menu of `pane` offers "Open tmux session as tabs".
    pub(super) fn pane_offers_tmux_entry(&self, pane: PaneId, cx: &gpui::App) -> bool {
        !matches!(
            self.tmux_entry_plan(pane, cx),
            OpenTmuxPlan::AlreadyTmux | OpenTmuxPlan::Unsupported | OpenTmuxPlan::NotReady(_)
        )
    }

    /// `Action::OpenTmuxSession`: start tmux control mode in the active pane.
    pub(super) fn open_tmux_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.ws.active_pane_id() else {
            self.toast(
                ToastLevel::Info,
                "There is no pane to start tmux in.".into(),
                cx,
            );
            return;
        };
        self.open_tmux_session_in(pane, None, window, cx);
    }

    /// Start tmux control mode in `pane`. With `show_tab` (the tab menu) that tab is brought
    /// forward only when the command is going to be typed; a refusal leaves the view alone.
    ///
    /// The command goes to this one pane, never to a broadcast group: it starts a session that
    /// belongs to this pane's connection, and the other receivers (telnet, serial, tmux panes,
    /// other windows) cannot take it. The refusals that matter for typing (password prompt, ended
    /// pane, Observe mode) are the pane's `quick_gate`.
    pub(super) fn open_tmux_session_in(
        &mut self,
        pane: PaneId,
        show_tab: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (level, msg) = match self.tmux_entry_plan(pane, cx) {
            OpenTmuxPlan::AlreadyTmux => (ToastLevel::Info, "This tab is already a tmux session."),
            OpenTmuxPlan::Starting => (ToastLevel::Info, "tmux is starting in this tab."),
            OpenTmuxPlan::StillRunning => (
                ToastLevel::Info,
                "tmux is still running in this tab. Exit it first.",
            ),
            OpenTmuxPlan::Unsupported => (
                ToastLevel::Info,
                "tmux sessions open in local and SSH terminal tabs.",
            ),
            OpenTmuxPlan::ModeOff => (
                ToastLevel::Warning,
                "tmux control mode is off. Turn it on in Settings > Terminal.",
            ),
            OpenTmuxPlan::NotReady(gate) => (ToastLevel::Info, gate_refusal(gate)),
            OpenTmuxPlan::Busy => (
                ToastLevel::Info,
                "Finish the running program first, then try again.",
            ),
            OpenTmuxPlan::Send => {
                if let Some(idx) = show_tab {
                    self.select(idx, window, cx);
                }
                self.tmux_entry.start(pane, std::time::Instant::now());
                self.deliver_send_text(OPEN_TMUX_COMMAND, true, &[pane], 0, window, cx);
                return;
            }
        };
        self.toast(level, msg.into(), cx);
    }

    /// True if `tab_id` is a native virtual tab mirrored from a `tmux -CC` window.
    pub(super) fn is_tmux_tab(&self, tab_id: u64) -> bool {
        self.tmux_virtual_tabs.contains_key(&tab_id)
    }

    /// Ask tmux for a new window in the session of the gateway `gateway_id` (the gateway view's
    /// "New tmux window" button and the second row's "+").
    pub(super) fn tmux_new_window(&mut self, gateway_id: PaneId, cx: &mut Context<Self>) {
        let out = self
            .tmux_gateways
            .get_mut(&gateway_id)
            .map(|g| g.controller.new_window())
            .unwrap_or_default();
        self.write_tmux_gateway(gateway_id, &out, cx);
        self.show_tmux_notices(gateway_id, cx);
    }

    /// The attached tmux sessions as the tab rows see them (`ui::tmux_rows`): each gateway tab with
    /// the windows that are tabs of this window, in tmux order (the windows' own index). `specs` are
    /// the tabs' specs (marks come from them; pass none where only the shape matters). A gateway
    /// whose tab already belongs to an earlier gateway is dropped (`pick_sessions`), and a tab that
    /// is itself a window of a session is not a session's entry.
    pub(super) fn tmux_sessions(&self, specs: &[TabSpec]) -> Vec<tmux_rows::Session> {
        let mark = |tab: u64| {
            specs
                .iter()
                .find(|s| s.id == tab)
                .map_or((false, crate::tab_activity::Activity::None), |s| {
                    (s.attention, s.activity)
                })
        };
        let mut candidates = Vec::new();
        for (&gateway_id, gw) in &self.tmux_gateways {
            if gw.phase != TmuxGatewayPhase::Attached {
                continue;
            }
            let Some(gi) = self.ws.tab_index_of(gateway_id) else {
                continue;
            };
            let gateway = &self.ws.tabs[gi];
            // A gateway that is itself shown as a window of another session is a window.
            if self.tmux_virtual_tabs.contains_key(&gateway.id) {
                continue;
            }
            let summary = gw.controller.gateway_summary();
            // Every tab this gateway shows as a window is one, listed or not (the summary only
            // gives the order and the tmux index): it must never show in the main row.
            let owned: Vec<u64> = self
                .tmux_virtual_tabs
                .iter()
                .filter(|&(_, &(g, _))| g == gateway_id)
                .map(|(&tab, _)| tab)
                .collect();
            let listed: Vec<u64> = summary.windows.iter().map(|w| w.tab_id).collect();
            let windows = tmux_rows::order_window_tabs(&owned, &listed)
                .into_iter()
                .filter_map(|tab_id| {
                    let idx = self.ws.tab_index_by_id(tab_id)?;
                    let index = summary
                        .windows
                        .iter()
                        .find(|w| w.tab_id == tab_id)
                        .and_then(|w| w.index);
                    let (attention, activity) = mark(tab_id);
                    Some(tmux_rows::WindowItem {
                        tab_id,
                        label: tmux_rows::window_label(index, &self.ws.tabs[idx].title),
                        attention,
                        activity,
                    })
                })
                .collect();
            let name = summary.session_name.as_deref();
            candidates.push((
                gw.attach_seq,
                tmux_rows::Session {
                    gateway_tab: gateway.id,
                    gateway_pane: gateway_id,
                    title: tmux_rows::session_title(&gw.host_label, name, &gateway.title),
                    color_index: gw.color_index,
                    windows,
                },
            ));
        }
        tmux_rows::pick_sessions(candidates)
    }

    /// What the two tab rows show now (marks left out; see `tmux_rows_marked`).
    pub(super) fn tmux_rows(&self) -> tmux_rows::Rows {
        self.tmux_rows_for(&[])
    }

    /// The rows with the tabs' marks (`specs` from `tab_specs`).
    pub(super) fn tmux_rows_for(&self, specs: &[TabSpec]) -> tmux_rows::Rows {
        let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
        tmux_rows::build_rows(&ids, self.ws.active, &self.tmux_sessions(specs))
    }

    /// The ids of the tabs the main row shows, in order: what "Close other tabs", "Close tabs to
    /// the right" and the tab menu count as the tabs (a session's windows are not among them).
    pub(super) fn main_row_tab_ids(&self) -> Vec<u64> {
        let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
        tmux_rows::main_tab_ids(&self.tmux_rows(), &ids)
    }

    /// The workspace places of the tabs the main row draws.
    pub(super) fn shown_tab_places(&self) -> Vec<usize> {
        self.tmux_rows().main.iter().map(|e| e.tab_index).collect()
    }

    /// The height the second row takes: its own while the active tab belongs to a tmux session,
    /// else nothing. The same for every tab of a session, so its panes keep their size while the
    /// windows are switched.
    pub(super) fn tmux_row_height(&self) -> f32 {
        if self.tmux_gateways.is_empty() || self.tmux_rows().second.is_none() {
            0.0
        } else {
            crate::ui::tabs::TMUX_ROW_HEIGHT
        }
    }

    /// Make the last painted tiled area fit the second row's height as it is now. The area was
    /// painted under the height the row had then (`tmux_row_seen`); when the row came or went
    /// since (a session's first window shown, a plain tab shown after), sizing for that area is
    /// one row too tall or too short until the next paint measures again.
    pub(super) fn follow_tmux_row_height(&mut self) {
        let now = self.tmux_row_height();
        let seen = self.tmux_row_seen;
        if (seen - now).abs() <= 0.01 {
            return;
        }
        self.tmux_row_seen = now;
        if let Some(m) = self.measured.get() {
            self.measured.set(Some(Rect::new(
                m.x,
                m.y,
                m.w,
                tmux_rows::corrected_height(m.h, seen, now),
            )));
        }
    }

    /// The main row's tabs (a tmux session's windows left out, its gateway entry carrying the
    /// session's title, badge and colour, and the strongest marks of its windows), the active
    /// one's place in it, and the second row. `all` are the workspace's tab specs, `rows` the rows
    /// built from them (`tmux_rows_for`).
    pub(super) fn main_row_specs(
        &self,
        all: &[TabSpec],
        rows: &tmux_rows::Rows,
        sessions: &[tmux_rows::Session],
    ) -> (Vec<TabSpec>, usize, Option<(tmux_rows::SecondRow, Color)>) {
        let dark = crate::ui::palette::luminance(self.palette.panel) < 0.5;
        let specs = rows
            .main
            .iter()
            .map(|e| {
                let mut s = all[e.tab_index].clone();
                if let Some(b) = &e.session {
                    // A name the person gave the tab (Rename tab) wins over the session's title.
                    if self.ws.tabs[e.tab_index].name.is_none() {
                        s.title = b.title.clone();
                    }
                    s.tmux = false;
                    s.session = Some(crate::ui::tabs::SessionSpec {
                        windows: b.windows,
                        color: tmux_rows::session_color(b.color_index, dark),
                    });
                    if let Some(sess) = sessions.iter().find(|x| x.gateway_tab == s.id) {
                        let wins: Vec<_> = sess
                            .windows
                            .iter()
                            .map(|w| (w.attention, w.activity))
                            .collect();
                        (s.attention, s.activity) =
                            tmux_rows::merged_marks((s.attention, s.activity), &wins);
                    }
                }
                s
            })
            .collect();
        let second = rows.second.clone().map(|r| {
            let color = tmux_rows::session_color(r.color_index, dark);
            (r, color)
        });
        (specs, rows.active_main.unwrap_or(0), second)
    }

    /// Every tab for the overflow picker, with the number key each main-row tab has: a tmux
    /// window is listed as "<session> \u{203a} <window>" with no number (the main row leaves it
    /// out, so no number key reaches it), and a session's gateway carries the session's title.
    pub(super) fn picker_specs(&self, cx: &gpui::App) -> (Vec<TabSpec>, Vec<Option<u8>>) {
        let mut specs = self.tab_specs(cx);
        let rows = self.tmux_rows_for(&specs);
        let mut numbers = vec![None; specs.len()];
        let n = rows.main.len();
        for (pos, e) in rows.main.iter().enumerate() {
            numbers[e.tab_index] = crate::ui::tab_number::label(pos, n);
            if let Some(b) = &e.session
                && self.ws.tabs[e.tab_index].name.is_none()
            {
                specs[e.tab_index].title = b.title.clone();
            }
        }
        for s in self.tmux_sessions(&specs) {
            let entry_title = specs
                .iter()
                .find(|t| t.id == s.gateway_tab)
                .map_or_else(|| s.title.clone(), |t| t.title.clone());
            for w in &s.windows {
                if let Some(spec) = specs.iter_mut().find(|t| t.id == w.tab_id) {
                    spec.title = format!("{entry_title} \u{203a} {}", w.label);
                }
            }
        }
        (specs, numbers)
    }

    /// A click, number key or step on a main-row entry: a tmux session shows the window it showed
    /// last (Overview before any), every other tab shows itself.
    pub(super) fn select_main_entry(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self
            .tmux_sessions(&[])
            .into_iter()
            .find(|s| s.gateway_tab == tab_id)
            .map_or(tab_id, |s| {
                tmux_rows::landing(&s, self.tmux_last_window.get(&tab_id).copied())
            });
        self.select_tmux_tab(target, window, cx);
    }

    /// Show the tab `tab_id`, as the person asked for it (a click, a number key, a step, the
    /// picker): when it is a tmux window, tmux is told it is the current one. Closing a window and
    /// teardown select with `select` alone: they show the neighbour in the second row (or the tab
    /// that is left) and send nothing, so tmux keeps the current window it picked itself.
    pub(super) fn select_tmux_tab(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(idx) = self.ws.tab_index_by_id(tab_id) {
            self.select(idx, window, cx);
            self.sync_tmux_current_window(cx);
        }
    }

    /// Tell tmux the shown tab's window is its current one: when the shown tab is a window of an
    /// attached session whose current window is known and another (`select_window_needed`).
    fn sync_tmux_current_window(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.ws.tabs.get(self.ws.active) else {
            return;
        };
        let Some(&(gateway_id, tmux_win)) = self.tmux_virtual_tabs.get(&t.id) else {
            return;
        };
        let out = self
            .tmux_gateways
            .get_mut(&gateway_id)
            .filter(|g| g.phase == TmuxGatewayPhase::Attached)
            .filter(|g| select_window_needed(g.controller.active_window(), tmux_win))
            .map(|g| g.controller.select_window(tmux_win))
            .unwrap_or_default();
        self.write_tmux_gateway(gateway_id, &out, cx);
        self.show_tmux_notices(gateway_id, cx);
    }

    /// "Next / Previous tmux window": steps through the second row (Overview included); nothing
    /// outside a tmux session.
    pub(super) fn step_tmux_window(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.tmux_rows().second
            && let Some(id) = tmux_rows::step_row(&row, delta)
        {
            self.select_tmux_tab(id, window, cx);
            self.tab_reveal = TAB_REVEAL_FRAMES;
        }
    }

    /// Remember which tab of its session is shown (for `select_main_entry`; the Overview counts),
    /// and forget sessions that are gone.
    pub(super) fn note_tmux_selection(&mut self) {
        if self.tmux_gateways.is_empty() {
            self.tmux_last_window.clear();
            return;
        }
        let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
        let rows = tmux_rows::build_rows(&ids, self.ws.active, &self.tmux_sessions(&[]));
        tmux_rows::record_last(&mut self.tmux_last_window, &rows, &ids);
    }

    /// The tab to show when the tabs `closing` close: the neighbour in the second row when the
    /// shown tab is a window of a session that closes (else the workspace's own rule).
    ///
    /// Otherwise, when the shown main-row entry closes and tmux sessions exist, its neighbour in the
    /// main row (a session shows its landing tab), so a hidden window tab is never picked by its
    /// place among the workspace's tabs.
    pub(super) fn tmux_successor_after_close(&self, closing: &[u64]) -> Option<u64> {
        if self.tmux_gateways.is_empty() {
            return None;
        }
        let rows = self.tmux_rows();
        if let Some(row) = &rows.second
            && !closing.contains(&row.gateway_tab)
        {
            return tmux_rows::successor_after_close(row, closing);
        }
        let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
        tmux_rows::main_successor(
            &rows,
            &ids,
            &self.tmux_sessions(&[]),
            &self.tmux_last_window,
            closing,
        )
    }

    /// Whether the tab shown now belongs to the session of `gateway_id`: the tab of its gateway
    /// pane (its Overview) or a tab that is one of its windows.
    fn shown_tab_is_of_session(&self, gateway_id: PaneId) -> bool {
        let Some(shown) = self.ws.tabs.get(self.ws.active) else {
            return false;
        };
        self.ws.tab_index_of(gateway_id) == Some(self.ws.active)
            || self
                .tmux_virtual_tabs
                .get(&shown.id)
                .is_some_and(|&(g, _)| g == gateway_id)
    }

    /// True if `pane_id` is a virtual pane mirrored from a `tmux -CC` gateway.
    pub(super) fn is_tmux_pane(&self, pane_id: PaneId) -> bool {
        self.tmux_virtual_panes.contains_key(&pane_id)
    }

    /// If `tab_id` is a virtual tmux tab, return the tab id hosting its gateway pane so batch
    /// actions such as "Close Other Tabs" never tear down the gateway underneath the kept tab.
    pub(super) fn tmux_gateway_tab_id_for_virtual_tab(&self, tab_id: u64) -> Option<u64> {
        let &(gateway_id, _) = self.tmux_virtual_tabs.get(&tab_id)?;
        let gw_idx = self.ws.tab_index_of(gateway_id)?;
        Some(self.ws.tabs[gw_idx].id)
    }

    /// Detach any tmux gateway pane(s) living inside `tab_id` (used before closing or transferring
    /// a tab that hosts a gateway).
    pub(super) fn detach_tmux_gateways_in_tab(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let gateway_panes: Vec<PaneId> = self
            .ws
            .tab_index_by_id(tab_id)
            .map(|idx| {
                self.ws.tabs[idx]
                    .all_panes()
                    .into_iter()
                    .filter(|pid| self.tmux_gateways.contains_key(pid))
                    .collect()
            })
            .unwrap_or_default();
        for gw_id in gateway_panes {
            self.detach_tmux_gateway(gw_id, window, cx);
        }
    }

    /// Send `detach-client\n` to every active tmux gateway during window shutdown so remote tmux
    /// sessions detach cleanly instead of hanging on a broken client pipe.
    pub(super) fn detach_all_tmux_gateways_for_shutdown(&mut self, cx: &gpui::App) {
        let gw_ids: Vec<PaneId> = self.tmux_gateways.keys().copied().collect();
        for gw_id in gw_ids {
            let outbound = self
                .tmux_gateways
                .get_mut(&gw_id)
                .filter(|gw| gw.controller.is_active())
                .map(|gw| gw.controller.detach().0)
                .unwrap_or_default();
            if !outbound.is_empty() {
                self.write_tmux_gateway(gw_id, &outbound, cx);
            }
            if let Some(ps) = self.ws.pane(gw_id)
                && let Some(tv) = ps.view.terminal(cx)
                && let Some(ctl) = tv.read(cx).tmux_control()
            {
                ctl.detach_complete();
            }
        }
    }

    /// Write raw control-mode command bytes to a gateway pane's underlying terminal session.
    fn write_tmux_gateway(&self, gateway_id: PaneId, bytes: &[u8], cx: &gpui::App) {
        if bytes.is_empty() {
            return;
        }
        if let Some(ps) = self.ws.pane(gateway_id)
            && let Some(tv) = ps.view.terminal(cx)
        {
            tv.read(cx).send(bytes);
        }
    }

    /// Toast one controller notice (dropped input, failed user command). Text from tmux is already
    /// sanitised by the controller; `toast` sanitises again.
    fn show_tmux_notice(&mut self, action: &TmuxUiAction, cx: &mut Context<Self>) {
        match action {
            TmuxUiAction::InputDropped { pane, bytes } => self.toast(
                ToastLevel::Warning,
                format!(
                    "tmux dropped {bytes} byte{} of typed input for pane {pane}",
                    if *bytes == 1 { "" } else { "s" }
                ),
                cx,
            ),
            TmuxUiAction::CommandFailed { what, message } => self.toast(
                ToastLevel::Warning,
                format!("tmux {what} failed: {message}"),
                cx,
            ),
            _ => {}
        }
    }

    /// Fix the session's colour the first time its name is known (`tmux_rows::settle_color`), and
    /// settle it again when the gateway has switched to another session.
    pub(super) fn settle_tmux_color(&mut self, gateway_id: PaneId) {
        let gateway_tab = self
            .ws
            .tab_index_of(gateway_id)
            .map_or(0, |i| self.ws.tabs[i].id);
        if let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) {
            let name = gw.controller.session_name();
            let session = gw.controller.session_id();
            let switched =
                session.is_some() && gw.color_session.is_some() && gw.color_session != session;
            let current = (!switched).then_some((gw.color_index, gw.color_fixed));
            (gw.color_index, gw.color_fixed) =
                tmux_rows::settle_color(&gw.host_label, name.as_deref(), gateway_tab, current);
            if session.is_some() {
                gw.color_session = session;
            }
        }
    }

    /// Toast everything the controller of `gateway_id` queued outside `feed_wire_bytes`.
    fn show_tmux_notices(&mut self, gateway_id: PaneId, cx: &mut Context<Self>) {
        let notices = self
            .tmux_gateways
            .get_mut(&gateway_id)
            .map(|gw| gw.controller.take_notices())
            .unwrap_or_default();
        for n in &notices {
            self.show_tmux_notice(n, cx);
        }
    }

    /// Ensure a `TmuxGatewayState` exists for `gateway_id`, spawning its wake pump task once.
    fn ensure_tmux_gateway(
        &mut self,
        gateway_id: PaneId,
        phase: TmuxGatewayPhase,
        cx: &mut Context<Self>,
    ) {
        if let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) {
            let changed = gw.phase != phase;
            gw.phase = phase;
            if phase == TmuxGatewayPhase::Attached && gw.attach_seq == 0 {
                self.tmux_attach_counter += 1;
                gw.attach_seq = self.tmux_attach_counter;
            }
            if changed {
                self.broadcast_reconcile(true, cx);
            }
            return;
        }
        let host_label = self
            .ws
            .pane(gateway_id)
            .map(|ps| {
                if !ps.open_label.is_empty() {
                    ps.open_label.clone()
                } else {
                    ps.title.clone()
                }
            })
            .unwrap_or_else(|| "local".to_string());
        let host_label = tab_title_text(&host_label, "local");

        let (wake_tx, mut wake_rx) = futures::channel::mpsc::unbounded::<()>();
        let wake = Arc::new(move || {
            let _ = wake_tx.unbounded_send(());
        });
        let controller = TmuxController::new(Some(wake));
        let cmd_task = cx.spawn(async move |this, cx| {
            while wake_rx.next().await.is_some() {
                let ok = this.update(cx, |root, cx| {
                    let out = root
                        .tmux_gateways
                        .get_mut(&gateway_id)
                        .map(|gw| gw.controller.drain_pane_cmds())
                        .unwrap_or_default();
                    if !out.is_empty() {
                        root.write_tmux_gateway(gateway_id, &out, cx);
                    }
                    root.show_tmux_notices(gateway_id, cx);
                });
                if ok.is_err() {
                    break;
                }
            }
        });
        let gateway_tab = self
            .ws
            .tab_index_of(gateway_id)
            .map_or(0, |i| self.ws.tabs[i].id);
        let (color_index, color_fixed) =
            tmux_rows::settle_color(&host_label, None, gateway_tab, None);
        let attach_seq = if phase == TmuxGatewayPhase::Attached {
            self.tmux_attach_counter += 1;
            self.tmux_attach_counter
        } else {
            0
        };
        self.tmux_gateways.insert(
            gateway_id,
            TmuxGatewayState {
                phase,
                host_label,
                controller,
                color_index,
                color_fixed,
                color_session: None,
                attach_seq,
                _cmd_task: Some(cmd_task),
                _resize_task: None,
                resize_gen: 0,
            },
        );
        self.broadcast_reconcile(true, cx);
    }

    /// Handle a `TmuxAdapterMsg` emitted by a gateway pane's stream adapter.
    pub(super) fn on_tmux_adapter_msg(
        &mut self,
        gateway_id: PaneId,
        msg: TmuxAdapterMsg,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ws.pane(gateway_id).is_none() {
            return;
        }
        match msg {
            TmuxAdapterMsg::Offer => {
                self.tmux_entry.on_offer(gateway_id);
                self.ensure_tmux_gateway(gateway_id, TmuxGatewayPhase::Asking, cx);
                cx.notify();
            }
            TmuxAdapterMsg::OfferDismissed => {
                self.tmux_entry.on_ended(gateway_id);
                // Clean up both `Asking` and `Attaching` (if the user clicked Attach right as the
                // pending offer ended before any `WireBytes` arrived).
                let can_dismiss = self
                    .tmux_gateways
                    .get(&gateway_id)
                    .is_some_and(|gw| !gw.controller.is_active());
                if can_dismiss {
                    self.tmux_gateways.remove(&gateway_id);
                    self.broadcast_reconcile(true, cx);
                    cx.notify();
                }
            }
            TmuxAdapterMsg::WireBytes(bytes) => {
                self.tmux_entry.on_wire(gateway_id);
                self.ensure_tmux_gateway(gateway_id, TmuxGatewayPhase::Attached, cx);
                let actions = self
                    .tmux_gateways
                    .get_mut(&gateway_id)
                    .map(|gw| gw.controller.feed_wire_bytes(&bytes))
                    .unwrap_or_default();
                self.settle_tmux_color(gateway_id);
                self.apply_tmux_actions(gateway_id, actions, window, cx);
            }
            TmuxAdapterMsg::ControlEnded => {
                self.tmux_entry.on_ended(gateway_id);
                if let Some(gw) = self.tmux_gateways.get_mut(&gateway_id)
                    && matches!(
                        gw.phase,
                        TmuxGatewayPhase::Attaching | TmuxGatewayPhase::Attached
                    )
                {
                    let torn = gw.controller.teardown(SessionEnd::Exited(0));
                    let orig_label = gw.host_label.clone();
                    self.tmux_gateways.remove(&gateway_id);
                    self.teardown_tmux_virtual_tabs(&torn, window, cx);
                    self.restore_gateway_label(gateway_id, &orig_label, window, cx);
                    self.broadcast_reconcile(true, cx);
                }
            }
        }
    }

    /// User clicked "Attach native tabs" on the `Ask` inline banner.
    pub(super) fn attach_tmux_gateway(
        &mut self,
        gateway_id: PaneId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) {
            gw.phase = TmuxGatewayPhase::Attaching;
        }
        if let Some(ps) = self.ws.pane(gateway_id)
            && let Some(tv) = ps.view.terminal(cx)
            && let Some(ctl) = tv.read(cx).tmux_control()
        {
            ctl.attach();
        }
        cx.notify();
    }

    /// User clicked "Detach / Keep raw" on the `Ask` inline banner: releases buffered bytes back
    /// to the raw terminal without injecting any remote commands.
    pub(super) fn decline_tmux_gateway(
        &mut self,
        gateway_id: PaneId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tmux_entry.on_declined(gateway_id);
        self.tmux_gateways.remove(&gateway_id);
        if let Some(ps) = self.ws.pane(gateway_id)
            && let Some(tv) = ps.view.terminal(cx)
            && let Some(ctl) = tv.read(cx).tmux_control()
        {
            ctl.keep_raw();
        }
        self.broadcast_reconcile(true, cx);
        cx.notify();
    }

    /// Detach cleanly from tmux (`detach-client`) and tear down all local virtual tabs/panes
    /// without killing the remote tmux session.
    pub(super) fn detach_tmux_gateway(
        &mut self,
        gateway_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut gw) = self.tmux_gateways.remove(&gateway_id) else {
            return;
        };
        if gw.phase == TmuxGatewayPhase::Asking {
            if let Some(ps) = self.ws.pane(gateway_id)
                && let Some(tv) = ps.view.terminal(cx)
                && let Some(ctl) = tv.read(cx).tmux_control()
            {
                ctl.keep_raw();
            }
            self.broadcast_reconcile(true, cx);
            cx.notify();
            return;
        }
        let (outbound, torn) = gw.controller.detach();
        if !outbound.is_empty() {
            self.write_tmux_gateway(gateway_id, &outbound, cx);
        }
        // The gateway is already out of `tmux_gateways`: show the notices of its own controller.
        for notice in gw.controller.take_notices() {
            self.show_tmux_notice(&notice, cx);
        }
        if let Some(ps) = self.ws.pane(gateway_id)
            && let Some(tv) = ps.view.terminal(cx)
            && let Some(ctl) = tv.read(cx).tmux_control()
        {
            ctl.detach_complete();
        }
        self.teardown_tmux_virtual_tabs(&torn, window, cx);
        self.restore_gateway_label(gateway_id, &gw.host_label, window, cx);
        self.broadcast_reconcile(true, cx);
        if let Some(tab_idx) = self.ws.tab_index_of(gateway_id) {
            self.select(tab_idx, window, cx);
        }
    }

    /// Handle abrupt gateway SSH/PTY disconnect or local close: tear down every virtual pane and
    /// tab cleanly so zero zombie panes or dangling `PaneId`s remain.
    pub(super) fn on_tmux_gateway_disconnected(
        &mut self,
        gateway_id: PaneId,
        end: &SessionEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut gw) = self.tmux_gateways.remove(&gateway_id) else {
            return;
        };
        let torn = gw.controller.on_gateway_disconnected(end);
        self.teardown_tmux_virtual_tabs(&torn, window, cx);
        self.restore_gateway_label(gateway_id, &gw.host_label, window, cx);
    }

    /// Before closing a tab, if it contains any active tmux gateway pane(s), detach cleanly
    /// (`detach-client`) and tear down their virtual tmux tabs without killing the remote tmux
    /// session. Returns `true` if `tab_id` itself is a virtual tmux tab whose close was delegated
    /// to tmux (`kill-pane` for its panes).
    pub(super) fn prepare_close_tab_for_tmux(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(&(gateway_id, _)) = self.tmux_virtual_tabs.get(&tab_id)
            && self
                .tmux_gateways
                .get(&gateway_id)
                .is_some_and(|gw| gw.controller.is_active())
        {
            let pane_ids: Vec<TmuxPaneId> = self
                .ws
                .tab_index_by_id(tab_id)
                .map(|idx| {
                    self.ws.tabs[idx]
                        .all_panes()
                        .into_iter()
                        .filter_map(|pid| self.tmux_virtual_panes.get(&pid).map(|vp| vp.pane))
                        .collect()
                })
                .unwrap_or_default();
            if !pane_ids.is_empty() {
                let mut outbound = Vec::new();
                if let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) {
                    for tp in pane_ids {
                        outbound.extend_from_slice(&gw.controller.kill_pane(tp));
                    }
                }
                self.show_tmux_notices(gateway_id, cx);
                if !outbound.is_empty() {
                    self.write_tmux_gateway(gateway_id, &outbound, cx);
                    return true;
                }
            }
        }

        // If this tab contains any gateway pane(s), send `detach-client` and cleanly tear down
        // all of their virtual tmux tabs BEFORE closing the gateway tab itself.
        self.detach_tmux_gateways_in_tab(tab_id, window, cx);
        false
    }

    /// Route `SplitPane` on a virtual tmux pane to tmux (`split-window -h/-v -t %id`) so tmux
    /// replies with `%layout-change` as the single source of truth. Returns `true` if handled.
    pub(super) fn tmux_split_pane(
        &mut self,
        pane_id: PaneId,
        axis: Axis,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(&vp) = self.tmux_virtual_panes.get(&pane_id) else {
            return false;
        };
        let tmux_axis = match axis {
            Axis::Horizontal => TmuxSplitAxis::Horizontal,
            Axis::Vertical => TmuxSplitAxis::Vertical,
        };
        let outbound = self
            .tmux_gateways
            .get_mut(&vp.gateway)
            .map(|gw| gw.controller.split_window(vp.pane, tmux_axis))
            .unwrap_or_default();
        if !outbound.is_empty() {
            self.write_tmux_gateway(vp.gateway, &outbound, cx);
        }
        self.show_tmux_notices(vp.gateway, cx);
        true
    }

    /// Route user-initiated `ClosePane` on a virtual tmux pane to tmux (`kill-pane -t %id`).
    /// Returns `true` if handled via tmux (pane will be removed when `%layout-change` / `%window-close`
    /// arrives).
    pub(super) fn tmux_kill_pane(&mut self, pane_id: PaneId, cx: &mut Context<Self>) -> bool {
        let Some(&vp) = self.tmux_virtual_panes.get(&pane_id) else {
            return false;
        };
        let outbound = self
            .tmux_gateways
            .get_mut(&vp.gateway)
            .filter(|gw| gw.controller.is_active())
            .map(|gw| gw.controller.kill_pane(vp.pane))
            .unwrap_or_default();
        self.show_tmux_notices(vp.gateway, cx);
        if outbound.is_empty() {
            return false;
        }
        self.write_tmux_gateway(vp.gateway, &outbound, cx);
        true
    }

    /// Notify the tmux controller when a virtual tmux tab's viewport grid size changes (debounced
    /// `150 ms` and suppressed while applying an inbound `%layout-change`).
    pub(super) fn tmux_on_tab_resized(
        &mut self,
        tab_id: u64,
        cols: u16,
        rows: u16,
        cx: &mut Context<Self>,
    ) {
        let Some(&(gateway_id, tmux_win)) = self.tmux_virtual_tabs.get(&tab_id) else {
            return;
        };
        let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) else {
            return;
        };
        let now = Instant::now();
        if !gw.controller.request_resize(tmux_win, cols, rows, now) {
            return;
        }
        self.schedule_tmux_resize_timer(gateway_id, cx);
    }

    fn schedule_tmux_resize_timer(&mut self, gateway_id: PaneId, cx: &mut Context<Self>) {
        let now = Instant::now();
        let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) else {
            return;
        };
        let Some(deadline) = gw.controller.next_resize_deadline() else {
            gw._resize_task = None;
            return;
        };
        let delay = deadline.saturating_duration_since(now);
        gw.resize_gen = gw.resize_gen.wrapping_add(1);
        let resize_gen = gw.resize_gen;
        gw._resize_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |root, cx| {
                let (out, has_more) = match root
                    .tmux_gateways
                    .get_mut(&gateway_id)
                    .filter(|g| g.resize_gen == resize_gen)
                {
                    Some(g) => {
                        let out = g.controller.flush_due_resizes(Instant::now());
                        let has_more = g.controller.next_resize_deadline().is_some();
                        (out, has_more)
                    }
                    None => return,
                };
                if !out.is_empty() {
                    root.write_tmux_gateway(gateway_id, &out, cx);
                }
                root.show_tmux_notices(gateway_id, cx);
                if has_more {
                    root.schedule_tmux_resize_timer(gateway_id, cx);
                }
            });
        }));
    }

    /// Render the inline `Ask` confirmation banner or `Attached` gateway status view for `pane_id`.
    pub(super) fn render_tmux_gateway_overlay(
        &self,
        pane_id: PaneId,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let gw = self.tmux_gateways.get(&pane_id)?;
        let this = cx.entity();
        match gw.phase {
            TmuxGatewayPhase::Asking => {
                let (t_attach, t_decline) = (this.clone(), this);
                Some(
                    div()
                        .id(("tmux-ask-banner", pane_id.raw()))
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .px(px(12.0))
                        .py(px(8.0))
                        .bg(hsla(p.panel))
                        .border_b_1()
                        .border_color(hsla(p.accent))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(hsla(p.text))
                                        .child("tmux control mode detected"),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(hsla(p.text_dim))
                                        .child("Attach native tabs and splits for this tmux session, or keep raw output."),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(button(
                                    ("tmux-ask-attach", pane_id.raw()),
                                    "Attach native tabs",
                                    ButtonKind::Primary,
                                    true,
                                    p,
                                    move |_e, window, cx| {
                                        t_attach.update(cx, |r, cx| {
                                            r.attach_tmux_gateway(pane_id, window, cx);
                                        });
                                    },
                                ))
                                .child(button(
                                    ("tmux-ask-decline", pane_id.raw()),
                                    "Detach / Keep raw",
                                    ButtonKind::Secondary,
                                    true,
                                    p,
                                    move |_e, window, cx| {
                                        t_decline.update(cx, |r, cx| {
                                            r.decline_tmux_gateway(pane_id, window, cx);
                                        });
                                    },
                                )),
                        )
                        .into_any_element(),
                )
            }
            TmuxGatewayPhase::Attaching | TmuxGatewayPhase::Attached => {
                let summary = gw.controller.gateway_summary();
                let header = gateway_tab_title(&gw.host_label);
                let mut health = format!(
                    "Connected \u{00b7} {} window{}, {} pane{}",
                    summary.windows.len(),
                    if summary.windows.len() == 1 { "" } else { "s" },
                    summary.total_panes,
                    if summary.total_panes == 1 { "" } else { "s" },
                );
                if summary.paused_panes > 0 {
                    health.push_str(&format!(" \u{00b7} {} paused", summary.paused_panes));
                }
                let (t_new, t_detach) = (this.clone(), this.clone());
                let mut win_list = div().flex().flex_col().gap(px(4.0)).w_full();
                if summary.windows.is_empty() {
                    win_list = win_list.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child("Synchronizing tmux windows\u{2026}"),
                    );
                } else {
                    for w in &summary.windows {
                        let tab_id = w.tab_id;
                        let t_pick = this.clone();
                        let pane_word = if w.pane_count == 1 { "pane" } else { "panes" };
                        let hover_bg = p.hover;
                        win_list = win_list.child(
                            div()
                                .id(("tmux-gw-win", tab_id))
                                .w_full()
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(5.0))
                                .bg(hsla(p.panel))
                                .border_1()
                                .border_color(hsla(if w.active { p.accent } else { p.border }))
                                .cursor_pointer()
                                .hover(move |s| s.bg(hsla(hover_bg)))
                                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(move |_e, window, cx| {
                                    t_pick.update(cx, |r, cx| {
                                        r.select_tmux_tab(tab_id, window, cx);
                                    });
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(crate::ui::widgets::badge(
                                            w.window.to_string(),
                                            p.accent,
                                            p.accent_fg,
                                        ))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(hsla(p.text))
                                                .child(w.name.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(hsla(p.text_dim))
                                        .child(format!("{} {pane_word}", w.pane_count)),
                                ),
                        );
                    }
                }

                let mut card = div()
                    .w(px(520.0))
                    .max_w_full()
                    .p(px(18.0))
                    .rounded(px(8.0))
                    .bg(hsla(p.raised))
                    .border_1()
                    .border_color(hsla(p.border))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(hsla(p.text))
                                    .child(header),
                            )
                            .when_some(summary.session_name, |d, name| {
                                d.child(crate::ui::widgets::badge(name, p.accent, p.accent_fg))
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child(health),
                    )
                    .child(win_list)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(button(
                                ("tmux-gw-new-win", pane_id.raw()),
                                "New tmux window",
                                ButtonKind::Secondary,
                                true,
                                p,
                                move |_e, _window, cx| {
                                    t_new.update(cx, |r, cx| r.tmux_new_window(pane_id, cx));
                                },
                            ))
                            .child(button(
                                ("tmux-gw-detach", pane_id.raw()),
                                "Detach tmux",
                                ButtonKind::Danger,
                                true,
                                p,
                                move |_e, window, cx| {
                                    t_detach.update(cx, |r, cx| {
                                        r.detach_tmux_gateway(pane_id, window, cx);
                                    });
                                },
                            )),
                    );

                card = card.on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                });

                Some(
                    div()
                        .id(("tmux-gateway-view", pane_id.raw()))
                        .absolute()
                        .inset_0()
                        .bg(hsla(p.bg))
                        .p(px(24.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(card)
                        .into_any_element(),
                )
            }
        }
    }

    fn apply_tmux_actions(
        &mut self,
        gateway_id: PaneId,
        actions: Vec<TmuxUiAction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut need_title_refresh = false;
        let mut need_notify = false;
        for action in actions {
            match action {
                TmuxUiAction::Entered => {
                    if let Some(gw) = self.tmux_gateways.get(&gateway_id)
                        && let Some(ps) = self.ws.pane_mut(gateway_id)
                    {
                        let gw_title = gateway_tab_title(&gw.host_label);
                        ps.open_label = gw_title.clone();
                        ps.title = gw_title;
                    }
                    need_title_refresh = true;
                }
                TmuxUiAction::SessionChanged { torn_down } => {
                    if !torn_down.is_empty() {
                        self.teardown_tmux_virtual_tabs(&torn_down, window, cx);
                        need_title_refresh = true;
                    } else {
                        need_notify = true;
                    }
                }
                TmuxUiAction::WindowSynced {
                    window: tmux_win,
                    tab_id,
                    name,
                    layout,
                    active,
                    added_panes,
                    removed_panes,
                } => {
                    self.apply_tmux_window_sync(
                        gateway_id,
                        tmux_win,
                        tab_id,
                        name,
                        layout,
                        active,
                        added_panes,
                        removed_panes,
                        window,
                        cx,
                    );
                    need_title_refresh = true;
                }
                TmuxUiAction::WindowRenamed { tab_id, name } => {
                    let clean = tab_title_text(&name, "tmux");
                    if let Some(idx) = self.ws.tab_index_by_id(tab_id) {
                        let panes = self.ws.tabs[idx].all_panes();
                        for pid in panes {
                            if let Some(ps) = self.ws.pane_mut(pid) {
                                ps.open_label = clean.clone();
                                ps.title = clean.clone();
                            }
                        }
                        self.ws.tabs[idx].title = clean;
                    }
                    need_title_refresh = true;
                }
                TmuxUiAction::WindowClosed { tab_id, pane_ids } => {
                    let torn = vec![TmuxTeardownWindow {
                        window: TmuxWindowId(0),
                        tab_id,
                        pane_ids,
                    }];
                    self.teardown_tmux_virtual_tabs(&torn, window, cx);
                    need_title_refresh = true;
                }
                TmuxUiAction::ActiveWindowChanged => {
                    need_notify = true;
                }
                TmuxUiAction::SessionRenamed => {
                    // The row title, the picker and the Overview read the name when drawn.
                    need_title_refresh = true;
                }
                TmuxUiAction::Exited { reason, torn_down } => {
                    let orig_label = self
                        .tmux_gateways
                        .remove(&gateway_id)
                        .map(|g| g.host_label)
                        .unwrap_or_else(|| "local".into());
                    self.teardown_tmux_virtual_tabs(&torn_down, window, cx);
                    self.restore_gateway_label(gateway_id, &orig_label, window, cx);
                    self.broadcast_reconcile(true, cx);
                    if let Some(r) = reason {
                        let clean = tab_title_text(&r, "");
                        if !clean.is_empty() {
                            self.toast(ToastLevel::Info, format!("tmux exited: {clean}"), cx);
                        }
                    }
                    need_title_refresh = true;
                }
                TmuxUiAction::Aborted { error, torn_down } => {
                    let orig_label = self
                        .tmux_gateways
                        .remove(&gateway_id)
                        .map(|g| g.host_label)
                        .unwrap_or_else(|| "local".into());
                    self.teardown_tmux_virtual_tabs(&torn_down, window, cx);
                    self.restore_gateway_label(gateway_id, &orig_label, window, cx);
                    self.broadcast_reconcile(true, cx);
                    self.toast(
                        ToastLevel::Warning,
                        format!("tmux control mode aborted: {error}"),
                        cx,
                    );
                    need_title_refresh = true;
                }
                TmuxUiAction::Outbound(bytes) => {
                    self.write_tmux_gateway(gateway_id, &bytes, cx);
                }
                notice @ (TmuxUiAction::InputDropped { .. }
                | TmuxUiAction::CommandFailed { .. }) => {
                    self.show_tmux_notice(&notice, cx);
                }
            }
        }
        if need_title_refresh {
            self.refresh_titles(window, cx);
        } else if need_notify {
            cx.notify();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_tmux_window_sync(
        &mut self,
        gateway_id: PaneId,
        tmux_win: TmuxWindowId,
        tab_id: u64,
        name: String,
        layout: panes::Layout,
        active: bool,
        added_panes: Vec<NewTmuxPane>,
        removed_panes: Vec<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) {
            gw.controller.set_applying_inbound_layout(true);
        }

        // Snapshot security & privacy policy from gateway (CRITICAL: Private & Prod Shield inheritance).
        let gw_private = self.pane_is_private(gateway_id);
        let gw_env = self.pane_env_label(gateway_id, cx);
        let (gw_layers, gw_bookmark_id, gw_observe) = match self.ws.pane(gateway_id) {
            Some(ps) => (
                ps.layers.clone(),
                ps.live_bookmark_id(cx).map(str::to_string),
                ps.view.is_observe(cx),
            ),
            None => (Layers::default(), None, false),
        };
        let inherited = TmuxInheritedSecurity::from_gateway(gw_private, &gw_env, gw_observe);
        let virt_layers = inherited_layers_for_virtual(&gw_layers, &inherited);
        let fw_enabled = crate::prod_shield::firewall_enabled(&self.settings);
        let custom_rules = Arc::new(crate::prod_shield::custom_rules(&self.settings));
        let clean_name = tab_title_text(&name, &tmux_win.to_string());
        // The area as it will be once the session's second row is drawn.
        let area = self.content_size(window);
        let size = gpui::size(
            area.width,
            px(crate::ui::tmux_rows::tmux_pane_height(
                f32::from(area.height),
                self.tmux_row_height(),
                crate::ui::tabs::TMUX_ROW_HEIGHT,
            )),
        );

        let mut new_states: Vec<(PaneId, PaneState)> = Vec::with_capacity(added_panes.len());
        for new_pane in added_panes {
            let pid = new_pane.pane_id;
            let tmux_pane = new_pane.tmux_pane;
            let mut settings = self.term_settings(&virt_layers, cx);
            settings.log = None;
            let tid = self.theme_id_of(&virt_layers, None, false).to_string();
            let theme = self.renderer_theme(&tid, settings.min_contrast);
            let (cols, rows) = estimate_grid_for(window, &settings.font, settings.font_size, size);
            let pane_title = clean_name.clone();
            let prod_fw = fw_enabled && inherited.is_production;
            let rules = custom_rules.clone();
            let obs = inherited.observe;
            let view = cx.new(|cx| {
                let mut tv = TerminalView::from_connected_with(
                    settings,
                    theme,
                    pane_title.clone(),
                    new_pane.connected,
                    None,
                    cols,
                    rows,
                    cx,
                );
                tv.set_observe(obs, cx);
                tv.set_prod_firewall(prod_fw, rules);
                tv
            });
            let pane = Pane::Local(view);
            let sub = self.subscribe_pane(pid, &pane, None, window, cx);
            self.tmux_virtual_panes.insert(
                pid,
                TmuxVirtualPane {
                    gateway: gateway_id,
                    window: tmux_win,
                    pane: tmux_pane,
                },
            );
            new_states.push((
                pid,
                PaneState {
                    view: pane,
                    title: clean_name.clone(),
                    osc: String::new(),
                    bookmark_id: gw_bookmark_id.clone(),
                    fingerprint: None,
                    layers: virt_layers.clone(),
                    log: LogMeta {
                        overrides: None,
                        host: "tmux".into(),
                        kind: "tmux",
                        title: clean_name.clone(),
                        stopped: false,
                    },
                    private: inherited.private,
                    quick_text: None,
                    open_label: clean_name.clone(),
                    activity: Default::default(),
                    history_target: None,
                    broadcast_opt_out: false,
                    origin: LocalOrigin::DefaultShell,
                    _sub: Some(sub),
                },
            ));
        }

        let inserted_pids: Vec<PaneId> = new_states.iter().map(|(pid, _)| *pid).collect();
        self.tmux_virtual_tabs
            .insert(tab_id, (gateway_id, tmux_win));

        let prev_active_pane = self.ws.active_pane_id();
        let was_active_tab = self
            .ws
            .tab_index_by_id(tab_id)
            .is_some_and(|i| i == self.ws.active);

        let was_new_tab = self.ws.tab_index_by_id(tab_id).is_none();
        // A window another client made is current in tmux, but the tab shown here is the person's:
        // it moves only inside this session (its gateway tab, or one of its windows), never off a
        // plain tab or another session where keys are being typed.
        let shown_in_session = self.shown_tab_is_of_session(gateway_id);
        if was_new_tab {
            if let Some(idx) = self
                .ws
                .push_layout_tab(tab_id, clean_name, None, layout, new_states)
            {
                if active && shown_in_session {
                    self.select(idx, window, cx);
                }
            } else {
                self.tmux_virtual_tabs.remove(&tab_id);
                for pid in &inserted_pids {
                    self.tmux_virtual_panes.remove(pid);
                }
            }
        } else if let Some(removed_states) = self.ws.sync_tab_layout(tab_id, layout, new_states) {
            if !removed_states.is_empty() {
                self.cancel_pane_drag(window, cx);
            }
            let mut active_removed = false;
            for (rid, st) in removed_states {
                if prev_active_pane == Some(rid) {
                    active_removed = true;
                }
                self.tmux_virtual_panes.remove(&rid);
                let was_private = st.private;
                drop(st);
                crate::window_hub::fleet_pane_ended(Some(self.window_id), rid, was_private, cx);
                self.pending.drop_pane(rid);
            }
            if active_removed {
                if let Some(pid) = prev_active_pane {
                    self.broadcast_active_closed(pid, cx);
                }
                if was_active_tab {
                    self.intent = Some(Intent::ActivePane);
                }
            }
        } else {
            for pid in &inserted_pids {
                self.tmux_virtual_panes.remove(pid);
            }
        }

        for rid in removed_panes {
            self.tmux_virtual_panes.remove(&rid);
        }

        self.broadcast_reconcile(false, cx);
        self.prune_marks();
        self.sync_prod_firewalls(cx);
        self.sync_pane_visibility(cx);
        self.apply_sizes(window, cx);

        if let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) {
            gw.controller.set_applying_inbound_layout(false);
        }
    }

    /// Close virtual tmux tabs locally without sending `kill-pane` to tmux.
    fn teardown_tmux_virtual_tabs(
        &mut self,
        windows: &[TmuxTeardownWindow],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if windows.is_empty() {
            return;
        }
        let mut removed_any = false;
        let mut active_removed = false;
        let old_active = self.ws.active;
        let prev_active_pane = self.ws.active_pane_id();
        // Where to land when the shown window is among those closing. While the session is still
        // drawn (a window closed, or the session switched), the neighbouring window of it. When
        // the session itself ended (its gateway is out of `tmux_gateways` already: tmux exited,
        // the connection dropped, a detach), its windows are plain tabs to the rows, so the
        // session's own gateway tab, where its status is, comes first when it still exists.
        let closing: Vec<u64> = windows.iter().map(|w| w.tab_id).collect();
        let successor = self
            .ws
            .tabs
            .get(old_active)
            .map(|t| t.id)
            .and_then(|active| {
                if !closing.contains(&active) {
                    return None;
                }
                let session_ended = self
                    .tmux_virtual_tabs
                    .get(&active)
                    .is_some_and(|(g, _)| !self.tmux_gateways.contains_key(g));
                if session_ended {
                    self.tmux_gateway_tab_id_for_virtual_tab(active)
                        .or_else(|| self.tmux_successor_after_close(&closing))
                } else {
                    self.tmux_successor_after_close(&closing)
                        .or_else(|| self.tmux_gateway_tab_id_for_virtual_tab(active))
                }
            });
        for w in windows {
            self.tmux_virtual_tabs.remove(&w.tab_id);
            for pid in &w.pane_ids {
                self.tmux_virtual_panes.remove(pid);
            }
            let Some(idx) = self.ws.tab_index_by_id(w.tab_id) else {
                continue;
            };
            let removed = self.ws.close_tab(idx);
            if removed.is_empty() {
                continue;
            }
            removed_any = true;
            let ids: Vec<(PaneId, bool)> =
                removed.iter().map(|(id, st)| (*id, st.private)).collect();
            drop(removed);
            for &(id, was_private) in &ids {
                if prev_active_pane == Some(id) {
                    active_removed = true;
                }
                self.tmux_virtual_panes.remove(&id);
                crate::window_hub::fleet_pane_ended(Some(self.window_id), id, was_private, cx);
                self.pending.drop_pane(id);
            }
        }
        if removed_any {
            self.cancel_pane_drag(window, cx);
            if active_removed && let Some(pid) = prev_active_pane {
                self.broadcast_active_closed(pid, cx);
            }
            self.broadcast_reconcile(false, cx);
            self.prune_marks();
            self.prune_quick_saves();
            if !self.ws.is_empty() {
                let to = successor
                    .and_then(|id| self.ws.tab_index_by_id(id))
                    .unwrap_or(self.ws.active.min(self.ws.tabs.len() - 1));
                self.select(to, window, cx);
            } else {
                self.after_tab_removed(0, old_active, None, window, cx);
            }
        }
    }

    fn restore_gateway_label(
        &mut self,
        gateway_id: PaneId,
        orig_label: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ps) = self.ws.pane_mut(gateway_id) {
            ps.open_label = orig_label.to_string();
            ps.title = orig_label.to_string();
        }
        self.refresh_titles(window, cx);
    }
}

#[cfg(all(test, not(windows)))]
mod root_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmux_ui::TmuxCcMode;

    use crate::quick_run::Gate;
    use std::time::{Duration, Instant};

    fn facts() -> OpenTmuxFacts {
        OpenTmuxFacts {
            is_tmux: false,
            supports_tmux: true,
            mode: TmuxCcMode::Ask,
            starting: false,
            declined: false,
            busy: false,
            gate: Gate::Ready,
        }
    }

    #[test]
    fn open_session_plan_covers_every_outcome_in_order() {
        use OpenTmuxPlan::*;
        assert_eq!(open_tmux_plan(&facts()), Send);
        assert_eq!(
            open_tmux_plan(&OpenTmuxFacts {
                mode: TmuxCcMode::Auto,
                ..facts()
            }),
            Send
        );
        // Already tmux wins over everything else.
        let everything_else = OpenTmuxFacts {
            is_tmux: true,
            supports_tmux: false,
            mode: TmuxCcMode::Off,
            starting: true,
            declined: true,
            busy: true,
            gate: Gate::Hidden,
        };
        assert_eq!(open_tmux_plan(&everything_else), AlreadyTmux);
        // Not a local or SSH terminal: refused whatever else is true.
        let f = OpenTmuxFacts {
            supports_tmux: false,
            mode: TmuxCcMode::Off,
            starting: true,
            declined: true,
            busy: true,
            gate: Gate::Hidden,
            ..facts()
        };
        assert_eq!(open_tmux_plan(&f), Unsupported);
        // Setting Off: typing would fill the tab with control text.
        let f = OpenTmuxFacts {
            mode: TmuxCcMode::Off,
            starting: true,
            ..facts()
        };
        assert_eq!(open_tmux_plan(&f), ModeOff);
        // In flight, then declined (tmux still runs raw), then pane state.
        let f = OpenTmuxFacts {
            starting: true,
            declined: true,
            busy: true,
            ..facts()
        };
        assert_eq!(open_tmux_plan(&f), Starting);
        let f = OpenTmuxFacts {
            declined: true,
            busy: true,
            gate: Gate::AppPrompt,
            ..facts()
        };
        assert_eq!(open_tmux_plan(&f), StillRunning);
        let f = OpenTmuxFacts {
            busy: true,
            gate: Gate::Hidden,
            ..facts()
        };
        assert_eq!(open_tmux_plan(&f), NotReady(Gate::Hidden));
        for gate in [
            Gate::Hidden,
            Gate::AppPrompt,
            Gate::ObserveMode,
            Gate::NotAtTerminal,
        ] {
            let f = OpenTmuxFacts { gate, ..facts() };
            assert_eq!(open_tmux_plan(&f), NotReady(gate));
            assert!(!gate_refusal(gate).is_empty());
        }
        let f = OpenTmuxFacts {
            busy: true,
            ..facts()
        };
        assert_eq!(open_tmux_plan(&f), Busy);
    }

    #[test]
    fn a_start_in_flight_expires_and_ends_with_the_offer_or_the_attach() {
        let pane = PaneId::alloc();
        let other = PaneId::alloc();
        let t0 = Instant::now();
        let mut t = TmuxEntryTracker::default();
        assert!(!t.is_starting(pane, t0));
        t.start(pane, t0);
        assert!(t.is_starting(pane, t0));
        assert!(!t.is_starting(other, t0), "per pane");
        assert!(t.is_starting(pane, t0 + START_WINDOW - Duration::from_millis(1)));
        assert!(!t.is_starting(pane, t0 + START_WINDOW), "expires");
        // An offer, the first attach bytes, a dismissed offer or the end each stop the wait.
        t.start(pane, t0);
        t.on_offer(pane);
        assert!(!t.is_starting(pane, t0));
        t.start(pane, t0);
        t.on_wire(pane);
        assert!(!t.is_starting(pane, t0));
        t.start(pane, t0);
        t.on_ended(pane);
        assert!(!t.is_starting(pane, t0));
        t.start(pane, t0);
        t.forget(pane);
        assert!(!t.is_starting(pane, t0));
    }

    #[test]
    fn a_declined_offer_is_remembered_until_the_control_mode_ends_or_the_pane_closes() {
        let pane = PaneId::alloc();
        let other = PaneId::alloc();
        let t0 = Instant::now();
        let mut t = TmuxEntryTracker::default();
        t.start(pane, t0);
        t.on_declined(pane);
        assert!(t.is_declined(pane));
        assert!(!t.is_starting(pane, t0), "a decline ends the wait");
        assert!(!t.is_declined(other), "per pane");
        // Time alone does not clear it: tmux keeps running raw in the pane.
        assert!(t.is_declined(pane));
        t.on_ended(pane);
        assert!(!t.is_declined(pane));
        t.on_declined(pane);
        t.forget(pane);
        assert!(!t.is_declined(pane));
        // A fresh offer means tmux was started again: the old decline is stale.
        t.on_declined(pane);
        t.on_offer(pane);
        assert!(!t.is_declined(pane));
    }

    #[test]
    fn open_session_command_is_the_documented_one() {
        assert_eq!(OPEN_TMUX_COMMAND, "tmux -CC new-session -A -s main");
    }

    #[test]
    fn select_window_is_sent_only_when_tmux_current_window_is_known_and_another() {
        let (a, b) = (TmuxWindowId(1), TmuxWindowId(2));
        assert!(select_window_needed(Some(a), b));
        assert!(!select_window_needed(Some(a), a), "already current");
        assert!(!select_window_needed(None, b), "unknown: send nothing");
    }

    #[test]
    fn gateway_label_is_not_saved_as_the_tmux_title() {
        // Attached: the pane open_label is the gateway title (the tab shows it, and
        // `refresh_titles` derives the title from it); what is written down is the host label.
        let open_label = gateway_tab_title("prod-web");
        assert_eq!(open_label, "tmux gateway \u{00b7} prod-web");
        assert_eq!(saved_pane_label(&open_label, Some("prod-web")), "prod-web");
        assert_eq!(saved_pane_label("prod-web", None), "prod-web");
    }

    #[test]
    fn gateway_tab_title_sanitizes_untrusted_host_text() {
        assert_eq!(
            gateway_tab_title("prod-web-01"),
            "tmux gateway · prod-web-01"
        );
        assert_eq!(gateway_tab_title(""), "tmux gateway · local");
        let hostile = gateway_tab_title("web\x1b]0;evil\x07\n\u{202e}host");
        assert!(hostile.starts_with("tmux gateway · "));
        assert!(!hostile.contains('\x1b'));
        assert!(!hostile.contains('\n'));
        assert!(!hostile.contains('\u{202e}'));
    }

    #[test]
    fn virtual_tmux_panes_inherit_prod_shield_env_label_and_private_flag() {
        let gw_layers = Layers {
            profile_id: Some("prod-prof".into()),
            env_label: None,
            ..Layers::default()
        };
        let prod_env = crate::prod_shield::PaneEnv {
            is_production: true,
            label_id: Some("production".into()),
            label_name: Some("Production".into()),
        };
        let sec = TmuxInheritedSecurity::from_gateway(true, &prod_env, true);
        assert!(sec.private);
        assert!(sec.is_production);
        assert!(sec.observe);

        let virt_layers = inherited_layers_for_virtual(&gw_layers, &sec);
        assert_eq!(virt_layers.env_label.as_deref(), Some("production"));
        assert_eq!(virt_layers.profile_id.as_deref(), Some("prod-prof"));
    }
}
