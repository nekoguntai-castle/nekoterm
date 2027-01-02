//! Root-side orchestration for native `tmux -CC` workspace integration:
//! gateway tab banner & status view, native virtual tabs/splits mirroring `%layout-change`,
//! debounced window resizing, Prod Shield & Private inheritance, and clean detach/disconnect teardown.

use super::*;
use crate::session::SessionEnd;
use crate::tmux_ui::{
    LocalTmuxPane, NewTmuxPane, TmuxAdapterMsg, TmuxController, TmuxInheritedSecurity,
    TmuxTeardownWindow, TmuxUiAction,
};
use crate::ui::display::tab_title_text;
use crate::ui::flex::LayoutExt;
use crate::ui::scale::{R_FLOAT, T_BODY, T_HEADING, T_SMALL};
use crate::ui::tmux_rows;
use crate::ui::widgets::Btn;
use futures::StreamExt as _;
use nekoterm_core::tmux_cc::{TmuxPaneId, TmuxSessionId, TmuxSplitAxis, TmuxWindowId};
use nekoterm_store::Color;

/// The command typed into a local or SSH terminal to start tmux in control mode. `-A` attaches to
/// the session `main` when it exists and makes it otherwise, so repeating the action is harmless.
pub(super) const OPEN_TMUX_COMMAND: &str = "tmux -CC new-session -A -s main";

/// How long a typed start command counts as "starting" before the entry may be used again. The
/// banner (or, in Auto mode, the first control bytes) normally arrives within a second or two;
/// if tmux is missing nothing arrives, and the entry must not stay blocked.
///
/// The same window decides whether an offer is the answer to the person's own request (it then
/// attaches without asking). Trade-off: a control-mode offer that arrives inside the window after
/// the person used "Open tmux session as tabs" attaches without the question even if it came from
/// something else; the window is short (3 s) to keep that chance small, and a slow link whose
/// answer comes later is asked as before.
pub(super) const START_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);

/// Per-pane memory of what the entry did, so a second use cannot type into a tmux that is still
/// starting or still running raw. Pure: callers pass the time.
#[derive(Default)]
pub(super) struct TmuxEntryTracker {
    starting: HashMap<PaneId, std::time::Instant>,
    /// Panes where the person kept the raw view, with the pane's command counter then (None
    /// when it has none, no shell integration): a command that starts after it means tmux
    /// was left.
    declined: HashMap<PaneId, Option<u64>>,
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
    ///
    /// Returns true when the person asked for this: the entry typed the start command in the last
    /// [`START_WINDOW`], so the offer is the answer to their own request and is attached at once
    /// without asking again. A `tmux -CC` typed by hand (nothing in flight) still asks.
    pub(super) fn on_offer(&mut self, pane: PaneId, now: std::time::Instant) -> bool {
        let asked = self.is_starting(pane, now);
        self.starting.remove(&pane);
        self.declined.remove(&pane);
        asked
    }

    /// Control-mode bytes arrived (an Auto attach, or the answer to an offer).
    pub(super) fn on_wire(&mut self, pane: PaneId) {
        self.starting.remove(&pane);
    }

    /// The user chose "Detach / Keep raw": tmux keeps running raw in the pane.
    pub(super) fn on_declined(&mut self, pane: PaneId, command_seq: Option<u64>) {
        self.starting.remove(&pane);
        self.declined.insert(pane, command_seq);
    }

    /// Is tmux still running raw in `pane`? `command_seq` is the pane's command counter now.
    pub(super) fn is_declined(&self, pane: PaneId, command_seq: Option<u64>) -> bool {
        match self.declined.get(&pane) {
            None => false,
            // Marks were seen when it was kept: a command since then means tmux was left.
            Some(Some(at)) => command_seq.is_none_or(|now| now == *at),
            Some(None) => true,
        }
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
    /// A Mosh session carries screens, not the byte stream control mode needs.
    Mosh,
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
    /// The pane runs a Mosh session.
    pub mosh: bool,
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
    } else if f.mosh {
        OpenTmuxPlan::Mosh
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

/// Why "Open tmux session as tabs" is disabled in a Mosh session.
pub(super) const NO_TMUX_IN_MOSH: &str = "tmux control mode is not available in a Mosh session.";

/// Why a pane that cannot take text is refused (the same reasons `run_send_text` gives).
pub(super) fn gate_refusal(gate: crate::quick_run::Gate) -> &'static str {
    use crate::quick_run::Gate;
    match gate {
        Gate::Hidden => "tmux was not started: the program in this pane is asking for a password.",
        Gate::AppPrompt => {
            "tmux was not started: this pane is showing a prompt that needs an answer first."
        }
        Gate::ObserveMode => "tmux was not started: this pane is Watch only (typing is not sent).",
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
    /// Original sanitized label of the gateway pane before renaming to `"tmux@<host>"`.
    pub host_label: String,
    /// What the connection under this gateway is told apart by (`tmux_rows::connection_identity`):
    /// part of the session's colour, so two connections with one label do not share it. Fixed
    /// when the gateway is made.
    pub connection: String,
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

/// What renaming a tab renames on the tmux server (`Root::tmux_rename_target`): which window or
/// session the prompt was opened for (checked again when the answer comes), and the name it has
/// now (what the prompt starts with; empty when not known whole).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TmuxRename {
    /// The tmux window `window` shown by `tab_id` (`rename-window`).
    Window {
        gateway: PaneId,
        tab_id: u64,
        window: TmuxWindowId,
        current: String,
    },
    /// The session `session` whose main-row entry the tab is (`rename-session`).
    Session {
        gateway: PaneId,
        session: TmuxSessionId,
        /// The entry's tab when the person named it: its name is what the prompt starts with and
        /// what the answer replaces.
        entry_tab: Option<u64>,
        current: String,
    },
    /// A session's entry before tmux has said which session it is: nothing to rename yet.
    SessionUnnamed,
}

/// What a split of a pane means for tmux (decided from the controller's answer for that pane).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TmuxSplit {
    /// Not a tmux pane: split it here.
    NotTmux,
    /// Sent to tmux as `split-window`; its `%layout-change` makes the new pane.
    Routed,
    /// A tmux pane that cannot be split now (its tmux pane is moving to another window). A local
    /// split would be removed by the next sync, ending its shell.
    Refused,
}

/// Why a gateway's tmux state ended (its tmux tabs, if any, are gone). Every way a gateway leaves
/// `Root::tmux_gateways` names one, and `tmux_end_toast` decides, from it and the phase the
/// gateway was in, the one toast that says so (or none). Window shutdown detaches without a
/// reason: the window is going.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TmuxEnd {
    /// tmux left control mode (`%exit`, with tmux's reason if it gave one).
    Exited { reason: Option<String> },
    /// The control stream ended without an `%exit` the controller saw.
    ControlEnded,
    /// A fatal protocol error.
    Aborted { error: String },
    /// The gateway's session ended or was lost (SSH disconnect, shell exit, its process gone).
    GatewayLost,
    /// The user chose Detach (the gateway's "Detach tmux" button, or "Detach / Keep raw" on the
    /// question): tmux keeps the session on the server.
    Detached,
    /// The user closed the gateway's pane or tab (detached first).
    GatewayClosed,
    /// The window is closing: its gateways detach and nothing is said (the window is going).
    WindowClosing,
}

/// What a gateway's detach shows once its tmux windows are gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AfterDetach {
    /// The user's Detach: the gateway's own tab, where its status is.
    ShowGateway,
    /// The gateway's pane or tab is being closed: the tab that was shown stays (the teardown of
    /// the closing windows lands on its own when one of them was shown).
    KeepView,
}

/// How tmux control mode starts on the wire (`\x1bP1000p`): the adapter's first chunk of a new
/// control-mode session begins with it (Auto mode, or the held bytes released by an Attach).
const CONTROL_MODE_START: &[u8] = b"\x1bP1000p";

/// May control-mode bytes from a pane's adapter go to a gateway? Into one that exists, yes. With
/// none, only the start of a new control-mode session makes one: anything else is output tmux
/// sent before the adapter learned that the gateway ended (a Detach, a close), and must not bring
/// a gateway back.
pub(super) fn wire_reaches_gateway(has_gateway: bool, bytes: &[u8]) -> bool {
    has_gateway || bytes.starts_with(CONTROL_MODE_START)
}

/// The toast for a gateway whose tmux state ended in `phase` (`TmuxEnd`), or None when nothing
/// the user saw ended: with the question still open nothing was attached, so nothing is said
/// (the banner goes away by itself). While attaching (no tmux tab shown yet) the words say tmux
/// did not attach. A Detach the user chose gets a short note, because the tmux tabs vanish and
/// the session keeps running on the server. Text from tmux or the server is untrusted.
pub(super) fn tmux_end_toast(
    phase: TmuxGatewayPhase,
    end: &TmuxEnd,
    lost_input: usize,
) -> Option<(ToastLevel, String)> {
    let (level, mut text) = tmux_end_words(phase, end)?;
    if lost_input == 0 {
        return Some((level, text));
    }
    // Typed bytes still queued when tmux ended are part of what ended: said here, not in a
    // toast of their own.
    text.push_str(&format!(
        " {lost_input} byte{} of typed input never reached tmux.",
        if lost_input == 1 { "" } else { "s" }
    ));
    Some((ToastLevel::Warning, text))
}

/// The words of [`tmux_end_toast`] before anything is added to them.
fn tmux_end_words(phase: TmuxGatewayPhase, end: &TmuxEnd) -> Option<(ToastLevel, String)> {
    let info = |t: &str| Some((ToastLevel::Info, t.to_string()));
    if *end == TmuxEnd::WindowClosing {
        return None;
    }
    match phase {
        TmuxGatewayPhase::Asking => return None,
        TmuxGatewayPhase::Attaching => {
            return match end {
                TmuxEnd::Detached => info("tmux attach cancelled"),
                TmuxEnd::GatewayClosed => info("tmux attach cancelled: its tab closed"),
                TmuxEnd::GatewayLost => Some((
                    ToastLevel::Warning,
                    "tmux did not attach: its connection closed".to_string(),
                )),
                TmuxEnd::ControlEnded => info("tmux did not attach: control mode ended"),
                TmuxEnd::Aborted { error } => Some((
                    ToastLevel::Warning,
                    format!(
                        "tmux did not attach: control mode aborted: {}",
                        tab_title_text(error, "error")
                    ),
                )),
                TmuxEnd::Exited { .. } => info("tmux did not attach: tmux exited"),
                TmuxEnd::WindowClosing => None,
            };
        }
        TmuxGatewayPhase::Attached => {}
    }
    Some(match end {
        TmuxEnd::Exited { reason } => {
            let clean = reason
                .as_deref()
                .map(|r| tab_title_text(r, ""))
                .unwrap_or_default();
            if clean.is_empty() {
                (ToastLevel::Info, "tmux session ended".to_string())
            } else {
                (ToastLevel::Info, format!("tmux exited: {clean}"))
            }
        }
        TmuxEnd::ControlEnded => (ToastLevel::Info, "tmux session ended".to_string()),
        TmuxEnd::Aborted { error } => (
            ToastLevel::Warning,
            format!(
                "tmux control mode aborted: {}",
                tab_title_text(error, "error")
            ),
        ),
        TmuxEnd::GatewayLost => (
            ToastLevel::Warning,
            "tmux session ended: its connection closed".to_string(),
        ),
        TmuxEnd::Detached => (
            ToastLevel::Info,
            "tmux detached: the session keeps running on the server".to_string(),
        ),
        TmuxEnd::GatewayClosed => (
            ToastLevel::Info,
            "tmux detached: its gateway tab closed; the session keeps running on the server"
                .to_string(),
        ),
        TmuxEnd::WindowClosing => return None,
    })
}

/// Where a tmux pane runs, as one label (status bar and Fleet Diff): `tmux@<host> <window>`.
/// `host_label` is the gateway's own label and `window` the tmux window's name as the tab shows it.
pub(super) fn tmux_pane_label(host_label: &str, window: &str) -> String {
    let base = format!("tmux@{}", tmux_rows::host_of_label(host_label));
    if window.is_empty() {
        base
    } else {
        format!("{base} {window}")
    }
}

/// The status bar's protocol and destination for a tmux pane: the gateway's own protocol (SSH, or
/// Local for a tmux on this computer) and where and what the pane is.
pub(super) fn tmux_pane_status(
    gateway_protocol: &str,
    host_label: &str,
    window: &str,
) -> (String, String) {
    (
        gateway_protocol.to_string(),
        tmux_pane_label(host_label, window),
    )
}

/// The notice for output of tmux pane `pane` that came faster than it could be shown: `redrawn`
/// when the pane was drawn again from tmux (so nothing is missing), else some output is lost.
pub(super) fn output_overflow_text(
    pane: TmuxPaneId,
    window: Option<&str>,
    redrawn: bool,
) -> String {
    // The window's name, which the user sees on its tab, when there is one; else tmux's number.
    let what = match window {
        Some(w) => format!("tmux window \"{w}\""),
        None => format!("tmux pane {pane}"),
    };
    if redrawn {
        format!("{what} printed faster than it could be shown: it was drawn again from tmux")
    } else {
        format!(
            "{what} printed faster than it could be shown: some of its output is missing (it is not drawn again)"
        )
    }
}

/// The notice for tmux windows the user closed here whose close never reached tmux: `switched`
/// when the session was switched (tmux itself kept running), else tmux or its connection ended.
pub(super) fn unsent_closes_text(windows: usize, switched: bool) -> String {
    let (s, were, shows) = if windows == 1 {
        ("", "was", "It shows")
    } else {
        ("s", "were", "They show")
    };
    let why = if switched {
        "the tab switched to another tmux session before tmux could be asked"
    } else {
        "tmux ended before it could be asked"
    };
    format!(
        "{windows} tmux window{s} closed here {were} not closed on the server: {why}. {shows} \
         again when you attach that session."
    )
}

/// Whether selecting a tab that is the tmux window `target` must send `select-window`: only when
/// tmux's current window is known and another. Unknown (not yet listed) sends nothing.
pub(super) fn select_window_needed(active: Option<TmuxWindowId>, target: TmuxWindowId) -> bool {
    active.is_some_and(|a| a != target)
}

/// The mirrored panes (`(pane, observing now)`) whose Observe is not the gateway's.
pub(super) fn observe_to_change(gateway_observe: bool, mirrored: &[(PaneId, bool)]) -> Vec<PaneId> {
    mirrored
        .iter()
        .filter(|(_, now)| *now != gateway_observe)
        .map(|(id, _)| *id)
        .collect()
}

/// Why a broadcast of one tab ended by itself, worded for the tab it was started in: a tmux
/// window is a tab of the session's second row, and switching to another window is not
/// "switching tabs".
pub(super) fn broadcast_end_text(
    ended: crate::ui::broadcast::Ended,
    tmux_window: bool,
) -> &'static str {
    use crate::ui::broadcast::Ended;
    match ended {
        Ended::SwitchedTab if tmux_window => "Broadcast stopped: you left this tmux window.",
        other => other.message(),
    }
}

/// Format the gateway tab title (`"tmux@<host>"`, as `tmux_rows::session_title`) from an untrusted
/// or local host label.
pub(super) fn gateway_tab_title(host_label: &str) -> String {
    tmux_rows::session_title(&tab_title_text(host_label, "local"), None, false)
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
            mosh: self.is_mosh_pane(pane, cx),
            // The pane's own controller: it follows Settings live and is what the gate obeys.
            mode: control
                .as_ref()
                .map_or(crate::tmux_ui::mode(&self.settings), |c| c.mode()),
            starting: self.tmux_entry.is_starting(pane, std::time::Instant::now()),
            declined: self.tmux_entry.is_declined(
                pane,
                terminal
                    .as_ref()
                    .and_then(|t| t.read(cx).command_started_seq()),
            ),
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

    pub(super) fn is_mosh_pane(&self, pane: PaneId, cx: &gpui::App) -> bool {
        self.ws.pane(pane).is_some_and(
            |p| matches!(&p.view, Pane::Ssh(v) if v.read(cx).resilient_kind() == Some(crate::resilient::Kind::Mosh)),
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
            OpenTmuxPlan::Mosh => (ToastLevel::Info, NO_TMUX_IN_MOSH),
            OpenTmuxPlan::Unsupported => (
                ToastLevel::Info,
                "tmux sessions open in local and SSH terminal tabs.",
            ),
            OpenTmuxPlan::ModeOff => (
                ToastLevel::Warning,
                "tmux control mode is off. Turn it on in Settings > Terminal > Advanced.",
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
        self.tmux_virtual_tab(tab_id).is_some()
    }

    /// What renaming the tab `tab_id` renames on the tmux server, if anything: the tmux window
    /// the tab shows, or the session whose main-row entry it is. None for any other tab (it gets a
    /// tab name of its own).
    pub(super) fn tmux_rename_target(&self, tab_id: u64) -> Option<TmuxRename> {
        if let Some((gateway, window)) = self.tmux_virtual_tab(tab_id) {
            let current = self
                .tmux_gateways
                .get(&gateway)
                .and_then(|g| g.controller.window_name_for_tab(tab_id))
                .unwrap_or_default();
            return Some(TmuxRename::Window {
                gateway,
                tab_id,
                window,
                current,
            });
        }
        let gateway = self
            .tmux_sessions(&[])
            .into_iter()
            .find(|s| s.gateway_tab == tab_id)?
            .gateway_pane;
        let controller = &self.tmux_gateways.get(&gateway)?.controller;
        // A name the person gave the entry (before tmux attached, or since) is what it shows
        // first: the prompt starts with it, and a new answer replaces it. Without one, the
        // prompt starts with the session's name as tmux has it.
        let label = self
            .ws
            .tab_index_by_id(tab_id)
            .and_then(|i| self.ws.tabs[i].name.clone());
        Some(
            match (controller.session_id(), controller.session_raw_name()) {
                (Some(session), Some(raw)) => TmuxRename::Session {
                    gateway,
                    session,
                    entry_tab: label.is_some().then_some(tab_id),
                    current: label.unwrap_or(raw),
                },
                _ => TmuxRename::SessionUnnamed,
            },
        )
    }

    /// Ask for a new tmux name (a window's or the session's) and send it to tmux. The tab shows
    /// the new name when tmux reports it (`%window-renamed` / `%session-renamed`), the same way a
    /// rename typed on the tmux command line shows. An answer equal to the name the prompt started
    /// with sends nothing (a window rename would turn tmux's automatic naming off).
    pub(super) fn tmux_rename_prompt(
        &mut self,
        target: TmuxRename,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let spec = match target {
            TmuxRename::SessionUnnamed => {
                self.toast(
                    ToastLevel::Info,
                    "tmux has not named this session yet: try again in a moment.".into(),
                    cx,
                );
                return;
            }
            TmuxRename::Window {
                gateway,
                tab_id,
                window: tmux_window,
                current,
            } => app::PromptSpec {
                title: "Rename tmux window".into(),
                label:
                    "Window name in tmux (leave empty to name it after the program running in it)"
                        .into(),
                initial: current.clone(),
                allow_empty: true,
                shown: None,
                confirm_label: "Rename".into(),
                then: Rc::new(move |name, _window, cx| {
                    this.update(cx, |r, cx| {
                        if !current.is_empty() && name == current {
                            return;
                        }
                        let out = r
                            .tmux_gateways
                            .get_mut(&gateway)
                            .and_then(|g| g.controller.rename_window(tab_id, tmux_window, &name));
                        match out {
                            Some(out) => {
                                r.write_tmux_gateway(gateway, &out, cx);
                                r.show_tmux_notices(gateway, cx);
                            }
                            None => r.toast(
                                ToastLevel::Info,
                                "That tmux window is gone: nothing was renamed.".into(),
                                cx,
                            ),
                        }
                    })
                }),
            },
            TmuxRename::Session {
                gateway,
                session,
                entry_tab,
                current,
            } => app::PromptSpec {
                title: "Rename tmux session".into(),
                label: "Session name in tmux".into(),
                initial: current.clone(),
                allow_empty: false,
                shown: None,
                confirm_label: "Rename".into(),
                then: Rc::new(move |name, window, cx| {
                    this.update(cx, |r, cx| {
                        if name == current {
                            return;
                        }
                        let out = r
                            .tmux_gateways
                            .get_mut(&gateway)
                            .and_then(|g| g.controller.rename_session(session, &name));
                        match out {
                            Some(out) if out.is_empty() => r.toast(
                                ToastLevel::Info,
                                "A tmux session needs a name: nothing was renamed.".into(),
                                cx,
                            ),
                            Some(out) => {
                                r.write_tmux_gateway(gateway, &out, cx);
                                r.show_tmux_notices(gateway, cx);
                                // The name the person gave the entry follows the new one: it
                                // is not erased, and it is not left saying the old name. It is
                                // the person's own label and shows either way: a refusal by tmux
                                // arrives later as its own notice ("rename session failed").
                                if let Some(tab) = entry_tab {
                                    r.set_tab_name(tab, &name, window, cx);
                                }
                            }
                            None => r.toast(
                                ToastLevel::Info,
                                "That tmux session is no longer attached here: nothing was renamed."
                                    .into(),
                                cx,
                            ),
                        }
                    })
                }),
            },
        };
        self.open_dialog(DialogKind::Prompt(spec), window, cx);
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

    /// Make every pane mirrored from `gateway_id` observe like the gateway pane (Observe is the
    /// gateway's policy, copied to a mirrored pane when it is made, `apply_tmux_window_sync`).
    /// Run whenever the gateway's Observe changes, so panes that already exist follow it too.
    pub(super) fn reapply_tmux_observe(&mut self, gateway_id: PaneId, cx: &mut Context<Self>) {
        let Some(gateway_observe) = self.ws.pane(gateway_id).map(|ps| ps.view.is_observe(cx))
        else {
            return;
        };
        let mirrored: Vec<(PaneId, bool)> = self
            .ws
            .panes()
            .filter(|(id, _)| self.tmux_gateway_of_pane(*id) == Some(gateway_id))
            .map(|(id, ps)| (id, ps.view.is_observe(cx)))
            .collect();
        for id in observe_to_change(gateway_observe, &mirrored) {
            if let Some(ps) = self.ws.pane(id) {
                ps.view.set_observe(gateway_observe, cx);
            }
        }
    }

    /// The attached tmux sessions as the tab rows see them (`ui::tmux_rows`): each gateway tab with
    /// the windows that are tabs of this window, in tmux order (the windows' own index). `specs` are
    /// the tabs' specs (marks come from them; pass none where only the shape matters). A gateway
    /// whose tab already belongs to an earlier gateway is dropped (`pick_sessions`), and a tab that
    /// is itself a window of a session is not a session's entry.
    pub(super) fn tmux_sessions(&self, specs: &[TabSpec]) -> Vec<tmux_rows::Session> {
        self.tmux_sessions_leaving(specs, None)
    }

    /// [`Self::tmux_sessions`] while the tabs `leaving.1` of the gateway `leaving.0` are being
    /// closed: its controller has forgotten them already (tmux closed the window, the session
    /// switched, or a tab is rebuilt), but until they are out of the workspace they are still its
    /// windows to the rows, so the tab to show next is picked as if they were.
    fn tmux_sessions_leaving(
        &self,
        specs: &[TabSpec],
        leaving: Option<(PaneId, &[u64])>,
    ) -> Vec<tmux_rows::Session> {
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
            if self.is_tmux_tab(gateway.id) {
                continue;
            }
            let summary = gw.controller.gateway_summary();
            // Every tab this gateway shows as a window is one, listed or not (the summary only
            // gives the order and the tmux index): it must never show in the main row.
            let mut owned: Vec<u64> = gw.controller.tab_ids().collect();
            if let Some((g, tabs)) = leaving
                && g == gateway_id
            {
                owned.extend(
                    tabs.iter()
                        .filter(|t| !owned.contains(t))
                        .copied()
                        .collect::<Vec<_>>(),
                );
            }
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
                    title: tmux_rows::session_title(&gw.host_label, name, false),
                    color_index: gw.color_index,
                    windows,
                },
            ));
        }
        let mut sessions = tmux_rows::pick_sessions(candidates);
        // Sessions shown with the same title (`tmux@<host>`) also show their names.
        let label = |s: &tmux_rows::Session| {
            self.tmux_gateways
                .get(&s.gateway_pane)
                .map(|g| (g.host_label.as_str(), g.controller.session_name()))
        };
        let mut hosts: HashMap<String, usize> = HashMap::new();
        for s in &sessions {
            if let Some((host, _)) = label(s) {
                *hosts
                    .entry(tmux_rows::host_of_label(host).to_string())
                    .or_default() += 1;
            }
        }
        for s in &mut sessions {
            if let Some((host, name)) = label(s)
                && hosts
                    .get(tmux_rows::host_of_label(host))
                    .is_some_and(|&n| n > 1)
            {
                s.title = tmux_rows::session_title(host, name.as_deref(), true);
            }
        }
        sessions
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
        if self.tmux_gateways.is_empty() {
            0.0
        } else {
            tmux_rows::row_height(&self.tmux_rows())
        }
    }

    /// The one writer of `tmux_row_seen`: record the second row's height as of this frame or
    /// sizing, and give back the height it was seen with when that differs (`None` when it did
    /// not change). The render and `follow_tmux_row_height` both go through here.
    pub(super) fn note_tmux_row_height(&mut self, now: f32) -> Option<f32> {
        let seen = tmux_rows::row_height_change(self.tmux_row_seen, now)?;
        self.tmux_row_seen = now;
        Some(seen)
    }

    /// Make the last painted tiled area fit the second row's height as it is now. The area was
    /// painted under the height the row had then (`tmux_row_seen`); when the row came or went
    /// since (a session's first window shown, a plain tab shown after), sizing for that area is
    /// one row too tall or too short until the next paint measures again.
    pub(super) fn follow_tmux_row_height(&mut self) {
        let now = self.tmux_row_height();
        let Some(seen) = self.note_tmux_row_height(now) else {
            return;
        };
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
                    // A name the person gave the tab (Rename tab) comes first, with the
                    // session's title after it.
                    s.title =
                        tmux_rows::entry_title(self.ws.tabs[e.tab_index].name.as_deref(), &b.title);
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

    /// The overflow picker's list: exactly the main row's entries (the list the strip draws and
    /// the picker button counts; a session's windows are on its second row, not here), the active
    /// entry's place (a session's window counts as its session) and the number key each entry has.
    pub(super) fn picker_list(&self, cx: &gpui::App) -> (Vec<TabSpec>, usize, Vec<Option<u8>>) {
        let all = self.tab_specs(cx);
        let rows = self.tmux_rows_for(&all);
        let sessions = self.tmux_sessions(&all);
        let (specs, active, _) = self.main_row_specs(&all, &rows, &sessions);
        let n = specs.len();
        let numbers = (0..n).map(|p| crate::ui::tab_number::label(p, n)).collect();
        (specs, active, numbers)
    }

    /// Every tab for the palette, with the number key each main-row tab has: a tmux window is
    /// listed as "<session> \u{203a} <window>" with no number (the main row leaves it out, so no
    /// number key reaches it), and a session's gateway carries the session's title. The numbers
    /// are the main row's (`tmux_rows::numbers_by_tab_index`), not the workspace places.
    pub(super) fn picker_specs(&self, cx: &gpui::App) -> (Vec<TabSpec>, Vec<Option<u8>>) {
        let mut specs = self.tab_specs(cx);
        let rows = self.tmux_rows_for(&specs);
        let numbers = tmux_rows::numbers_by_tab_index(&rows, specs.len());
        for e in &rows.main {
            if let Some(b) = &e.session {
                specs[e.tab_index].title =
                    tmux_rows::entry_title(self.ws.tabs[e.tab_index].name.as_deref(), &b.title);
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
        let Some((gateway_id, tmux_win)) = self.tmux_virtual_tab(t.id) else {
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
        self.tmux_successor_leaving(closing, None)
    }

    /// [`Self::tmux_successor_after_close`] for tabs the gateway `leaving` has already forgotten
    /// (see [`Self::tmux_sessions_leaving`]).
    fn tmux_successor_leaving(&self, closing: &[u64], leaving: Option<PaneId>) -> Option<u64> {
        if self.tmux_gateways.is_empty() {
            return None;
        }
        let sessions = self.tmux_sessions_leaving(&[], leaving.map(|g| (g, closing)));
        let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
        let rows = tmux_rows::build_rows(&ids, self.ws.active, &sessions);
        if let Some(row) = &rows.second
            && !closing.contains(&row.gateway_tab)
        {
            return tmux_rows::successor_after_close(row, closing);
        }
        tmux_rows::main_successor(&rows, &ids, &sessions, &self.tmux_last_window, closing)
    }

    /// Whether the tab shown now belongs to the session of `gateway_id`: the tab of its gateway
    /// pane (its Overview) or a tab that is one of its windows.
    fn shown_tab_is_of_session(&self, gateway_id: PaneId) -> bool {
        let Some(shown) = self.ws.tabs.get(self.ws.active) else {
            return false;
        };
        self.ws.tab_index_of(gateway_id) == Some(self.ws.active)
            || self
                .tmux_virtual_tab(shown.id)
                .is_some_and(|(g, _)| g == gateway_id)
    }

    /// True if closing pane `pane_id` detaches tmux (an attaching or attached gateway) rather
    /// than ending a session: the tmux session keeps running on the server, so a close question
    /// must not say closing ends it.
    pub(super) fn tmux_detaches_on_close(&self, pane_id: PaneId) -> bool {
        self.tmux_gateways
            .get(&pane_id)
            .is_some_and(|g| g.phase != TmuxGatewayPhase::Asking)
    }

    /// True if `pane_id` is a virtual pane mirrored from a `tmux -CC` gateway.
    pub(super) fn is_tmux_pane(&self, pane_id: PaneId) -> bool {
        self.tmux_gateway_of_pane(pane_id).is_some()
    }

    /// The rule for every action that moves panes between tabs inside this window (detach, drag
    /// to a tab or a new tab, drop on a pane, dock a tab): refused when any pane named is a tmux
    /// pane or any tab named is a tmux tab ([`TabTmux::TmuxTab`], the same classification
    /// [`Self::tab_move_refusal`] uses). A tmux tab holds exactly its tmux window's panes; a pane
    /// moved out would stay mapped and every later sync of its window would fail. A tab leaving
    /// the window (tear off, transfer) is decided by [`Self::tab_move_refusal`] instead, which
    /// also refuses a tab hosting a gateway or its question; inside the window a gateway pane may
    /// move, since its tmux tabs stay where they are.
    ///
    /// [`TabTmux::TmuxTab`]: crate::tab_move::TabTmux::TmuxTab
    pub(super) fn tmux_refuses_move(&self, panes: &[PaneId], tabs: &[u64]) -> bool {
        panes.iter().any(|&p| self.is_tmux_pane(p))
            || tabs
                .iter()
                .any(|&t| self.tab_tmux(t) == crate::tab_move::TabTmux::TmuxTab)
    }

    /// The gateway pane and tmux window behind virtual tab `tab_id`. The tmux mirror has one
    /// owner, each gateway's [`TmuxController`]; `Root` keeps no copy and reads it through here.
    pub(super) fn tmux_virtual_tab(&self, tab_id: u64) -> Option<(PaneId, TmuxWindowId)> {
        self.tmux_gateways
            .iter()
            .find_map(|(&gw, st)| st.controller.window_for_tab(tab_id).map(|w| (gw, w)))
    }

    /// The gateway, tmux window and tmux pane behind virtual pane `pane_id`, while tmux still has
    /// that pane in its window.
    fn tmux_virtual_pane(&self, pane_id: PaneId) -> Option<TmuxVirtualPane> {
        self.tmux_gateways.iter().find_map(|(&gateway, st)| {
            match st.controller.local_pane(pane_id) {
                Some(LocalTmuxPane::Live { window, pane }) => Some(TmuxVirtualPane {
                    gateway,
                    window,
                    pane,
                }),
                _ => None,
            }
        })
    }

    /// Where the tmux pane `pane_id` (state `ps`) runs: its gateway's protocol, and the label
    /// `tmux@<host> <window>` (`tmux_pane_status`). None for a pane that is not a tmux pane.
    pub(super) fn tmux_pane_origin(
        &self,
        pane_id: PaneId,
        ps: &PaneState,
        cx: &gpui::App,
    ) -> Option<(String, String)> {
        let gateway = self.tmux_gateway_of_pane(pane_id)?;
        let host_label = &self.tmux_gateways.get(&gateway)?.host_label;
        let protocol = match &self.ws.pane(gateway)?.view {
            Pane::Ssh(_) => "SSH".to_string(),
            Pane::Stream(v) => v.read(cx).protocol_label().to_string(),
            _ => "Local".to_string(),
        };
        Some(tmux_pane_status(&protocol, host_label, &ps.title))
    }

    /// The gateway pane that virtual pane `pane_id` belongs to (also while its tmux pane is moving
    /// to another window).
    pub(super) fn tmux_gateway_of_pane(&self, pane_id: PaneId) -> Option<PaneId> {
        self.tmux_gateways
            .iter()
            .find(|(_, st)| st.controller.local_pane(pane_id).is_some())
            .map(|(&gw, _)| gw)
    }

    /// The user closed tmux tab `tab_id` here: its gateway kills the window's panes (now or when
    /// a slot frees) and shows no tab for it meanwhile; a refused kill shows it again.
    pub(super) fn tmux_close_tab_by_user(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some((gateway_id, _)) = self.tmux_virtual_tab(tab_id) else {
            return;
        };
        let out = self
            .tmux_gateways
            .get_mut(&gateway_id)
            .map(|gw| gw.controller.close_tab_by_user(tab_id))
            .unwrap_or_default();
        self.write_tmux_gateway(gateway_id, &out, cx);
    }

    /// The user closed tmux pane `pane_id` here: its gateway kills it (now or when a slot frees)
    /// and no report brings it back meanwhile; a refused kill shows it again.
    pub(super) fn tmux_close_pane_by_user(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        let Some(gateway_id) = self.tmux_gateway_of_pane(pane_id) else {
            return;
        };
        let out = self
            .tmux_gateways
            .get_mut(&gateway_id)
            .map(|gw| gw.controller.close_pane_by_user(pane_id))
            .unwrap_or_default();
        self.write_tmux_gateway(gateway_id, &out, cx);
    }

    /// `Root` could not place tmux tab `tab_id`: its gateway forgets the window's mirror, so the
    /// window gets a fresh tab when tmux next reports it.
    pub(super) fn forget_tmux_tab(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some((gateway_id, _)) = self.tmux_virtual_tab(tab_id) else {
            return;
        };
        let out = self
            .tmux_gateways
            .get_mut(&gateway_id)
            .map(|gw| gw.controller.forget_tab(tab_id))
            .unwrap_or_default();
        self.write_tmux_gateway(gateway_id, &out, cx);
    }

    /// If `tab_id` is a virtual tmux tab, return the tab id hosting its gateway pane so batch
    /// actions such as "Close Other Tabs" never tear down the gateway underneath the kept tab.
    pub(super) fn tmux_gateway_tab_id_for_virtual_tab(&self, tab_id: u64) -> Option<u64> {
        let (gateway_id, _) = self.tmux_virtual_tab(tab_id)?;
        let gw_idx = self.ws.tab_index_of(gateway_id)?;
        Some(self.ws.tabs[gw_idx].id)
    }

    /// Detach any tmux gateway pane(s) living inside `tab_id` (used before closing a tab that hosts
    /// a gateway; a tab that hosts one does not move to another window: `tab_move_refusal`).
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
            self.end_tmux_gateway(
                gw_id,
                TmuxEnd::GatewayClosed,
                AfterDetach::KeepView,
                window,
                cx,
            );
        }
    }

    /// Send `detach-client\n` to every active tmux gateway during window shutdown so remote tmux
    /// sessions detach cleanly instead of hanging on a broken client pipe. Each gateway ends here,
    /// for `TmuxEnd::WindowClosing` (no toast): a session that ends during the clean-up wait finds
    /// no gateway and says nothing either.
    pub(super) fn detach_all_tmux_gateways_for_shutdown(&mut self, cx: &mut Context<Self>) {
        let gw_ids: Vec<PaneId> = self.tmux_gateways.keys().copied().collect();
        for gw_id in gw_ids {
            let Some(mut gw) = self.tmux_gateways.remove(&gw_id) else {
                continue;
            };
            self.toast_tmux_end(gw.phase, &TmuxEnd::WindowClosing, 0, cx);
            let outbound = if gw.controller.is_active() {
                gw.controller.detach().0
            } else {
                Vec::new()
            };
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
            TmuxUiAction::UnsentCloses { windows, switched } => self.toast(
                ToastLevel::Warning,
                unsent_closes_text(*windows, *switched),
                cx,
            ),
            TmuxUiAction::OutputOverflow {
                pane,
                window,
                redrawn,
            } => self.toast(
                ToastLevel::Warning,
                output_overflow_text(*pane, window.as_deref(), *redrawn),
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
            (gw.color_index, gw.color_fixed) = tmux_rows::settle_color(
                &gw.host_label,
                &gw.connection,
                name.as_deref(),
                gateway_tab,
                current,
            );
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
        let connection = self
            .ws
            .pane(gateway_id)
            .map(|ps| {
                let endpoint = match &ps.view {
                    Pane::Ssh(v) => Some(v.read(cx).endpoint()),
                    _ => None,
                };
                tmux_rows::connection_identity(
                    endpoint.as_ref().map(|(h, p)| (h.as_str(), *p)),
                    ps.history_target
                        .as_ref()
                        .map(|(_, target, _)| target.as_str()),
                )
            })
            .unwrap_or_default();
        let gateway_tab = self
            .ws
            .tab_index_of(gateway_id)
            .map_or(0, |i| self.ws.tabs[i].id);
        let (color_index, color_fixed) =
            tmux_rows::settle_color(&host_label, &connection, None, gateway_tab, None);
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
                connection,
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
                let asked_for = self
                    .tmux_entry
                    .on_offer(gateway_id, std::time::Instant::now());
                self.ensure_tmux_gateway(gateway_id, TmuxGatewayPhase::Asking, cx);
                if asked_for {
                    // The person chose "Open tmux session as tabs": no second question.
                    self.attach_tmux_gateway(gateway_id, window, cx);
                }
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
                    if let Some(gw) = self.tmux_gateways.remove(&gateway_id) {
                        // Ended before any tmux tab showed: said only if Attach was chosen.
                        self.toast_tmux_end(gw.phase, &TmuxEnd::ControlEnded, 0, cx);
                    }
                    self.broadcast_reconcile(true, cx);
                    cx.notify();
                }
            }
            TmuxAdapterMsg::WireBytes(bytes) => {
                let has_gateway = self.tmux_gateways.contains_key(&gateway_id);
                if !wire_reaches_gateway(has_gateway, &bytes) {
                    return;
                }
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
                    let notices = gw.controller.take_notices();
                    let orig_label = gw.host_label.clone();
                    let phase = gw.phase;
                    let lost = gw.controller.take_lost_input();
                    self.tmux_gateways.remove(&gateway_id);
                    self.teardown_tmux_virtual_tabs(gateway_id, &torn, window, cx);
                    self.restore_gateway_label(gateway_id, &orig_label, window, cx);
                    self.broadcast_reconcile(true, cx);
                    self.toast_tmux_end(phase, &TmuxEnd::ControlEnded, lost, cx);
                    self.show_end_notices(&notices, &TmuxEnd::ControlEnded, cx);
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
        let seq = self
            .ws
            .pane(gateway_id)
            .and_then(|ps| ps.view.terminal(cx))
            .and_then(|t| t.read(cx).command_started_seq());
        self.tmux_entry.on_declined(gateway_id, seq);
        if let Some(gw) = self.tmux_gateways.remove(&gateway_id) {
            self.toast_tmux_end(gw.phase, &TmuxEnd::Detached, 0, cx);
        }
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
    /// without killing the remote tmux session. `why`: the user's Detach, or the gateway's pane or
    /// tab closing (`TmuxEnd`); said once (`tmux_end_toast`).
    pub(super) fn detach_tmux_gateway(
        &mut self,
        gateway_id: PaneId,
        why: TmuxEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_tmux_gateway(gateway_id, why, AfterDetach::ShowGateway, window, cx);
    }

    /// [`Self::detach_tmux_gateway`] with the choice of what is shown afterwards: only the user's
    /// Detach takes the view to the gateway's tab; closing the gateway's pane or tab keeps the
    /// tab that was shown ([`AfterDetach::KeepView`]).
    pub(super) fn end_tmux_gateway(
        &mut self,
        gateway_id: PaneId,
        why: TmuxEnd,
        after: AfterDetach,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut gw) = self.tmux_gateways.remove(&gateway_id) else {
            return;
        };
        if gw.phase == TmuxGatewayPhase::Asking {
            self.toast_tmux_end(gw.phase, &why, 0, cx);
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
        let lost = gw.controller.take_lost_input();
        self.toast_tmux_end(gw.phase, &why, lost, cx);
        // The gateway is already out of `tmux_gateways`: show the notices of its own controller.
        self.show_end_notices(&gw.controller.take_notices(), &why, cx);
        if !outbound.is_empty() {
            self.write_tmux_gateway(gateway_id, &outbound, cx);
        }
        if let Some(ps) = self.ws.pane(gateway_id)
            && let Some(tv) = ps.view.terminal(cx)
            && let Some(ctl) = tv.read(cx).tmux_control()
        {
            ctl.detach_complete();
        }
        self.teardown_tmux_virtual_tabs(gateway_id, &torn, window, cx);
        self.restore_gateway_label(gateway_id, &gw.host_label, window, cx);
        self.broadcast_reconcile(true, cx);
        if after == AfterDetach::ShowGateway
            && let Some(tab_idx) = self.ws.tab_index_of(gateway_id)
        {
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
        let notices = gw.controller.take_notices();
        let lost = gw.controller.take_lost_input();
        self.teardown_tmux_virtual_tabs(gateway_id, &torn, window, cx);
        self.restore_gateway_label(gateway_id, &gw.host_label, window, cx);
        self.toast_tmux_end(gw.phase, &TmuxEnd::GatewayLost, lost, cx);
        self.show_end_notices(&notices, &TmuxEnd::GatewayLost, cx);
    }

    /// At a tmux end the end toast (`tmux_end_toast`) is the one thing said about the session
    /// itself. The notices its controller still held are separate facts the end toast does not
    /// cover, about what the user did that never reached tmux: windows closed here whose kill was
    /// never sent (`UnsentCloses`), typed input that was dropped, a command that failed. Each is
    /// shown once, after the end toast, and only when there are some. Nothing is said when the
    /// window is closing.
    fn show_end_notices(
        &mut self,
        notices: &[TmuxUiAction],
        end: &TmuxEnd,
        cx: &mut Context<Self>,
    ) {
        if *end == TmuxEnd::WindowClosing {
            return;
        }
        for n in notices {
            self.show_tmux_notice(n, cx);
        }
    }

    /// Say that a gateway's tmux state ended, once (`tmux_end_toast`; nothing for an offer nobody
    /// answered).
    fn toast_tmux_end(
        &mut self,
        phase: TmuxGatewayPhase,
        end: &TmuxEnd,
        lost_input: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some((level, text)) = tmux_end_toast(phase, end, lost_input) {
            self.toast(level, text, cx);
        }
    }

    /// Why `tab_id` may not move to another window (`tab_move`): a tmux tab stays with its
    /// gateway, and a tab hosting a gateway stays until tmux is detached. No tab moves between two
    /// questions about password manager entries, when no dialog is open to prevent it.
    pub(crate) fn tab_move_refusal(&self, tab_id: u64) -> Option<crate::tab_move::Refused> {
        crate::tab_move::refusal(self.tab_tmux(tab_id)).or_else(|| {
            self.ext_asks_busy()
                .then_some(crate::tab_move::Refused::ConnectsWaiting)
        })
    }

    /// What tab `tab_id` is to tmux: the one classification both move rules use.
    pub(super) fn tab_tmux(&self, tab_id: u64) -> crate::tab_move::TabTmux {
        use crate::tab_move::TabTmux;
        let phases: Vec<TmuxGatewayPhase> = self
            .ws
            .tab_index_by_id(tab_id)
            .map(|i| {
                self.ws.tabs[i]
                    .all_panes()
                    .iter()
                    .filter_map(|p| self.tmux_gateways.get(p).map(|g| g.phase))
                    .collect()
            })
            .unwrap_or_default();
        if self.is_tmux_tab(tab_id) {
            TabTmux::TmuxTab
        } else if phases.iter().any(|p| *p != TmuxGatewayPhase::Asking) {
            // The tmux windows a move would close: each is a tmux tab of one of its gateways.
            let gateways: Vec<PaneId> = self
                .ws
                .tab_index_by_id(tab_id)
                .map(|i| self.ws.tabs[i].all_panes())
                .unwrap_or_default();
            let windows = gateways
                .iter()
                .filter_map(|gw| self.tmux_gateways.get(gw))
                .map(|g| g.controller.tab_count())
                .sum();
            TabTmux::Gateway {
                windows,
                attaching: phases.contains(&TmuxGatewayPhase::Attaching),
            }
        } else if !phases.is_empty() {
            TabTmux::Question
        } else {
            TabTmux::None
        }
    }

    /// Every tmux tab this window shows: its tab id, gateway pane and tmux window (all gateways,
    /// read from their controllers).
    #[cfg(all(test, not(windows)))]
    pub(super) fn tmux_window_tabs(&self) -> Vec<(u64, PaneId, TmuxWindowId)> {
        self.tmux_gateways
            .iter()
            .flat_map(|(&gw, st)| {
                st.controller
                    .tab_ids()
                    .filter_map(move |t| st.controller.window_for_tab(t).map(|w| (t, gw, w)))
            })
            .collect()
    }

    /// How many tmux tabs this window shows (all gateways).
    #[cfg(all(test, not(windows)))]
    pub(super) fn tmux_tab_count(&self) -> usize {
        self.tmux_gateways
            .values()
            .map(|g| g.controller.tab_count())
            .sum()
    }

    /// Before closing tab `tab_id` here: a tmux tab is closed by the user (its panes are killed in
    /// tmux, see [`Self::tmux_close_tab_by_user`]); a tab holding tmux gateway pane(s) detaches
    /// them cleanly (`detach-client`, the remote session lives on) and closes their tmux tabs.
    pub(super) fn prepare_close_tab_for_tmux(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tmux_close_tab_by_user(tab_id, cx);
        self.detach_tmux_gateways_in_tab(tab_id, window, cx);
    }

    /// Route `SplitPane` on a pane: a live tmux pane is split by tmux (`split-window`, whose
    /// `%layout-change` is the single source of truth); an orphaned one is refused; any other
    /// pane is split here.
    pub(super) fn tmux_split_pane(
        &mut self,
        pane_id: PaneId,
        axis: Axis,
        cx: &mut Context<Self>,
    ) -> TmuxSplit {
        let Some(gateway) = self.tmux_gateway_of_pane(pane_id) else {
            return TmuxSplit::NotTmux;
        };
        let Some(vp) = self.tmux_virtual_pane(pane_id) else {
            return TmuxSplit::Refused;
        };
        let tmux_axis = match axis {
            Axis::Horizontal => TmuxSplitAxis::Horizontal,
            Axis::Vertical => TmuxSplitAxis::Vertical,
        };
        let outbound = self
            .tmux_gateways
            .get_mut(&gateway)
            .map(|gw| gw.controller.split_window(vp.pane, tmux_axis))
            .unwrap_or_default();
        self.write_tmux_gateway(gateway, &outbound, cx);
        self.show_tmux_notices(gateway, cx);
        TmuxSplit::Routed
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
        let Some((gateway_id, tmux_win)) = self.tmux_virtual_tab(tab_id) else {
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

    /// Render the inline `Ask` confirmation banner or `Attached` gateway status view for `pane_id`,
    /// under the pane's header strip (`header_h` px; a pane in a split has one) and inside the pane:
    /// a card taller than the pane scrolls rather than drawing over the header and its neighbour.
    pub(super) fn render_tmux_gateway_overlay(
        &self,
        pane_id: PaneId,
        header_h: f32,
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
                        .top(px(header_h))
                        .left_0()
                        .right_0()
                        .px(px(12.0))
                        .py(px(8.0))
                        .bg(hsla(p.panel))
                        .border_b_1()
                        .border_color(hsla(p.accent))
                        .hbox_center()
                        .justify_between()
                        .gap(px(10.0))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .vbox()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(T_BODY))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(hsla(p.text))
                                        .child("tmux control mode detected"),
                                )
                                .child(
                                    div()
                                        .text_size(px(T_SMALL))
                                        .text_color(hsla(p.text_dim))
                                        .child("Attach native tabs and splits for this tmux session, or keep raw output."),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .hbox_center()
                                .gap(px(6.0))
                                .child(Btn::primary(("tmux-ask-attach", pane_id.raw()), "Attach native tabs", p).on(move |_e, window, cx| {
                                        t_attach.update(cx, |r, cx| {
                                            r.attach_tmux_gateway(pane_id, window, cx);
                                        });
                                    }))
                                .child(Btn::secondary(("tmux-ask-decline", pane_id.raw()), "Detach / Keep raw", p).on(move |_e, window, cx| {
                                        t_decline.update(cx, |r, cx| {
                                            r.decline_tmux_gateway(pane_id, window, cx);
                                        });
                                    })),
                        )
                        .into_any_element(),
                )
            }
            TmuxGatewayPhase::Attaching | TmuxGatewayPhase::Attached => {
                // The card is the connection's state, nothing else: the title comes from the
                // session list (what the main-row entry says), and the windows, with their
                // counts and the current one, are the second row's.
                let summary = gw.controller.gateway_summary();
                let sessions = self.tmux_sessions(&[]);
                let header =
                    tmux_rows::card_title(&sessions, pane_id, &gateway_tab_title(&gw.host_label));
                let health = tmux_rows::card_health(
                    gw.phase == TmuxGatewayPhase::Attaching || summary.windows.is_empty(),
                    summary.paused_panes,
                );
                let (t_new, t_detach) = (this.clone(), this.clone());

                let mut card = div()
                    .w(px(520.0))
                    .max_w_full()
                    .p(px(18.0))
                    .rounded(px(R_FLOAT))
                    .bg(hsla(p.raised))
                    .border_1()
                    .border_color(hsla(p.border))
                    .vbox()
                    .gap(px(12.0))
                    .child(
                        div().hbox_center().justify_between().gap(px(8.0)).child(
                            div()
                                .text_size(px(T_HEADING))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(hsla(p.text))
                                .child(header),
                        ),
                    )
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text_dim))
                            .child(health),
                    )
                    .child(
                        div()
                            .hbox_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                Btn::secondary(
                                    ("tmux-gw-new-win", pane_id.raw()),
                                    "New tmux window",
                                    p,
                                )
                                .on(move |_e, _window, cx| {
                                    t_new.update(cx, |r, cx| r.tmux_new_window(pane_id, cx));
                                }),
                            )
                            .child(
                                Btn::danger(("tmux-gw-detach", pane_id.raw()), "Detach tmux", p)
                                    .on(move |_e, window, cx| {
                                        t_detach.update(cx, |r, cx| {
                                            r.detach_tmux_gateway(
                                                pane_id,
                                                TmuxEnd::Detached,
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            ),
                    );

                card = card.on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                });

                let card = card.debug_selector(|| "tmux-gateway-card".into());
                Some(
                    div()
                        .id(("tmux-gateway-view", pane_id.raw()))
                        .debug_selector(|| "tmux-gateway-view".into())
                        .absolute()
                        .top(px(header_h))
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .bg(hsla(p.bg))
                        .overflow_y_scroll()
                        .child(div().min_h_full().p(px(24.0)).flex_center().child(card))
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
                        self.teardown_tmux_virtual_tabs(gateway_id, &torn_down, window, cx);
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
                } => {
                    self.apply_tmux_window_sync(
                        gateway_id,
                        tmux_win,
                        tab_id,
                        name,
                        layout,
                        active,
                        added_panes,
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
                        // The name lives in tmux: a tab name given before would hide it.
                        if self.ws.set_tab_name(tab_id, None) {
                            self.schedule_session_save(cx);
                        }
                    }
                    need_title_refresh = true;
                }
                TmuxUiAction::WindowClosed { tab_id, pane_ids } => {
                    let torn = vec![TmuxTeardownWindow {
                        window: TmuxWindowId(0),
                        tab_id,
                        pane_ids,
                    }];
                    self.teardown_tmux_virtual_tabs(gateway_id, &torn, window, cx);
                    need_title_refresh = true;
                }
                TmuxUiAction::ActiveWindowChanged => {
                    need_notify = true;
                }
                TmuxUiAction::SessionRenamed => {
                    // The row title, the picker and the Overview read the name when drawn. A
                    // name the person gave the entry stays: it shows with the session's title.
                    need_title_refresh = true;
                }
                TmuxUiAction::Exited { reason, torn_down } => {
                    let (orig_label, phase, lost) = self
                        .tmux_gateways
                        .remove(&gateway_id)
                        .map(|mut g| {
                            (
                                g.host_label.clone(),
                                g.phase,
                                g.controller.take_lost_input(),
                            )
                        })
                        .unwrap_or_else(|| ("local".into(), TmuxGatewayPhase::Attached, 0));
                    self.teardown_tmux_virtual_tabs(gateway_id, &torn_down, window, cx);
                    self.restore_gateway_label(gateway_id, &orig_label, window, cx);
                    self.broadcast_reconcile(true, cx);
                    self.toast_tmux_end(phase, &TmuxEnd::Exited { reason }, lost, cx);
                    need_title_refresh = true;
                }
                TmuxUiAction::Aborted { error, torn_down } => {
                    let (orig_label, phase, lost) = self
                        .tmux_gateways
                        .remove(&gateway_id)
                        .map(|mut g| {
                            (
                                g.host_label.clone(),
                                g.phase,
                                g.controller.take_lost_input(),
                            )
                        })
                        .unwrap_or_else(|| ("local".into(), TmuxGatewayPhase::Attached, 0));
                    self.teardown_tmux_virtual_tabs(gateway_id, &torn_down, window, cx);
                    self.restore_gateway_label(gateway_id, &orig_label, window, cx);
                    self.broadcast_reconcile(true, cx);
                    self.toast_tmux_end(phase, &TmuxEnd::Aborted { error }, lost, cx);
                    need_title_refresh = true;
                }
                TmuxUiAction::Outbound(bytes) => {
                    self.write_tmux_gateway(gateway_id, &bytes, cx);
                }
                notice @ (TmuxUiAction::InputDropped { .. }
                | TmuxUiAction::CommandFailed { .. }
                | TmuxUiAction::UnsentCloses { .. }
                | TmuxUiAction::OutputOverflow { .. }) => {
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
            let mut settings = self.term_settings(&virt_layers, cx);
            settings.log = None;
            let tid = self.theme_id_of(&virt_layers, None, false).to_string();
            let theme = self.renderer_theme(&tid, &settings);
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
            new_states.push((
                pid,
                PaneState {
                    view: pane,
                    title: clean_name.clone(),
                    osc: String::new(),
                    opened_from: OpenedFrom::new(gw_bookmark_id.clone()),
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
                    flight: Default::default(),
                },
            ));
        }

        let prev_active_pane = self.ws.active_pane_id();
        let was_active_tab = self
            .ws
            .tab_index_by_id(tab_id)
            .is_some_and(|i| i == self.ws.active);

        let shown_name = clean_name.clone();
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
                self.tmux_window_placed(gateway_id, tmux_win);
            } else {
                // No tab could be made: forget the window so its next sync starts afresh.
                self.forget_tmux_tab(tab_id, cx);
                self.toast_tmux_rebuild(&shown_name, cx);
            }
        } else if let Some(removed_states) = self.ws.sync_tab_layout(tab_id, layout, new_states) {
            self.tmux_window_placed(gateway_id, tmux_win);
            if !removed_states.is_empty() {
                self.cancel_pane_drag(window, cx);
            }
            let mut active_removed = false;
            for (rid, st) in removed_states {
                if prev_active_pane == Some(rid) {
                    active_removed = true;
                }
                let was_private = st.private;
                let bm = st.live_bookmark_id(cx).map(str::to_string);
                drop(st);
                crate::mcp_bridge::on_pane_closed(rid.raw(), bm.as_deref(), cx);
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
            // The tab and the mirror disagree (a leaf the workspace does not have here): close
            // the tab here and forget the window, so tmux's next report rebuilds it whole.
            self.forget_tmux_tab(tab_id, cx);
            let torn = [TmuxTeardownWindow {
                window: tmux_win,
                tab_id,
                pane_ids: Vec::new(),
            }];
            self.teardown_tmux_virtual_tabs(gateway_id, &torn, window, cx);
            self.toast_tmux_rebuild(&shown_name, cx);
        }

        self.broadcast_reconcile(false, cx);
        self.prune_marks();
        self.sync_prod_firewalls(cx);
        self.sync_pane_visibility(cx);
        self.apply_sizes(window, cx);

        if let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) {
            gw.controller.set_applying_inbound_layout(false);
        }
        // A new window shown now has tmux's size for it (80x24 for a `new-window`), not the
        // view's: the size asked for above was held back while the sync applied, and nothing
        // else asks again until the view changes. Ask now, once, for the size it is shown at.
        if was_new_tab
            && self
                .ws
                .tabs
                .get(self.ws.active)
                .is_some_and(|t| t.id == tab_id)
        {
            self.tmux_size_shown_tab(window, cx);
        }
    }

    /// `Root` placed tmux window `tmux_win`'s tab: a later failure to place it may list again.
    fn tmux_window_placed(&mut self, gateway_id: PaneId, tmux_win: TmuxWindowId) {
        if let Some(gw) = self.tmux_gateways.get_mut(&gateway_id) {
            gw.controller.window_placed(tmux_win);
        }
    }

    /// One toast for a tmux tab that could not be placed and is being rebuilt from tmux.
    fn toast_tmux_rebuild(&mut self, name: &str, cx: &mut Context<Self>) {
        self.toast(
            ToastLevel::Info,
            format!("Rebuilding the tab of tmux window \u{201c}{name}\u{201d} from tmux."),
            cx,
        );
    }

    /// Close virtual tmux tabs of the gateway `gateway_id` locally without sending `kill-pane` to
    /// tmux (its controller has forgotten them already).
    fn teardown_tmux_virtual_tabs(
        &mut self,
        gateway_id: PaneId,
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
        let shown_before = self.shown_tab();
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
                let gateway_tab = self
                    .ws
                    .tab_index_of(gateway_id)
                    .map(|i| self.ws.tabs[i].id)
                    .filter(|t| !closing.contains(t));
                if !self.tmux_gateways.contains_key(&gateway_id) {
                    gateway_tab.or_else(|| self.tmux_successor_after_close(&closing))
                } else {
                    self.tmux_successor_leaving(&closing, Some(gateway_id))
                        .or(gateway_tab)
                }
            });
        for w in windows {
            let Some(idx) = self.ws.tab_index_by_id(w.tab_id) else {
                continue;
            };
            let removed = self.ws.close_tab(idx);
            if removed.is_empty() {
                continue;
            }
            removed_any = true;
            let ids: Vec<(PaneId, bool, Option<String>)> = removed
                .iter()
                .map(|(id, st)| (*id, st.private, st.live_bookmark_id(cx).map(str::to_string)))
                .collect();
            drop(removed);
            for (id, was_private, bm) in &ids {
                if prev_active_pane == Some(*id) {
                    active_removed = true;
                }
                crate::mcp_bridge::on_pane_closed(id.raw(), bm.as_deref(), cx);
                crate::window_hub::fleet_pane_ended(Some(self.window_id), *id, *was_private, cx);
                self.pending.drop_pane(*id);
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
                self.select_from(shown_before, to, window, cx);
            } else {
                self.after_tab_removed(shown_before, 0, old_active, None, window, cx);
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
            mosh: false,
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
            mosh: true,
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
        assert!(
            t.on_offer(pane, t0),
            "the offer answers the person's own start"
        );
        assert!(!t.is_starting(pane, t0));
        assert!(
            !t.on_offer(pane, t0),
            "an offer with no start in flight (tmux typed by hand) still asks"
        );
        t.start(pane, t0);
        assert!(
            !t.on_offer(pane, t0 + START_WINDOW),
            "a start older than the window was not this offer's"
        );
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
        t.on_declined(pane, None);
        assert!(t.is_declined(pane, None));
        assert!(!t.is_starting(pane, t0), "a decline ends the wait");
        assert!(!t.is_declined(other, None), "per pane");
        // Time alone does not clear it: tmux keeps running raw in the pane.
        assert!(t.is_declined(pane, None));
        t.on_ended(pane);
        assert!(!t.is_declined(pane, None));
        t.on_declined(pane, None);
        t.forget(pane);
        assert!(!t.is_declined(pane, None));
        // A fresh offer means tmux was started again: the old decline is stale.
        t.on_declined(pane, None);
        t.on_offer(pane, t0);
        assert!(!t.is_declined(pane, None));
    }

    /// U5: "Keep raw" is remembered only until the pane runs another command (tmux was left).
    #[test]
    fn a_kept_raw_view_is_forgotten_when_the_next_command_starts() {
        let pane = PaneId::alloc();
        let mut t = TmuxEntryTracker::default();
        t.on_declined(pane, Some(4));
        assert!(t.is_declined(pane, Some(4)));
        assert!(
            !t.is_declined(pane, Some(5)),
            "a command ran: tmux is not running raw"
        );
        // Without prompt marks nothing says so: it stays until the control mode ends.
        t.on_declined(pane, None);
        assert!(t.is_declined(pane, None));
    }

    /// T9: typed input lost at an end is part of the end toast; T12 and the session switch have
    /// their own words.
    #[test]
    fn the_end_toast_and_the_unsent_closes_notice_say_what_was_lost_and_why() {
        let end = TmuxEnd::Exited { reason: None };
        let (_, base) = tmux_end_toast(TmuxGatewayPhase::Attached, &end, 0).expect("said");
        let (_, lost) = tmux_end_toast(TmuxGatewayPhase::Attached, &end, 17).expect("said");
        assert!(lost.starts_with(&base), "{lost}");
        assert!(
            lost.contains("17 bytes of typed input never reached tmux"),
            "{lost}"
        );
        let (_, one) = tmux_end_toast(TmuxGatewayPhase::Attached, &end, 1).expect("said");
        assert!(
            one.contains("1 byte of typed input never reached tmux"),
            "{one}"
        );
        let ended = unsent_closes_text(1, false);
        assert!(
            ended.contains("tmux ended before it could be asked"),
            "{ended}"
        );
        let switched = unsent_closes_text(2, true);
        assert!(!switched.contains("tmux ended"), "{switched}");
        assert!(switched.contains("switched"), "{switched}");
        assert!(switched.contains("2 tmux windows"), "{switched}");
    }

    /// U3, U7: a tmux pane says where it runs (the gateway's protocol and host), not just the
    /// tmux window's name.
    #[test]
    fn a_tmux_pane_is_labelled_with_its_gateways_host_and_protocol() {
        assert_eq!(tmux_pane_label("ops@web-01", "build"), "tmux@web-01 build");
        // Audit 5 F8: the overflow notice names the window the user sees, else the pane number.
        let tp = TmuxPaneId(7);
        let named = output_overflow_text(tp, Some("build"), false);
        assert!(
            named.starts_with("tmux window \"build\" printed faster"),
            "{named}"
        );
        assert!(named.contains("some of its output is missing"), "{named}");
        let plain = output_overflow_text(tp, None, true);
        assert!(
            plain.contains("tmux pane") && plain.contains("drawn again"),
            "{plain}"
        );
        assert_eq!(tmux_pane_label("web-01", ""), "tmux@web-01");
        assert_eq!(
            tmux_pane_status("SSH", "ops@web-01", "build"),
            ("SSH".to_string(), "tmux@web-01 build".to_string())
        );
        assert_eq!(
            tmux_pane_status("Local", "pwsh", "logs"),
            ("Local".to_string(), "tmux@pwsh logs".to_string())
        );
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
        assert_eq!(open_label, "tmux@prod-web");
        assert_eq!(saved_pane_label(&open_label, Some("prod-web")), "prod-web");
        assert_eq!(saved_pane_label("prod-web", None), "prod-web");
    }

    #[test]
    fn a_gateways_observe_reaches_the_mirrored_panes_that_exist_already() {
        let (a, b, c) = (PaneId::alloc(), PaneId::alloc(), PaneId::alloc());
        let mirrored = [(a, false), (b, true), (c, false)];
        assert_eq!(observe_to_change(true, &mirrored), vec![a, c]);
        assert_eq!(observe_to_change(false, &mirrored), vec![b]);
        assert!(observe_to_change(true, &[(a, true)]).is_empty());
        assert!(observe_to_change(true, &[]).is_empty());
    }

    #[test]
    fn leaving_a_tmux_window_does_not_say_tabs() {
        use crate::ui::broadcast::Ended;
        assert_eq!(
            broadcast_end_text(Ended::SwitchedTab, true),
            "Broadcast stopped: you left this tmux window."
        );
        assert_eq!(
            broadcast_end_text(Ended::SwitchedTab, false),
            Ended::SwitchedTab.message()
        );
        assert_eq!(
            broadcast_end_text(Ended::TooFew, true),
            Ended::TooFew.message()
        );
    }

    #[test]
    fn gateway_tab_title_sanitizes_untrusted_host_text() {
        assert_eq!(gateway_tab_title("prod-web-01"), "tmux@prod-web-01");
        assert_eq!(gateway_tab_title(""), "tmux@local");
        let hostile = gateway_tab_title("web\x1b]0;evil\x07\n\u{202e}host");
        assert!(hostile.starts_with("tmux@"));
        assert!(!hostile.contains('\x1b'));
        assert!(!hostile.contains('\n'));
        assert!(!hostile.contains('\u{202e}'));
    }

    #[test]
    fn only_a_control_mode_start_makes_a_gateway() {
        // Review of item 12: output tmux sent before the adapter saw a Detach made an Attached
        // gateway again.
        assert!(wire_reaches_gateway(true, b"%output %0 x\n"));
        assert!(!wire_reaches_gateway(false, b"%output %0 x\n"));
        assert!(!wire_reaches_gateway(false, b""));
        assert!(wire_reaches_gateway(false, b"\x1bP1000p%begin 1 1 0\n"));
    }

    #[test]
    fn every_end_of_a_tmux_session_says_why_once_for_its_phase() {
        // Review finding K6: tmux tabs vanished with no word when tmux exited without a reason,
        // the control stream ended, or the gateway's connection was lost. Review of item 12: a
        // Detach and a closed gateway said nothing, and a connection lost while attaching said a
        // session ended that never showed.
        let ends = [
            TmuxEnd::Exited { reason: None },
            TmuxEnd::Exited {
                reason: Some("detached".into()),
            },
            TmuxEnd::ControlEnded,
            TmuxEnd::Aborted {
                error: "bad frame".into(),
            },
            TmuxEnd::GatewayLost,
            TmuxEnd::Detached,
            TmuxEnd::GatewayClosed,
        ];
        // A closing window says nothing, in every phase.
        for phase in [
            TmuxGatewayPhase::Asking,
            TmuxGatewayPhase::Attaching,
            TmuxGatewayPhase::Attached,
        ] {
            assert_eq!(tmux_end_toast(phase, &TmuxEnd::WindowClosing, 0), None);
        }
        for end in &ends {
            let (_, text) = tmux_end_toast(TmuxGatewayPhase::Attached, end, 0).expect("said");
            assert!(text.starts_with("tmux "), "{end:?} -> {text:?}");
            let (_, text) = tmux_end_toast(TmuxGatewayPhase::Attaching, end, 0).expect("said");
            assert!(
                text.contains("did not attach") || text.contains("attach cancelled"),
                "{end:?} -> {text:?}"
            );
            // An unanswered question had nothing attached: nothing ended that the user saw.
            assert_eq!(tmux_end_toast(TmuxGatewayPhase::Asking, end, 0), None);
        }
        let (_, t) = tmux_end_toast(
            TmuxGatewayPhase::Attached,
            &TmuxEnd::Exited {
                reason: Some("server\x1b]0;x\x07 exited\n".into()),
            },
            0,
        )
        .expect("said");
        assert!(!t.contains('\x1b') && !t.contains('\n'), "{t:?}");
        assert!(matches!(
            tmux_end_toast(
                TmuxGatewayPhase::Attached,
                &TmuxEnd::Aborted { error: "e".into() },
                0
            ),
            Some((ToastLevel::Warning, _))
        ));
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

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use crate::notice_view::NoticeKind;
    use gpui::TestAppContext;
    use nekoterm_core::tmux_cc::tmux_layout_checksum;

    /// The tabs of the window that mirror a tmux window, with that window.
    fn tmux_tabs(r: &Root) -> Vec<(u64, TmuxWindowId)> {
        r.ws.tabs
            .iter()
            .filter_map(|t| r.tmux_virtual_tab(t.id).map(|(_, w)| (t.id, w)))
            .collect()
    }

    /// Attach a gateway (a Welcome notice pane stands in for it) and feed `wire` after the
    /// control-mode start; the attach-time commands stay in flight. Returns the gateway pane.
    fn attach(r: &mut Root, wire: &str, window: &mut Window, cx: &mut Context<Root>) -> PaneId {
        let gw = r
            .open_notice_tab(NoticeKind::Welcome, window, cx)
            .expect("gateway pane");
        let bytes = format!("\x1bP1000p{wire}").into_bytes();
        r.on_tmux_adapter_msg(gw, TmuxAdapterMsg::WireBytes(bytes.into()), window, cx);
        gw
    }

    fn feed(r: &mut Root, gw: PaneId, wire: &str, window: &mut Window, cx: &mut Context<Root>) {
        let msg = TmuxAdapterMsg::WireBytes(wire.as_bytes().to_vec().into());
        r.on_tmux_adapter_msg(gw, msg, window, cx);
    }

    fn lay(body: &str) -> String {
        format!("{:04x},{body}", tmux_layout_checksum(body))
    }

    fn change(window: u32, body: &str) -> String {
        let l = lay(body);
        format!("%layout-change @{window} {l} {l} *\n")
    }

    const TWO: &str = "160x24,0,0{80x24,0,0,1,79x24,81,0,2}";

    /// K5 / review item 2: the user closes a tmux tab while `kill-pane` cannot be queued. The tab
    /// goes, the kill is owed, and a later `%layout-change` for the window does not bring it back.
    #[gpui::test]
    fn a_tmux_tab_closed_while_the_queue_is_full_stays_closed(cx: &mut TestAppContext) {
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let gw = attach(r, &change(1, "80x24,0,0,1"), window, cx);
                let (old_tab, _) = tmux_tabs(r)[0];
                let gw_state = r.tmux_gateways.get_mut(&gw).expect("gateway");
                for _ in 0..nekoterm_core::tmux_cc::MAX_INFLIGHT_COMMANDS {
                    let _ = gw_state
                        .controller
                        .split_window(TmuxPaneId(1), TmuxSplitAxis::Horizontal);
                }
                let _ = gw_state.controller.take_notices();
                let idx = r.ws.tab_index_by_id(old_tab).expect("tab index");
                r.close_tab(idx, window, cx);
                assert!(r.ws.tab_index_by_id(old_tab).is_none(), "closed here");

                feed(r, gw, &change(1, "80x24,0,0,1"), window, cx);
                assert!(tmux_tabs(r).is_empty(), "the closed tab must stay closed");
            });
        });
        cx.run_until_parked();
    }

    /// Review item 2: tmux refuses the kill of a closed tab: the window shows again.
    #[gpui::test]
    fn a_refused_kill_shows_the_closed_tmux_tab_again(cx: &mut TestAppContext) {
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let gw = attach(r, &change(1, "80x24,0,0,1"), window, cx);
                let (old_tab, _) = tmux_tabs(r)[0];
                let idx = r.ws.tab_index_by_id(old_tab).expect("tab index");
                r.close_tab(idx, window, cx);
                feed(r, gw, &change(1, "80x24,0,0,1"), window, cx);
                assert!(tmux_tabs(r).is_empty());
                // In flight: refresh-client, list-windows, the window-order subscription,
                // kill-pane (answered in that order).
                feed(
                    r,
                    gw,
                    "%begin 1 1 1\n%end 1 1 1\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n%end 3 3 1\n",
                    window,
                    cx,
                );
                feed(r, gw, "%begin 4 4 1\nno\n%error 4 4 1\n", window, cx);
                let tabs = tmux_tabs(r);
                assert_eq!(tabs.len(), 1, "window @1 shows again");
                assert_ne!(tabs[0].0, old_tab);
                let idx = r.ws.tab_index_by_id(tabs[0].0).expect("tab");
                let panes = r.ws.tabs[idx].all_panes();
                assert_eq!(panes.len(), 1);
                assert!(r.ws.pane(panes[0]).is_some());
            });
        });
        cx.run_until_parked();
    }

    /// Review item 1: "Detach pane" on a tmux pane is refused; the tab keeps syncing.
    #[gpui::test]
    fn detach_pane_refuses_a_tmux_pane(cx: &mut TestAppContext) {
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let gw = attach(r, &change(1, TWO), window, cx);
                let (tab, _) = tmux_tabs(r)[0];
                let idx = r.ws.tab_index_by_id(tab).expect("tab");
                r.select(idx, window, cx);
                let b = r.ws.tabs[idx].all_panes()[1];
                r.ws.activate_pane(b);
                let tabs_before = r.ws.tabs.len();
                r.run_action(Action::DetachPane, window, cx);
                assert_eq!(r.ws.tabs.len(), tabs_before, "no new tab");
                assert_eq!(r.ws.tab_index_of(b), r.ws.tab_index_by_id(tab));

                // The window still syncs: tmux splits %2, and the tab gets the new pane.
                let three = "240x24,0,0{80x24,0,0,1,79x24,81,0,2,79x24,161,0,3}";
                feed(r, gw, &change(1, three), window, cx);
                let idx = r.ws.tab_index_by_id(tab).expect("tab");
                assert_eq!(r.ws.tabs[idx].all_panes().len(), 3);
            });
        });
        cx.run_until_parked();
    }

    /// Review item 1: closing a tmux pane forgets the pane in both `close_pane` branches: a pane
    /// of a tab that stays, and the last pane of a tab (the window is closed too).
    #[gpui::test]
    fn close_pane_closes_the_tmux_pane_and_its_last_tab(cx: &mut TestAppContext) {
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let gw = attach(r, &change(1, TWO), window, cx);
                let (tab, _) = tmux_tabs(r)[0];
                let idx = r.ws.tab_index_by_id(tab).expect("tab");
                let panes = r.ws.tabs[idx].all_panes();
                let (a, b) = (panes[0], panes[1]);

                // Branch 1: the tab stays.
                r.close_pane(b, window, cx);
                assert!(!r.is_tmux_pane(b));
                feed(r, gw, &change(1, TWO), window, cx);
                let idx = r.ws.tab_index_by_id(tab).expect("tab stays");
                assert_eq!(
                    r.ws.tabs[idx].all_panes(),
                    vec![a],
                    "the closed pane must not come back while its kill is pending"
                );

                // Branch 2: the last pane takes the tab, and the window is closed too.
                r.close_pane(a, window, cx);
                assert!(r.ws.tab_index_by_id(tab).is_none());
                assert!(
                    r.tmux_gateways[&gw]
                        .controller
                        .window_for_tab(tab)
                        .is_none()
                );
                feed(r, gw, &change(1, TWO), window, cx);
                assert!(
                    tmux_tabs(r).is_empty(),
                    "the closed window must not come back"
                );
            });
        });
        cx.run_until_parked();
    }

    /// Review item 4: a pane whose tmux pane moved to another window (orphaned until its old
    /// window syncs) is not split locally.
    #[gpui::test]
    fn split_of_an_orphaned_tmux_pane_is_refused(cx: &mut TestAppContext) {
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        let (tab1, b) = cx.update(|window, app| {
            root.update(app, |r, cx| {
                let wire = format!("{}{}", change(1, TWO), change(2, "80x24,0,0,3"));
                let gw = attach(r, &wire, window, cx);
                let tab1 = tmux_tabs(r)
                    .into_iter()
                    .find(|(_, w)| *w == TmuxWindowId(1))
                    .expect("@1")
                    .0;
                let idx = r.ws.tab_index_by_id(tab1).expect("tab");
                let b = r.ws.tabs[idx].all_panes()[1];
                // %2 moves to @2; @1's own report has not come yet.
                feed(
                    r,
                    gw,
                    &change(2, "160x24,0,0{80x24,0,0,3,79x24,81,0,2}"),
                    window,
                    cx,
                );
                assert!(r.is_tmux_pane(b), "still the gateway's (orphaned)");
                let idx = r.ws.tab_index_by_id(tab1).expect("tab");
                r.select(idx, window, cx);
                r.ws.activate_pane(b);
                assert_eq!(
                    r.tmux_split_pane(b, Axis::Horizontal, cx),
                    TmuxSplit::Refused,
                    "a split of an orphaned tmux pane must be refused, not made here"
                );
                r.split_active(SplitDirection::Right, SplitMode::Local, window, cx);
                (tab1, b)
            })
        });
        // A local split opens its shell asynchronously: let it finish before counting.
        cx.run_until_parked();
        cx.update(|_, app| {
            let r = root.read(app);
            let idx = r.ws.tab_index_by_id(tab1).expect("tab");
            // (The orphan itself may be gone by now: its session ended when tmux moved it.)
            let panes = r.ws.tabs[idx].all_panes();
            let local: Vec<PaneId> = panes.into_iter().filter(|p| !r.is_tmux_pane(*p)).collect();
            assert!(
                local.iter().all(|&p| p == b),
                "no local split in a tmux tab: {local:?}"
            );
        });
    }

    /// Finding 6: `apply_tmux_window_sync` could not make the tab (the workspace lost it): the
    /// window is forgotten and the next report rebuilds it.
    #[gpui::test]
    fn a_tab_that_cannot_be_made_is_rebuilt_on_the_next_report(cx: &mut TestAppContext) {
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let gw = attach(r, &change(1, "80x24,0,0,1"), window, cx);
                let (tab, _) = tmux_tabs(r)[0];
                // Out of step on purpose: the workspace drops the tab behind the mirror's back.
                let idx = r.ws.tab_index_by_id(tab).expect("tab");
                drop(r.ws.close_tab(idx));
                feed(r, gw, &change(1, "80x24,0,0,1"), window, cx);
                assert!(r.ws.tab_index_by_id(tab).is_none());
                assert!(
                    r.tmux_gateways[&gw]
                        .controller
                        .window_for_tab(tab)
                        .is_none()
                );
                feed(r, gw, &change(1, "80x24,0,0,1"), window, cx);
                let tabs = tmux_tabs(r);
                assert_eq!(tabs.len(), 1, "window @1 is rebuilt");
                assert_ne!(tabs[0].0, tab);
            });
        });
        cx.run_until_parked();
    }

    /// Finding 6: the tab exists but its layout cannot be synced (a leaf the workspace lost): the
    /// tab is closed here and the window rebuilt whole on the next report.
    #[gpui::test]
    fn a_tab_whose_layout_cannot_be_synced_is_rebuilt_whole(cx: &mut TestAppContext) {
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let gw = attach(r, &change(1, TWO), window, cx);
                let (tab, _) = tmux_tabs(r)[0];
                let idx = r.ws.tab_index_by_id(tab).expect("tab");
                let b = r.ws.tabs[idx].all_panes()[1];
                // Out of step on purpose: the workspace drops %2's pane behind the mirror's back.
                drop(r.ws.close_pane(b));
                let three = "240x24,0,0{80x24,0,0,1,79x24,81,0,2,79x24,161,0,3}";
                feed(r, gw, &change(1, three), window, cx);
                assert!(tmux_tabs(r).is_empty(), "the out-of-step tab is closed");
                assert!(!r.is_tmux_pane(b));
                feed(r, gw, &change(1, three), window, cx);
                let tabs = tmux_tabs(r);
                assert_eq!(tabs.len(), 1, "window @1 is rebuilt");
                let idx = r.ws.tab_index_by_id(tabs[0].0).expect("tab");
                let panes = r.ws.tabs[idx].all_panes();
                assert_eq!(panes.len(), 3);
                assert!(panes.iter().all(|p| r.ws.pane(*p).is_some()));
            });
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn virtual_tmux_pane_and_tab_close_invalidate_mcp_pane_grants(cx: &mut TestAppContext) {
        use crate::mcp_bridge::{GrantScope, SessionGrantKey};
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        let (gw, pane_b, pane_c) = cx.update(|window, app| {
            crate::window_hub::ensure_runtime(app);
            root.update(app, |r, cx| {
                let wire = format!("{}{}", change(1, TWO), change(2, "80x24,0,0,3"));
                let gw = attach(r, &wire, window, cx);
                let tabs = tmux_tabs(r);
                let tab1 = tabs
                    .iter()
                    .find(|(_, w)| *w == TmuxWindowId(1))
                    .expect("@1")
                    .0;
                let tab2 = tabs
                    .iter()
                    .find(|(_, w)| *w == TmuxWindowId(2))
                    .expect("@2")
                    .0;
                let pane_b = r.ws.tabs[r.ws.tab_index_by_id(tab1).expect("tab1")].all_panes()[1];
                let pane_c = r.ws.tabs[r.ws.tab_index_by_id(tab2).expect("tab2")].all_panes()[0];
                (gw, pane_b, pane_c)
            })
        });

        cx.update(|_, app| {
            crate::mcp_bridge::grant_for_test(
                SessionGrantKey::pane(GrantScope::SendToPane, pane_b.raw()),
                "tmux pane b",
                app,
            );
            crate::mcp_bridge::grant_for_test(
                SessionGrantKey::pane(GrantScope::SendToPane, pane_c.raw()),
                "tmux pane c",
                app,
            );
            assert!(crate::mcp_bridge::has_grant_for_test(
                GrantScope::SendToPane,
                Some(pane_b.raw()),
                None,
                app,
            ));
            assert!(crate::mcp_bridge::has_grant_for_test(
                GrantScope::SendToPane,
                Some(pane_c.raw()),
                None,
                app,
            ));
        });

        // Remove %2 from @1 via layout sync -> pane_b grant must be invalidated, pane_c stays.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                feed(r, gw, &change(1, "80x24,0,0,1"), window, cx);
            });
            assert!(
                !crate::mcp_bridge::has_grant_for_test(
                    GrantScope::SendToPane,
                    Some(pane_b.raw()),
                    None,
                    app,
                ),
                "apply_tmux_window_sync must invalidate MCP grants on removed virtual panes"
            );
            assert!(crate::mcp_bridge::has_grant_for_test(
                GrantScope::SendToPane,
                Some(pane_c.raw()),
                None,
                app,
            ));
        });

        // Close @2 via %window-close -> teardown_tmux_virtual_tabs must invalidate pane_c grant.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                feed(r, gw, "%window-close @2\n", window, cx);
            });
            assert!(
                !crate::mcp_bridge::has_grant_for_test(
                    GrantScope::SendToPane,
                    Some(pane_c.raw()),
                    None,
                    app,
                ),
                "teardown_tmux_virtual_tabs must invalidate MCP grants on closed virtual tabs"
            );
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn two_tmux_gateways_cannot_merge_and_gateway_moves_rekey_last_window(cx: &mut TestAppContext) {
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let gw1 = attach(r, &change(1, "80x24,0,0,1"), window, cx);
                let gw2 = attach(r, &change(2, "80x24,0,0,2"), window, cx);
                let plain = r
                    .open_notice_tab(NoticeKind::Welcome, window, cx)
                    .expect("plain pane");
                let tab1 = r.ws.tabs[r.ws.tab_index_of(gw1).expect("gw1 tab")].id;
                let tab2 = r.ws.tabs[r.ws.tab_index_of(gw2).expect("gw2 tab")].id;
                let plain_tab = r.ws.tabs[r.ws.tab_index_of(plain).expect("plain tab")].id;

                // Merging two tabs that each hold a tmux gateway must be refused everywhere.
                assert_eq!(
                    r.dock_refusal_of(tab1, gw2),
                    Some(crate::tab_move::SplitRefusal::TmuxWindow)
                );
                assert_eq!(
                    r.split_target_refusal(tab1, tab2),
                    Some(crate::tab_move::SplitRefusal::TmuxWindow)
                );
                let (_, cands) = r.split_choices(tab1);
                let tab2_cand = cands.iter().find(|c| c.id == tab2).expect("tab2 candidate");
                assert_eq!(
                    tab2_cand.refusal,
                    Some(crate::tab_move::SplitRefusal::TmuxWindow)
                );
                assert!(!r.dock_tab_onto(tab1, gw2, crate::ui::tiles::Dir::Right, window, cx));
                r.drop_pane_on_tab(gw1, tab2, window, cx);
                assert_eq!(
                    r.ws.tabs[r.ws.tab_index_of(gw1).expect("gw1 still present")].id,
                    tab1,
                    "drop_pane_on_tab must refuse merging a second tmux gateway into tab2"
                );

                // Moving gw1 into a non-gateway tab, onto a new tab, and via detach_active_pane
                // must rekey tmux_last_window along with it (clearing the old tab key even when
                // the old tab remains in the workspace with another pane).
                let plain2 = r
                    .open_notice_tab(NoticeKind::Welcome, window, cx)
                    .expect("plain2 pane");
                let plain2_tab = r.ws.tabs[r.ws.tab_index_of(plain2).expect("plain2 tab")].id;
                let remembered_win = tmux_tabs(r)
                    .into_iter()
                    .find(|(_, w)| *w == TmuxWindowId(1))
                    .expect("@1")
                    .0;
                r.tmux_last_window.insert(tab1, remembered_win);

                r.drop_pane_on_tab(gw1, plain_tab, window, cx);
                assert!(
                    r.tmux_last_window.contains_key(&plain_tab),
                    "drop_pane_on_tab must rekey tmux_last_window onto destination tab"
                );
                assert!(!r.tmux_last_window.contains_key(&tab1));

                // Move gw1 out of multi-pane plain_tab into plain2_tab: plain_tab still exists,
                // so only rekey_last removes plain_tab from tmux_last_window.
                r.drop_pane_on_tab(gw1, plain2_tab, window, cx);
                assert!(
                    r.tmux_last_window.contains_key(&plain2_tab),
                    "drop_pane_on_tab from multi-pane tab must rekey tmux_last_window"
                );
                assert!(
                    !r.tmux_last_window.contains_key(&plain_tab),
                    "drop_pane_on_tab must remove stale key from surviving source tab"
                );

                r.drop_pane_on_new_tab(gw1, window, cx);
                let new_tab = r.ws.tabs[r.ws.tab_index_of(gw1).expect("gw1 in new tab")].id;
                assert_ne!(new_tab, plain2_tab);
                assert!(
                    r.tmux_last_window.contains_key(&new_tab),
                    "drop_pane_on_new_tab must rekey tmux_last_window"
                );
                assert!(
                    !r.tmux_last_window.contains_key(&plain2_tab),
                    "drop_pane_on_new_tab must remove stale key from surviving source tab"
                );

                // Put gw1 back into plain_tab, activate it, then detach_active_pane.
                r.drop_pane_on_tab(gw1, plain_tab, window, cx);
                let plain_idx = r.ws.tab_index_by_id(plain_tab).expect("plain idx");
                r.select(plain_idx, window, cx);
                r.ws.activate_pane(gw1);
                r.detach_active_pane(window, cx);
                let detached_tab = r.ws.tabs[r.ws.tab_index_of(gw1).expect("gw1 detached")].id;
                assert_ne!(detached_tab, plain_tab);
                assert!(
                    r.tmux_last_window.contains_key(&detached_tab),
                    "detach_active_pane must rekey tmux_last_window"
                );
                assert!(
                    !r.tmux_last_window.contains_key(&plain_tab),
                    "detach_active_pane must remove stale key from surviving source tab"
                );
            });
        });
        cx.run_until_parked();
    }
}
