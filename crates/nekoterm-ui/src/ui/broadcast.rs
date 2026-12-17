//! Broadcast typing: what you type in the active pane also goes to other panes.
//!
//! One value, [`Broadcast`], for the whole app, held with the window that started it by [`Owner`]
//! (the window hub keeps the owner; windows and panes keep no copy); pure
//! functions decide who receives a keystroke ([`targets`]), what happens to a receiver when the
//! typing is a secret ([`plan_delivery`]) and what the bar says ([`summary`], [`bar_text`]).
//!
//! Rules this module enforces (and tests):
//! * The set is a list of pane ids taken ONCE, when broadcast starts: scope `Tab` takes the
//!   eligible panes of the shown tab, scope `All` the eligible panes of the window. It is never
//!   taken again, by anything. A pane created later is not in it (starting broadcast again takes
//!   it). Pane ids are never reused, so a stale id can never name another pane.
//! * Scope `Tab` belongs to the tab it was started in: showing another tab ENDS it.
//! * A member that stops being eligible (a prompt of the app appears, the link is down, the
//!   session is reconnecting or ended) LEAVES the set for good ([`Broadcast::reconcile`]): it does
//!   not rejoin when it comes back, so half a command typed meanwhile plus Enter never lands in a
//!   pane that returned. Starting broadcast again includes it. A pane that left is listed in
//!   [`Broadcast::left`] (the chip "Left the broadcast") until broadcast ends.
//! * Broadcast is on only while the set has two or more panes; below that it ends, and so does it
//!   when the pane being typed in closes. Whenever it ends by itself the root says why
//!   ([`Ended::message`]).
//! * A secret (typed where the source pane's gate says the input is hidden: a no-echo password) goes
//!   only to receivers whose OWN gate says hidden at that moment; every other receiver drops it
//!   and leaves ([`plan_delivery`]).
//! * A key typed while the active pane is not a member goes to that pane alone.
//! * There is ONE broadcast in the whole app, held by [`Owner`] (the window hub keeps it): a value
//!   plus the window that started it. Starting one anywhere replaces the running one, and the
//!   window whose broadcast it was is told why ([`Stopped`]). Windows keep no copy and a pane's
//!   flag is derived from the owner by one function (`Root::derive_broadcast_flags`).

use super::panes::{PaneId, Workspace};

/// How far broadcast reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scope {
    /// The panes of the tab it was started in.
    Tab,
    /// Every terminal pane of the window, in every tab.
    All,
}

/// What [`Broadcast::toggle`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggled {
    Started(Scope),
    Stopped,
    /// Fewer than two panes at their terminal in that scope: nothing started.
    NeedsTwoPanes,
}

/// Why broadcast ended by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// Fewer than two panes are left in the set.
    TooFew,
    /// Scope `Tab` and another tab is shown.
    SwitchedTab,
    /// The pane being typed in closed.
    ActivePaneClosed,
    /// Another window started its own broadcast; there is only ever one.
    StartedElsewhere,
    /// The window being asked replaced a broadcast that had no window of its own left.
    ReplacedHere,
    /// Scope `Tab` and its tab moved to another window.
    TabMoved,
    /// Scope `Tab` and the window it was started in closed.
    WindowClosed,
}

impl Ended {
    pub fn message(self) -> &'static str {
        match self {
            Ended::TooFew => "Broadcast stopped: fewer than two panes are left in it.",
            Ended::SwitchedTab => "Broadcast stopped: you switched tabs.",
            Ended::ActivePaneClosed => "Broadcast stopped: the pane you were typing in closed.",
            Ended::StartedElsewhere => {
                "Broadcast stopped: another window started broadcast typing."
            }
            Ended::ReplacedHere => {
                "Broadcast stopped: the broadcast you just started replaced the one running."
            }
            Ended::TabMoved => "Broadcast stopped: the broadcast tab moved to another window.",
            Ended::WindowClosed => "Broadcast stopped: the window it was started in closed.",
        }
    }
}

/// The active scope of a running broadcast: either one specific tab (by id) or every tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveScope {
    Tab(u64),
    All,
}

impl ActiveScope {
    fn kind(self) -> Scope {
        match self {
            ActiveScope::Tab(_) => Scope::Tab,
            ActiveScope::All => Scope::All,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum BroadcastState {
    #[default]
    Off,
    On {
        scope: ActiveScope,
        /// The members, in the order they were given. Always at least two.
        set: Vec<PaneId>,
        /// Members that stopped being eligible (alive, not receiving, not coming back).
        left: Vec<PaneId>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Broadcast(BroadcastState);

impl Broadcast {
    pub fn is_on(&self) -> bool {
        matches!(self.0, BroadcastState::On { .. })
    }

    pub fn scope(&self) -> Option<Scope> {
        match &self.0 {
            BroadcastState::Off => None,
            BroadcastState::On { scope, .. } => Some(scope.kind()),
        }
    }

    /// When `Scope::Tab` is active, returns that tab's id.
    pub fn active_scope_tab(&self) -> Option<u64> {
        match &self.0 {
            BroadcastState::On {
                scope: ActiveScope::Tab(id),
                ..
            } => Some(*id),
            _ => None,
        }
    }

    /// Does this broadcast involve any pane in `window_panes` (either as an active member or one
    /// that left)? Used so every window with participating panes shows the bar.
    pub fn participates(&self, window_panes: &[PaneId]) -> bool {
        match &self.0 {
            BroadcastState::Off => false,
            BroadcastState::On { set, left, .. } => {
                set.iter().any(|p| window_panes.contains(p))
                    || left.iter().any(|p| window_panes.contains(p))
            }
        }
    }

    pub fn members(&self) -> &[PaneId] {
        match &self.0 {
            BroadcastState::Off => &[],
            BroadcastState::On { set, .. } => set,
        }
    }

    pub fn contains(&self, id: PaneId) -> bool {
        match &self.0 {
            BroadcastState::Off => false,
            BroadcastState::On { set, .. } => set.contains(&id),
        }
    }

    /// Panes that left the broadcast and are still open.
    pub fn left(&self) -> &[PaneId] {
        match &self.0 {
            BroadcastState::Off => &[],
            BroadcastState::On { left, .. } => left,
        }
    }

    fn begin(&mut self, scope: Scope, tab: u64, panes: &[PaneId], eligible: &[PaneId]) -> bool {
        let mut set: Vec<PaneId> = Vec::with_capacity(panes.len());
        // Panes in scope that are not at their terminal now (a prompt, ended) are not taken in and
        // are shown as not part of it.
        let mut left: Vec<PaneId> = Vec::new();
        for p in panes {
            if set.contains(p) || left.contains(p) {
                continue;
            }
            if eligible.contains(p) {
                set.push(*p);
            } else {
                left.push(*p);
            }
        }
        if set.len() < 2 {
            self.stop();
            return false;
        }
        let active_scope = match scope {
            Scope::Tab => ActiveScope::Tab(tab),
            Scope::All => ActiveScope::All,
        };
        self.0 = BroadcastState::On {
            scope: active_scope,
            set,
            left,
        };
        true
    }

    /// The toggle actions. The same scope while on stops; the other scope while on starts that one
    /// afresh. `tab`: id of the shown tab and `shown_tab` its panes; `all`: every pane; only the
    /// `eligible` ones join.
    pub fn toggle(
        &mut self,
        scope: Scope,
        tab: u64,
        shown_tab: &[PaneId],
        all: &[PaneId],
        eligible: &[PaneId],
    ) -> Toggled {
        if self.scope() == Some(scope) {
            self.stop();
            return Toggled::Stopped;
        }
        let panes = match scope {
            Scope::Tab => shown_tab,
            Scope::All => all,
        };
        if self.begin(scope, tab, panes, eligible) {
            Toggled::Started(scope)
        } else {
            Toggled::NeedsTwoPanes
        }
    }

    /// The stop action and the Stop button. True when it was on.
    pub fn stop(&mut self) -> bool {
        let was = self.is_on();
        self.0 = BroadcastState::Off;
        was
    }

    /// Keep the set true to the world; the one place members are removed. `live`: every pane that
    /// exists; `eligible`: those at their terminal now; `shown_tab`: the id of the shown tab, or
    /// `None` while the workspace is between two states (a tab was just removed and the active
    /// index is not fixed yet): the tab rule is then not evaluated.
    /// Gone members are dropped; members that are not eligible leave for good; then broadcast ends
    /// when scope `Tab` is not the shown tab or fewer than two members remain.
    pub fn reconcile(
        &mut self,
        live: &[PaneId],
        eligible: &[PaneId],
        shown_tab: Option<u64>,
    ) -> Option<Ended> {
        if let BroadcastState::On { set, left, .. } = &mut self.0 {
            set.retain(|p| live.contains(p));
            left.retain(|p| live.contains(p));
            let gone: Vec<PaneId> = set
                .iter()
                .filter(|p| !eligible.contains(p))
                .copied()
                .collect();
            set.retain(|p| eligible.contains(p));
            left.extend(gone);
        } else {
            return None;
        }
        self.check_end(shown_tab)
    }

    /// Members whose input gate disagreed with the source's: they leave now.
    pub fn leave(&mut self, ids: &[PaneId]) -> Option<Ended> {
        if let BroadcastState::On { set, left, .. } = &mut self.0 {
            for id in ids {
                if let Some(i) = set.iter().position(|p| p == id) {
                    set.remove(i);
                    left.push(*id);
                }
            }
        } else {
            return None;
        }
        self.check_end(None)
    }

    /// The pane `id` closed while it was the active one. Ends broadcast when it was a member.
    pub fn active_closed(&mut self, id: PaneId) -> Option<Ended> {
        if self.contains(id) {
            self.stop();
            return Some(Ended::ActivePaneClosed);
        }
        None
    }

    fn check_end(&mut self, shown_tab: Option<u64>) -> Option<Ended> {
        let ended = match &self.0 {
            BroadcastState::Off => None,
            BroadcastState::On { scope, set, .. } => {
                if let ActiveScope::Tab(tab) = *scope
                    && shown_tab.is_some_and(|t| t != tab)
                {
                    Some(Ended::SwitchedTab)
                } else if set.len() < 2 {
                    Some(Ended::TooFew)
                } else {
                    None
                }
            }
        };
        if ended.is_some() {
            self.stop();
        }
        ended
    }
}

/// [`Broadcast::reconcile`] over a workspace. The tab rule is evaluated only when `check_tab` is
/// set and the workspace's active index is valid.
pub fn reconcile_workspace<S>(
    b: &mut Broadcast,
    ws: &Workspace<S>,
    eligible: &[PaneId],
    check_tab: bool,
) -> Option<Ended> {
    let live: Vec<PaneId> = ws.tabs.iter().flat_map(|t| t.all_panes()).collect();
    let shown = if check_tab {
        ws.tabs.get(ws.active).map(|t| t.id)
    } else {
        None
    };
    b.reconcile(&live, eligible, shown)
}

/// A broadcast that ended by itself or was replaced, and the window whose broadcast it was: that
/// window shows `why` in a toast. `window` is `None` when it has none left open (the toast goes
/// to the window in front). `scope` is the scope it had: a scope `All` broadcast belongs to the
/// whole app, so unless it was replaced the window where the cause happened says why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped<W> {
    pub window: Option<W>,
    pub why: Ended,
    pub scope: Scope,
}

/// The one broadcast of the app and the window that started it (`W`: a window id). Every change
/// to broadcast goes through here, so there is no second copy to keep in step: a pane added,
/// moved or closed by any path is judged by [`Owner::reconcile`] against the panes that exist
/// now, and every stop names the window to tell.
#[derive(Clone, Debug)]
pub struct Owner<W> {
    bc: Broadcast,
    origin: Option<W>,
    /// Panes of a tab that is being moved between windows: in no window for a moment, so
    /// [`Owner::reconcile`] must not take them for closed.
    in_flight: Vec<PaneId>,
    /// The user explicitly confirmed mixing Production and non-Production panes in this broadcast
    /// session. Cleared whenever the broadcast stops or a new broadcast starts.
    mixed_prod_approved: bool,
}

impl<W> Default for Owner<W> {
    fn default() -> Self {
        Owner {
            bc: Broadcast::default(),
            origin: None,
            in_flight: Vec::new(),
            mixed_prod_approved: false,
        }
    }
}

impl<W: Copy + PartialEq> Owner<W> {
    /// The running broadcast (off when none).
    pub fn current(&self) -> &Broadcast {
        &self.bc
    }

    /// The window that started it, while it is open.
    pub fn origin(&self) -> Option<W> {
        self.origin
    }

    /// Whether the current broadcast was explicitly confirmed to mix Production and non-Production
    /// panes. Always `false` when broadcast is off.
    pub fn mixed_prod_approved(&self) -> bool {
        self.bc.is_on() && self.mixed_prod_approved
    }

    /// Record whether the current broadcast was confirmed as a mixed Production broadcast.
    pub fn set_mixed_prod_approved(&mut self, approved: bool) {
        self.mixed_prod_approved = self.bc.is_on() && approved;
    }

    /// Name the stop of the running broadcast and clear it. Call only when `bc` is on.
    fn end(&mut self, window: Option<W>, why: Ended) -> Stopped<W> {
        let scope = self.bc.scope().unwrap_or(Scope::Tab);
        self.stop();
        Stopped { window, why, scope }
    }

    /// The toggle actions from `window`. The same scope stops it when it is yours (scope `All`
    /// belongs to the whole app: any window stops it); anything else starts afresh and replaces
    /// the running one, whose window is returned to be told (`window` `None`: it had no window
    /// left, the caller says it). `tab` / `shown_tab`: the shown tab of `window` and its panes;
    /// `all` / `eligible`: the panes in reach of the new broadcast (every window's for scope
    /// `All`, the window's for scope `Tab`).
    pub fn toggle(
        &mut self,
        scope: Scope,
        window: W,
        tab: u64,
        shown_tab: &[PaneId],
        all: &[PaneId],
        eligible: &[PaneId],
    ) -> (Toggled, Option<Stopped<W>>) {
        let mine = scope == Scope::All || self.origin == Some(window);
        if self.bc.scope() == Some(scope) && mine {
            self.stop();
            return (Toggled::Stopped, None);
        }
        let mut next = Broadcast::default();
        let res = next.toggle(scope, tab, shown_tab, all, eligible);
        if !next.is_on() {
            // Nothing started. Your own broadcast still ends (as the toggle always did); another
            // window's is left alone.
            if self.origin == Some(window) {
                self.stop();
            }
            return (res, None);
        }
        let replaced = match (self.bc.scope(), self.origin) {
            (Some(old), o) if o != Some(window) => Some(Stopped {
                window: o,
                // No window of its own left to tell: the one asking says it, and it started this.
                why: if o.is_some() {
                    Ended::StartedElsewhere
                } else {
                    Ended::ReplacedHere
                },
                scope: old,
            }),
            _ => None,
        };
        self.bc = next;
        self.origin = Some(window);
        self.in_flight.clear();
        self.mixed_prod_approved = false;
        (res, replaced)
    }

    /// The stop action and the Stop button, from any window. True when it was on.
    pub fn stop(&mut self) -> bool {
        self.origin = None;
        self.in_flight.clear();
        self.mixed_prod_approved = false;
        self.bc.stop()
    }

    /// The stop action asked in `window`: a broadcast of one tab belongs to the window that
    /// started it, so it is not stopped from another window (which does not even show it); one
    /// of all tabs is stopped from anywhere. True when it stopped.
    pub fn stop_from(&mut self, window: W) -> bool {
        if self.bc.scope() == Some(Scope::Tab) && self.origin != Some(window) {
            return false;
        }
        self.stop()
    }

    /// A tab with these panes is being taken out of a window to go into another. Until
    /// [`Owner::end_transfer`] they count as existing. Nothing is recorded while broadcast is off.
    pub fn begin_transfer(&mut self, panes: &[PaneId]) {
        if self.bc.is_on() {
            self.in_flight.extend_from_slice(panes);
        }
    }

    /// The moved tab's `panes` have a window again. Only those leave the list. A transfer runs
    /// from [`Owner::begin_transfer`] to here without returning to the event loop, so there is
    /// at most one at a time; naming the panes keeps it right if that ever changes.
    pub fn end_transfer(&mut self, panes: &[PaneId]) {
        self.in_flight.retain(|p| !panes.contains(p));
    }

    /// [`Broadcast::reconcile`] against the panes that exist now in every window (`live`,
    /// `eligible`). `caller` is the window asking and `caller_shown_tab` its shown tab (`None`
    /// while its workspace is between two states): the tab rule of scope `Tab` is judged only
    /// when the caller is the window that started it.
    pub fn reconcile(
        &mut self,
        caller: Option<W>,
        live: &[PaneId],
        eligible: &[PaneId],
        caller_shown_tab: Option<u64>,
    ) -> Option<Stopped<W>> {
        let origin = self.origin;
        let shown = if caller.is_some() && caller == origin {
            caller_shown_tab
        } else {
            None
        };
        let scope = self.bc.scope();
        let (live, eligible) = if self.in_flight.is_empty() {
            (live.to_vec(), eligible.to_vec())
        } else {
            let mut l = live.to_vec();
            l.extend_from_slice(&self.in_flight);
            let mut e = eligible.to_vec();
            e.extend_from_slice(&self.in_flight);
            (l, e)
        };
        let why = self.bc.reconcile(&live, &eligible, shown)?;
        self.stop();
        Some(Stopped {
            window: origin,
            why,
            scope: scope.unwrap_or(Scope::Tab),
        })
    }

    /// Members whose input gate disagreed with the source's leave now.
    pub fn leave(&mut self, ids: &[PaneId]) -> Option<Stopped<W>> {
        let (origin, scope) = (self.origin, self.bc.scope());
        let why = self.bc.leave(ids)?;
        self.stop();
        Some(Stopped {
            window: origin,
            why,
            scope: scope.unwrap_or(Scope::Tab),
        })
    }

    /// The pane `id` closed while it was the one being typed in.
    pub fn active_closed(&mut self, id: PaneId) -> Option<Stopped<W>> {
        let (origin, scope) = (self.origin, self.bc.scope());
        let why = self.bc.active_closed(id)?;
        self.stop();
        Some(Stopped {
            window: origin,
            why,
            scope: scope.unwrap_or(Scope::Tab),
        })
    }

    /// The tab `tab` left `window` for another window. Scope `Tab` belongs to the tab's window, so
    /// it ends; scope `All` goes on (the panes are still there).
    pub fn tab_moved(&mut self, window: W, tab: u64) -> Option<Stopped<W>> {
        if self.origin == Some(window) && self.bc.active_scope_tab() == Some(tab) {
            return Some(self.end(Some(window), Ended::TabMoved));
        }
        None
    }

    /// The window `window` closed. A broadcast of its tab ends (nobody is left to tell: the
    /// window in front does); scope `All` goes on without an owner window.
    pub fn window_closed(&mut self, window: W) -> Option<Stopped<W>> {
        if self.origin != Some(window) {
            return None;
        }
        if self.bc.scope() == Some(Scope::Tab) {
            return Some(self.end(None, Ended::WindowClosed));
        }
        self.origin = None;
        None
    }
}

/// The panes that receive one keystroke typed in `active`: the members that are eligible, in
/// member order, the active pane among them. Empty when broadcast is off, when `active` is not
/// eligible or not a member, and, under scope `Tab`, when the active pane or a member is not in
/// the shown tab. Empty means "the active pane alone, as without broadcast".
pub fn targets(
    b: &Broadcast,
    shown_tab: &[PaneId],
    active: PaneId,
    eligible: &[PaneId],
) -> Vec<PaneId> {
    if !b.contains(active) || !eligible.contains(&active) {
        return Vec::new();
    }
    let in_scope = |p: &PaneId| b.scope() != Some(Scope::Tab) || shown_tab.contains(p);
    if !in_scope(&active) {
        return Vec::new();
    }
    b.members()
        .iter()
        .filter(|p| in_scope(p) && eligible.contains(p))
        .copied()
        .collect()
}

/// What to do with the other receivers of typing from `source`. `source_hidden`: the source
/// pane's input gate says what is being typed is hidden (a no-echo password). `receivers`: every
/// other target with whether ITS gate says hidden now.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Plan {
    pub deliver: Vec<PaneId>,
    /// They would echo, run, log or remember a secret: nothing is sent and they leave.
    pub leave: Vec<PaneId>,
}

pub fn plan_delivery(source_hidden: bool, receivers: &[(PaneId, bool)]) -> Plan {
    let mut p = Plan::default();
    for (id, hidden) in receivers {
        if !source_hidden || *hidden {
            p.deliver.push(*id);
        } else {
            p.leave.push(*id);
        }
    }
    p
}

/// What the bar and the borders say, derived from the same inputs as [`targets`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Panes that receive what is typed now.
    pub receiving: usize,
    /// Panes that left and are still open.
    pub left: usize,
    /// Receivers not on screen because the shown tab is zoomed.
    pub hidden_by_zoom: usize,
    /// Receivers in other tabs of this window that are not shown.
    pub other_tabs: usize,
    /// Receivers in other open OS windows.
    pub other_windows: usize,
    /// The active pane is not in the broadcast (a pane made after it began): typing goes to it alone
    /// and no member receives.
    pub active_outside: bool,
}

pub fn summary(
    b: &Broadcast,
    shown_tab: &[PaneId],
    zoomed: Option<PaneId>,
    eligible: &[PaneId],
    active: Option<PaneId>,
) -> Summary {
    summary_with_window(b, shown_tab, None, zoomed, eligible, active)
}

/// [`summary`] that distinguishes panes in other tabs of `window_panes` from panes in other
/// open OS windows.
pub fn summary_in_window(
    b: &Broadcast,
    shown_tab: &[PaneId],
    window_panes: &[PaneId],
    zoomed: Option<PaneId>,
    eligible: &[PaneId],
    active: Option<PaneId>,
) -> Summary {
    summary_with_window(b, shown_tab, Some(window_panes), zoomed, eligible, active)
}

fn summary_with_window(
    b: &Broadcast,
    shown_tab: &[PaneId],
    window_panes: Option<&[PaneId]>,
    zoomed: Option<PaneId>,
    eligible: &[PaneId],
    active: Option<PaneId>,
) -> Summary {
    let mut s = Summary {
        left: b.left().len(),
        ..Summary::default()
    };
    if !active.is_some_and(|a| b.contains(a)) {
        s.active_outside = true;
        return s;
    }
    for p in b.members() {
        if !eligible.contains(p) {
            s.left += 1;
            continue;
        }
        s.receiving += 1;
        if shown_tab.contains(p) {
            if zoomed.is_some_and(|z| z != *p) {
                s.hidden_by_zoom += 1;
            }
        } else if window_panes.is_some_and(|wp| !wp.contains(p)) {
            s.other_windows += 1;
        } else {
            s.other_tabs += 1;
        }
    }
    s
}

/// Does a pane show the receiving border? Only while what is typed in the active pane reaches the
/// members.
pub fn shows_receiving(
    b: &Broadcast,
    id: PaneId,
    active: Option<PaneId>,
    eligible: &[PaneId],
) -> bool {
    b.contains(id) && eligible.contains(&id) && active.is_some_and(|a| b.contains(a))
}

/// The sentence in the bar: how many panes get what is typed, and the scope. One brief line; the
/// breakdown is [`bar_details`], in the bar's tooltip.
pub fn bar_text(scope: Scope, s: &Summary) -> String {
    if s.active_outside {
        return "Typing goes to this pane only: it is not in the broadcast".to_string();
    }
    let n = s.receiving;
    let mut t = format!("Typing goes to {n} pane{}", if n == 1 { "" } else { "s" });
    if scope == Scope::All {
        t.push_str(" in all tabs");
    }
    t
}

/// Where the receivers are and who left, for the bar's tooltip. `None` when there is nothing to
/// add to the headline.
pub fn bar_details(_scope: Scope, s: &Summary) -> Option<String> {
    if s.active_outside {
        return None;
    }
    let mut notes = Vec::new();
    if s.other_tabs > 0 {
        notes.push(format!("{} in other tabs", s.other_tabs));
    }
    if s.other_windows > 0 {
        notes.push(if s.other_windows == 1 {
            "1 in another window".to_string()
        } else {
            format!("{} in other windows", s.other_windows)
        });
    }
    if s.hidden_by_zoom > 0 {
        notes.push(format!("{} hidden by zoom", s.hidden_by_zoom));
    }
    if s.left > 0 {
        notes.push(format!("{} left the broadcast", s.left));
    }
    (!notes.is_empty()).then(|| notes.join(", "))
}

/// The border colour of a receiving pane (distinct from the accent of the active pane and the
/// attention colour of a waiting one).
pub const COLOUR: (u8, u8, u8) = (0xd9, 0x46, 0xef);

/// Is this paste worth asking about: any line break in it (a trailing one runs the line on a
/// console without bracketed paste) going to several panes.
pub fn paste_needs_question(text: &str, receivers: usize) -> bool {
    receivers > 1 && text.contains(['\r', '\n'])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::panes::Axis;

    fn ids(n: usize) -> Vec<PaneId> {
        (0..n).map(|_| PaneId::alloc()).collect()
    }

    fn on(scope: Scope, set: &[PaneId]) -> Broadcast {
        let mut b = Broadcast::default();
        assert_eq!(b.toggle(scope, 1, set, set, set), Toggled::Started(scope));
        b
    }

    #[test]
    fn off_targets_nobody_beyond_the_active_pane() {
        let p = ids(3);
        assert!(targets(&Broadcast::default(), &p, p[0], &p).is_empty());
    }

    #[test]
    fn every_eligible_member_receives_in_member_order() {
        let p = ids(3);
        let b = on(Scope::Tab, &p);
        assert_eq!(targets(&b, &p, p[1], &p), p);
    }

    #[test]
    fn a_pane_that_is_not_eligible_does_not_receive_and_a_key_typed_in_it_goes_nowhere_else() {
        let p = ids(3);
        let b = on(Scope::Tab, &p);
        assert_eq!(targets(&b, &p, p[0], &[p[0], p[2]]), vec![p[0], p[2]]);
        assert!(targets(&b, &p, p[1], &[p[0], p[2]]).is_empty());
    }

    #[test]
    fn an_active_pane_outside_the_set_types_alone() {
        let p = ids(3);
        let b = on(Scope::Tab, &p[..2]);
        assert!(targets(&b, &p, p[2], &p).is_empty());
    }

    #[test]
    fn scope_all_reaches_hidden_tabs_and_scope_tab_does_not() {
        let p = ids(4);
        let shown = &p[..2];
        let all = on(Scope::All, &p);
        assert_eq!(targets(&all, shown, p[0], &p), p);
        let tab = on(Scope::Tab, &p);
        assert_eq!(targets(&tab, shown, p[0], &p), vec![p[0], p[1]]);
        assert!(targets(&tab, shown, p[3], &p).is_empty());
    }

    #[test]
    fn it_needs_two_eligible_panes_to_start() {
        let p = ids(3);
        let mut b = Broadcast::default();
        assert_eq!(
            b.toggle(Scope::Tab, 1, &p[..1], &p, &p),
            Toggled::NeedsTwoPanes
        );
        // Three panes but only one is at its terminal.
        assert_eq!(
            b.toggle(Scope::All, 1, &p, &p, &p[..1]),
            Toggled::NeedsTwoPanes
        );
        assert!(!b.is_on());
        // A pane at a prompt is not taken in.
        assert_eq!(
            b.toggle(Scope::All, 1, &p, &p, &p[1..]),
            Toggled::Started(Scope::All)
        );
        assert_eq!(b.members(), &p[1..]);
        // ...and is shown as not part of it.
        assert_eq!(b.left(), &[p[0]]);
    }

    #[test]
    fn toggling_the_same_scope_stops_and_the_other_starts_afresh() {
        let p = ids(3);
        let mut b = Broadcast::default();
        b.toggle(Scope::Tab, 1, &p[..2], &p, &p);
        assert_eq!(b.members(), &p[..2]);
        assert_eq!(
            b.toggle(Scope::All, 1, &p[..2], &p, &p),
            Toggled::Started(Scope::All)
        );
        assert_eq!(b.members(), &p[..]);
        assert_eq!(b.toggle(Scope::All, 1, &p[..2], &p, &p), Toggled::Stopped);
        assert!(!b.is_on() && b.members().is_empty());
    }

    #[test]
    fn closing_down_to_one_pane_ends_it_and_it_does_not_come_back() {
        let p = ids(3);
        let mut b = on(Scope::All, &p);
        assert_eq!(b.reconcile(&p[1..], &p[1..], Some(1)), None);
        assert_eq!(b.reconcile(&p[2..], &p[2..], Some(1)), Some(Ended::TooFew));
        assert!(!b.is_on());
        assert_eq!(b.reconcile(&p, &p, Some(2)), None);
        assert!(targets(&b, &p, p[2], &p).is_empty());
    }

    #[test]
    fn a_member_that_stops_being_eligible_leaves_for_good() {
        let p = ids(4);
        let mut b = on(Scope::Tab, &p);
        // p[1] shows a prompt.
        assert_eq!(b.reconcile(&p, &[p[0], p[2], p[3]], Some(1)), None);
        assert_eq!(b.members(), &[p[0], p[2], p[3]]);
        assert_eq!(b.left(), &[p[1]]);
        // It comes back: it does not rejoin.
        assert_eq!(b.reconcile(&p, &p, Some(1)), None);
        assert_eq!(b.members(), &[p[0], p[2], p[3]]);
        assert_eq!(targets(&b, &p, p[0], &p), vec![p[0], p[2], p[3]]);
        // Starting again includes it and clears the chip.
        b.stop();
        b.toggle(Scope::Tab, 1, &p, &p, &p);
        assert_eq!(b.members(), &p[..]);
        assert!(b.left().is_empty());
    }

    #[test]
    fn leaving_below_two_ends_it_with_a_reason() {
        let p = ids(3);
        let mut b = on(Scope::Tab, &p[..2]);
        assert_eq!(b.reconcile(&p, &[p[0]], Some(1)), Some(Ended::TooFew));
        assert!(!b.is_on() && b.left().is_empty());
    }

    #[test]
    fn scope_tab_ends_when_another_tab_is_shown_and_all_does_not() {
        let p = ids(4);
        let mut b = on(Scope::Tab, &p[..2]);
        assert_eq!(b.reconcile(&p, &p, Some(1)), None);
        assert_eq!(b.reconcile(&p, &p, Some(2)), Some(Ended::SwitchedTab));
        let mut all = on(Scope::All, &p);
        assert_eq!(all.reconcile(&p, &p, Some(7)), None);
        assert!(all.is_on());
    }

    #[test]
    fn the_tab_rule_waits_while_the_shown_tab_is_unknown() {
        let p = ids(2);
        let mut b = on(Scope::Tab, &p);
        assert_eq!(b.reconcile(&p, &p, None), None);
        assert!(b.is_on());
    }

    #[test]
    fn the_active_pane_closing_ends_it_when_it_was_a_member() {
        let p = ids(4);
        let mut b = on(Scope::All, &p[..3]);
        assert_eq!(b.active_closed(p[3]), None);
        assert!(b.is_on());
        assert_eq!(b.active_closed(p[0]), Some(Ended::ActivePaneClosed));
        assert!(!b.is_on());
    }

    #[test]
    fn a_pane_created_later_is_not_a_member_and_a_same_tab_split_does_not_join() {
        let p = ids(3);
        let mut b = on(Scope::Tab, &p[..2]);
        // The shown tab (id 1) now has a third pane.
        assert_eq!(b.reconcile(&p, &p, Some(1)), None);
        assert_eq!(b.members(), &p[..2]);
        assert!(targets(&b, &p, p[2], &p).is_empty());
        assert_eq!(targets(&b, &p, p[0], &p), p[..2].to_vec());
    }

    #[test]
    fn duplicate_ids_are_one_member() {
        let p = ids(2);
        let dup = [p[0], p[0]];
        let mut b = Broadcast::default();
        assert_eq!(
            b.toggle(Scope::Tab, 1, &dup, &dup, &dup),
            Toggled::NeedsTwoPanes
        );
    }

    #[test]
    fn a_secret_goes_only_to_receivers_whose_own_gate_says_hidden() {
        let p = ids(4);
        let rx = [(p[0], true), (p[1], false), (p[2], true), (p[3], false)];
        let plan = plan_delivery(true, &rx);
        assert_eq!(plan.deliver, vec![p[0], p[2]]);
        assert_eq!(plan.leave, vec![p[1], p[3]]);
        // Not a secret: everybody gets it, whatever their own state.
        let plan = plan_delivery(false, &rx);
        assert_eq!(plan.deliver, p);
        assert!(plan.leave.is_empty());
    }

    #[test]
    fn receivers_that_leave_over_a_secret_are_gone_for_good() {
        let p = ids(3);
        let mut b = on(Scope::Tab, &p);
        let plan = plan_delivery(true, &[(p[1], false), (p[2], false)]);
        assert_eq!(b.leave(&plan.leave), Some(Ended::TooFew));
        assert!(!b.is_on());
        let mut b = on(Scope::Tab, &p);
        assert_eq!(b.leave(&[p[2]]), None);
        assert_eq!(b.members(), &p[..2]);
        assert_eq!(b.left(), &[p[2]]);
    }

    #[test]
    fn the_summary_counts_receivers_left_hidden_and_other_tabs() {
        let p = ids(5);
        let b = on(Scope::All, &p);
        let shown = &p[..3];
        // p[1] is not eligible (not yet reconciled); zoom on p[0] hides p[2]; p[3], p[4] are
        // in another tab.
        let eligible = [p[0], p[2], p[3], p[4]];
        let s = summary(&b, shown, Some(p[0]), &eligible, Some(p[0]));
        assert_eq!(s.receiving, 4);
        assert_eq!(s.left, 1);
        assert_eq!(s.hidden_by_zoom, 1);
        assert_eq!(s.other_tabs, 2);
        let t = bar_text(Scope::All, &s);
        assert!(t.starts_with("Typing goes to 4 panes"), "{t}");
        assert!(t.contains("all tabs"), "{t}");
        // The breakdown is behind the bar's tooltip, not in its line.
        let d = bar_details(Scope::All, &s).expect("details");
        assert!(
            d.contains("1 hidden by zoom") && d.contains("2 in other tabs"),
            "{d}"
        );
        assert!(d.contains("1 left the broadcast"), "{d}");
    }

    #[test]
    fn the_bar_headline_stays_one_brief_line_however_many_notes() {
        let s = Summary {
            receiving: 12,
            left: 2,
            hidden_by_zoom: 3,
            other_tabs: 4,
            other_windows: 2,
            active_outside: false,
        };
        for scope in [Scope::Tab, Scope::All] {
            let t = bar_text(scope, &s);
            assert!(
                t.chars().count() <= crate::ui::display::BAR_HEADLINE_MAX,
                "{} chars: {t}",
                t.chars().count()
            );
        }
        let out = Summary {
            active_outside: true,
            ..s
        };
        assert!(bar_text(Scope::All, &out).chars().count() <= crate::ui::display::BAR_HEADLINE_MAX);
    }

    #[test]
    fn the_bar_says_one_pane_in_the_singular() {
        let s = Summary {
            receiving: 1,
            left: 1,
            ..Summary::default()
        };
        assert_eq!(bar_text(Scope::Tab, &s), "Typing goes to 1 pane");
    }

    #[test]
    fn when_the_active_pane_is_not_a_member_the_bar_and_the_borders_say_this_pane_only() {
        let p = ids(3);
        let b = on(Scope::Tab, &p[..2]);
        let s = summary(&b, &p, None, &p, Some(p[2]));
        assert!(s.active_outside && s.receiving == 0);
        assert_eq!(
            bar_text(Scope::Tab, &s),
            "Typing goes to this pane only: it is not in the broadcast"
        );
        assert!(!shows_receiving(&b, p[0], Some(p[2]), &p));
        assert!(!shows_receiving(&b, p[1], Some(p[2]), &p));
        // Typing in a member: the members show it.
        assert!(shows_receiving(&b, p[0], Some(p[1]), &p));
        assert!(!shows_receiving(&b, p[2], Some(p[1]), &p));
        // A member that is not eligible shows no receiving border.
        assert!(!shows_receiving(&b, p[0], Some(p[1]), &[p[1]]));
    }

    #[test]
    fn a_paste_asks_for_any_line_break_with_several_receivers() {
        assert!(paste_needs_question("a\nb", 2));
        assert!(paste_needs_question("a\r\nb\r\n", 3));
        // One line plus its newline: a console without bracketed paste would run it.
        assert!(paste_needs_question("one line\n", 3));
        assert!(paste_needs_question("one line\r", 2));
        assert!(!paste_needs_question("a\nb", 1));
        assert!(!paste_needs_question("one line", 3));
    }

    // ---- the workspace-level sequences (ported from the review's probe, Root's order of calls)

    /// A workspace the way Root changes it: `close` is ws.close_pane, a reconcile with the tab
    /// rule off (the active index is not fixed yet), the fix of the active index, a reconcile
    /// with it on.
    struct Sim {
        ws: Workspace<()>,
        b: Broadcast,
        next_tab: u64,
    }

    impl Sim {
        fn new() -> Sim {
            Sim {
                ws: Workspace::default(),
                b: Broadcast::default(),
                next_tab: 10,
            }
        }
        fn everyone(&self) -> Vec<PaneId> {
            self.ws.tabs.iter().flat_map(|t| t.all_panes()).collect()
        }
        fn rec(&mut self, check_tab: bool) -> Option<Ended> {
            let e = self.everyone();
            reconcile_workspace(&mut self.b, &self.ws, &e, check_tab)
        }
        fn tab(&mut self, n: usize) -> Vec<PaneId> {
            let first = PaneId::alloc();
            let id = self.next_tab;
            self.next_tab += 1;
            self.ws.push_tab(id, "t".into(), first, ());
            let mut out = vec![first];
            let mut last = first;
            for _ in 1..n {
                let p = PaneId::alloc();
                self.ws.split_pane(last, Axis::Horizontal, p, ()).unwrap();
                out.push(p);
                last = p;
            }
            out
        }
        fn select(&mut self, i: usize) -> Option<Ended> {
            self.ws.active = i;
            self.rec(true)
        }
        fn start(&mut self, scope: Scope) -> Toggled {
            let (tab, shown) = self
                .ws
                .tabs
                .get(self.ws.active)
                .map(|t| (t.id, t.all_panes()))
                .unwrap_or_default();
            let all = self.everyone();
            self.b.toggle(scope, tab, &shown, &all, &all)
        }
        fn split(&mut self, target: PaneId) -> Option<PaneId> {
            let p = PaneId::alloc();
            self.ws.split_pane(target, Axis::Vertical, p, ())?;
            self.rec(true);
            Some(p)
        }
        fn close(&mut self, id: PaneId) {
            let was_active = self.ws.active_pane_id() == Some(id);
            let Some((_, fate)) = self.ws.close_pane(id) else {
                return;
            };
            if was_active {
                self.b.active_closed(id);
            }
            self.rec(false);
            if let crate::ui::panes::TabFate::Removed { .. } = fate {
                if self.ws.is_empty() {
                    return;
                }
                self.select(self.ws.active);
            }
        }
    }

    #[test]
    fn closing_a_background_tab_does_not_take_the_set_again() {
        let mut s = Sim::new();
        let _b_tab = s.tab(1);
        let a_tab = s.tab(2);
        let _c_tab = s.tab(2);
        s.select(1);
        assert_eq!(s.start(Scope::Tab), Toggled::Started(Scope::Tab));
        assert_eq!(s.b.members(), &a_tab[..]);
        // A pane created in the broadcast tab after it began.
        let late = s.split(a_tab[1]).unwrap();
        assert_eq!(s.b.members(), &a_tab[..]);
        // The background tab before it closes (its shell exited): the active index shifts.
        let b_pane = s.ws.tabs[0].all_panes()[0];
        s.close(b_pane);
        assert!(s.b.is_on(), "an unrelated background tab closed");
        assert_eq!(s.b.members(), &a_tab[..]);
        assert!(
            !s.b.contains(late),
            "a pane created after broadcast began joined"
        );
    }

    #[test]
    fn closing_a_background_tab_after_the_broadcast_tab_changes_nothing_either() {
        let mut s = Sim::new();
        let a_tab = s.tab(2);
        let c_tab = s.tab(2);
        s.select(0);
        s.start(Scope::Tab);
        // The tab after it closes entirely.
        s.close(c_tab[0]);
        s.close(c_tab[1]);
        assert!(s.b.is_on());
        assert_eq!(s.b.members(), &a_tab[..]);
    }

    #[test]
    fn a_pane_made_after_broadcast_began_never_receives_whatever_happens() {
        // A small deterministic random walk over splits, closes, tab switches and new tabs.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut rnd = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for round in 0..200 {
            let mut s = Sim::new();
            let n_tabs = 1 + rnd(3);
            for _ in 0..n_tabs {
                let n = 1 + rnd(3);
                s.tab(n);
            }
            let scope = if round % 2 == 0 {
                Scope::Tab
            } else {
                Scope::All
            };
            s.select(rnd(n_tabs));
            if s.start(scope) != Toggled::Started(scope) {
                continue;
            }
            let at_start: Vec<PaneId> = s.b.members().to_vec();
            for _ in 0..40 {
                match rnd(5) {
                    0 => {
                        let all = s.everyone();
                        if !all.is_empty() {
                            let t = all[rnd(all.len())];
                            s.split(t);
                        }
                    }
                    1 => {
                        let all = s.everyone();
                        if !all.is_empty() {
                            let t = all[rnd(all.len())];
                            s.close(t);
                        }
                    }
                    2 => {
                        if !s.ws.tabs.is_empty() {
                            let i = rnd(s.ws.tabs.len());
                            s.select(i);
                        }
                    }
                    3 => {
                        s.tab(1 + rnd(2));
                        let last = s.ws.tabs.len() - 1;
                        s.select(last);
                    }
                    _ => {
                        let a = s.ws.active;
                        s.ws.toggle_zoom(a);
                    }
                }
                for m in s.b.members() {
                    assert!(at_start.contains(m), "round {round}: a late pane joined");
                }
                if s.b.is_on() {
                    assert!(s.b.members().len() >= 2);
                    let live = s.everyone();
                    assert!(s.b.members().iter().all(|m| live.contains(m)));
                }
            }
        }
    }

    #[test]
    fn off_variant_holds_no_residual_state_across_all_end_paths() {
        let p = ids(3);
        let mut b = on(Scope::Tab, &p);
        assert!(matches!(
            b.0,
            BroadcastState::On {
                scope: ActiveScope::Tab(1),
                ..
            }
        ));
        assert!(b.stop());
        assert_eq!(b.0, BroadcastState::Off);
        assert!(b.members().is_empty() && b.left().is_empty() && b.scope().is_none());

        let mut b = on(Scope::Tab, &p);
        assert_eq!(b.reconcile(&p, &p, Some(99)), Some(Ended::SwitchedTab));
        assert_eq!(b.0, BroadcastState::Off);

        let mut b = on(Scope::All, &p[..2]);
        assert_eq!(b.leave(&[p[0]]), Some(Ended::TooFew));
        assert_eq!(b.0, BroadcastState::Off);

        let mut b = on(Scope::All, &p);
        assert_eq!(b.active_closed(p[1]), Some(Ended::ActivePaneClosed));
        assert_eq!(b.0, BroadcastState::Off);
    }

    #[test]
    fn cross_window_summary_participates_and_window_removal() {
        let p = ids(5);
        // Window 1 has p[0], p[1] (shown) and p[2] (hidden tab); Window 2 has p[3]; Window 3 has p[4] (opened later).
        let all_at_start = &p[..4];
        let b_all = on(Scope::All, all_at_start);
        assert!(b_all.participates(&p[..3]));
        assert!(b_all.participates(&[p[3]]));
        assert!(!b_all.participates(&[p[4]]));

        let sum = summary_in_window(&b_all, &p[..2], &p[..3], None, &p, Some(p[0]));
        assert_eq!(sum.receiving, 4);
        assert_eq!(sum.other_tabs, 1);
        assert_eq!(sum.other_windows, 1);
        let text = bar_details(Scope::All, &sum).expect("details");
        assert!(text.contains("1 in other tabs"), "{text}");
        assert!(text.contains("1 in another window"), "{text}");

        // Window 2 closes (p[3] gone): remaining 3 panes across Window 1 keep broadcast alive.
        let mut b = b_all;
        assert_eq!(b.reconcile(&p[..3], &p[..3], None), None);
        assert_eq!(b.members(), &p[..3]);
        assert!(!b.participates(&[p[3]]));

        // Two panes leave via secret echo mismatch; 1 remains -> broadcast ends.
        let plan = plan_delivery(true, &[(p[1], false), (p[2], false)]);
        assert_eq!(b.leave(&plan.leave), Some(Ended::TooFew));
        assert!(!b.is_on());
    }

    // ---- Owner: the one broadcast of the app

    const A: u32 = 1;
    const B: u32 = 2;

    fn owner_tab_in_a(p: &[PaneId]) -> Owner<u32> {
        let mut o = Owner::default();
        let (t, stopped) = o.toggle(Scope::Tab, A, 7, &p[..2], &p[..2], &p[..2]);
        assert_eq!(t, Toggled::Started(Scope::Tab));
        assert_eq!(stopped, None);
        o
    }

    #[test]
    fn an_all_tabs_start_in_b_ends_the_tab_broadcast_of_a_and_tells_a() {
        let p = ids(4);
        let mut o = owner_tab_in_a(&p);
        let (t, stopped) = o.toggle(Scope::All, B, 9, &p[2..], &p, &p);
        assert_eq!(t, Toggled::Started(Scope::All));
        let s = stopped.expect("A's broadcast ended with a reason");
        assert_eq!(s.window, Some(A));
        assert_eq!(s.why, Ended::StartedElsewhere);
        assert!(s.why.message().contains("another window"));
        // One broadcast only: B's.
        assert_eq!(o.current().scope(), Some(Scope::All));
        assert_eq!(o.origin(), Some(B));
        assert_eq!(o.current().members(), &p[..]);
    }

    #[test]
    fn a_tab_start_in_b_replaces_a_tab_broadcast_of_a_and_the_same_window_stops_its_own() {
        let p = ids(4);
        let mut o = owner_tab_in_a(&p);
        let (_, stopped) = o.toggle(Scope::Tab, B, 9, &p[2..], &p, &p[2..]);
        assert_eq!(
            stopped.map(|s| (s.window, s.why)),
            Some((Some(A), Ended::StartedElsewhere))
        );
        assert_eq!(o.origin(), Some(B));
        // B toggling the same scope stops its own, by the user: no reason to tell.
        assert_eq!(
            o.toggle(Scope::Tab, B, 9, &p[2..], &p, &p[2..]),
            (Toggled::Stopped, None)
        );
        assert!(!o.current().is_on());
        assert_eq!(o.origin(), None);
    }

    #[test]
    fn scope_all_is_stopped_by_a_toggle_from_any_window_without_a_reason() {
        let p = ids(4);
        let mut o = Owner::default();
        o.toggle(Scope::All, A, 1, &p[..2], &p, &p);
        assert_eq!(
            o.toggle(Scope::All, B, 9, &p[2..], &p, &p),
            (Toggled::Stopped, None)
        );
        assert!(!o.current().is_on());
    }

    #[test]
    fn a_failed_start_in_b_leaves_the_broadcast_of_a_alone() {
        let p = ids(4);
        let mut o = owner_tab_in_a(&p);
        let (t, stopped) = o.toggle(Scope::Tab, B, 9, &p[2..3], &p, &p);
        assert_eq!((t, stopped), (Toggled::NeedsTwoPanes, None));
        assert_eq!(o.origin(), Some(A));
        assert!(o.current().is_on());
    }

    #[test]
    fn a_pane_added_after_the_start_never_joins_in_either_scope() {
        let p = ids(4);
        for scope in [Scope::Tab, Scope::All] {
            let mut o = Owner::default();
            o.toggle(scope, A, 7, &p[..2], &p[..2], &p[..2]);
            // A third pane appears (split, new tab, a tab moved in) and is at its terminal.
            assert_eq!(o.reconcile(Some(A), &p[..3], &p[..3], Some(7)), None);
            assert_eq!(o.current().members(), &p[..2]);
            assert!(!o.current().contains(p[2]));
            assert!(targets(o.current(), &p[..3], p[0], &p[..3]) == vec![p[0], p[1]]);
        }
    }

    #[test]
    fn a_member_that_moves_to_another_window_stays_in_scope_all() {
        let p = ids(3);
        let mut o = Owner::default();
        o.toggle(Scope::All, A, 7, &p[..2], &p, &p);
        // The live set is across windows, so a moved pane is still live.
        assert_eq!(o.reconcile(Some(B), &p, &p, Some(3)), None);
        assert_eq!(o.current().members(), &p[..]);
    }

    #[test]
    fn closing_the_owner_window_ends_a_tab_broadcast_and_a_scope_all_one_goes_on() {
        let p = ids(4);
        let mut o = owner_tab_in_a(&p);
        assert_eq!(o.window_closed(B), None);
        assert!(o.current().is_on());
        let s = o.window_closed(A).expect("ends");
        assert_eq!((s.window, s.why), (None, Ended::WindowClosed));
        assert!(!o.current().is_on());
        assert_eq!(o.origin(), None);

        let mut all = Owner::default();
        all.toggle(Scope::All, A, 7, &p[..2], &p[..2], &p[..2]);
        assert_eq!(all.window_closed(A), None);
        assert!(all.current().is_on());
        assert_eq!(all.origin(), None);
        // Its pane in the closed window goes with it: one member is left, so it ends.
        assert_eq!(
            all.reconcile(None, &p[1..], &p[1..], None),
            Some(Stopped {
                window: None,
                why: Ended::TooFew,
                scope: Scope::All
            })
        );
    }

    #[test]
    fn moving_the_broadcasting_tab_to_another_window_ends_a_tab_broadcast_in_the_source_window() {
        let p = ids(4);
        let mut o = owner_tab_in_a(&p);
        // Another tab moving does nothing; so does the same tab id in another window.
        assert_eq!(o.tab_moved(A, 8), None);
        assert_eq!(o.tab_moved(B, 7), None);
        assert!(o.current().is_on());
        let s = o.tab_moved(A, 7).expect("ends");
        assert_eq!((s.window, s.why), (Some(A), Ended::TabMoved));
        assert!(!o.current().is_on());
        // Scope All is not tied to a tab.
        let mut all = Owner::default();
        all.toggle(Scope::All, A, 7, &p[..2], &p, &p);
        assert_eq!(all.tab_moved(A, 7), None);
        assert!(all.current().is_on());
    }

    #[test]
    fn the_tab_rule_is_judged_only_for_the_window_that_started_the_broadcast() {
        let p = ids(4);
        let mut o = owner_tab_in_a(&p);
        // B shows some other tab: not A's business.
        assert_eq!(o.reconcile(Some(B), &p, &p, Some(99)), None);
        assert!(o.current().is_on());
        // A shows another tab: ends, A is told.
        let s = o.reconcile(Some(A), &p, &p, Some(99)).expect("ends");
        assert_eq!((s.window, s.why), (Some(A), Ended::SwitchedTab));
        assert_eq!(o.origin(), None);
    }

    #[test]
    fn leave_and_active_closed_name_the_owner_window() {
        let p = ids(3);
        let mut o = Owner::default();
        o.toggle(Scope::All, A, 7, &p, &p, &p);
        let s = o.leave(&[p[1], p[2]]).expect("too few");
        assert_eq!((s.window, s.why), (Some(A), Ended::TooFew));
        let mut o = Owner::default();
        o.toggle(Scope::All, B, 7, &p, &p, &p);
        let s = o.active_closed(p[0]).expect("ends");
        assert_eq!((s.window, s.why), (Some(B), Ended::ActivePaneClosed));
        assert_eq!(o.origin(), None);
    }

    #[test]
    fn panes_of_a_tab_in_flight_between_windows_are_not_taken_for_closed() {
        // "All tabs" over A1, A2 (one tab of window A) and B1. The tab is taken out of A to go
        // into B: for a moment it is in no window.
        let p = ids(3);
        let mut o = Owner::default();
        o.toggle(Scope::All, A, 1, &p[..2], &p, &p);
        o.begin_transfer(&p[..2]);
        assert_eq!(o.reconcile(Some(A), &p[2..], &p[2..], None), None);
        assert_eq!(o.current().members(), &p[..]);
        // It lands in B: every pane exists again.
        o.end_transfer(&p[..2]);
        assert_eq!(o.reconcile(Some(B), &p, &p, None), None);
        assert_eq!(o.current().members(), &p[..]);
        // Without the mark the same reconcile would drop them and end it (the old behaviour).
        let mut o = Owner::default();
        o.toggle(Scope::All, A, 1, &p[..2], &p, &p);
        let s = o.reconcile(Some(A), &p[2..], &p[2..], None).expect("ends");
        assert_eq!(s.why, Ended::TooFew);
    }

    #[test]
    fn the_in_flight_mark_is_not_kept_when_nothing_runs_or_a_new_broadcast_starts() {
        let p = ids(4);
        let mut o: Owner<u32> = Owner::default();
        o.begin_transfer(&p[..2]);
        // Off: nothing recorded, so a broadcast started later does not inherit them.
        o.toggle(Scope::All, A, 1, &p[2..], &p[2..], &p[2..]);
        assert_eq!(o.reconcile(Some(A), &p[2..], &p[2..], None), None);
        assert_eq!(o.current().members(), &p[2..]);
    }

    #[test]
    fn a_stop_in_another_window_does_not_end_a_tab_broadcast_it_cannot_see() {
        let p = ids(4);
        let mut o = owner_tab_in_a(&p);
        assert!(!o.stop_from(B));
        assert!(o.current().is_on());
        assert_eq!(o.origin(), Some(A));
        assert!(o.stop_from(A));
        assert!(!o.current().is_on());
        // "All tabs" is stopped from anywhere.
        let mut all = Owner::default();
        all.toggle(Scope::All, A, 1, &p[..2], &p, &p);
        assert!(all.stop_from(B));
        assert!(!all.current().is_on());
    }

    #[test]
    fn starting_over_an_all_tabs_broadcast_whose_window_closed_still_says_why() {
        let p = ids(4);
        let mut all = Owner::default();
        all.toggle(Scope::All, A, 1, &p[..2], &p, &p);
        assert_eq!(all.window_closed(A), None);
        let (t, stopped) = all.toggle(Scope::Tab, B, 9, &p[2..], &p, &p[2..]);
        assert_eq!(t, Toggled::Started(Scope::Tab));
        // No window of its own to tell: the caller (B) says it.
        assert_eq!(
            stopped,
            Some(Stopped {
                window: None,
                why: Ended::ReplacedHere,
                scope: Scope::All
            })
        );
    }

    #[test]
    fn a_stop_names_the_scope_it_had() {
        let p = ids(4);
        let mut o = owner_tab_in_a(&p);
        let (_, s) = o.toggle(Scope::All, B, 9, &p[2..], &p, &p);
        assert_eq!(s.map(|s| s.scope), Some(Scope::Tab));
        let s = o.reconcile(Some(B), &p[..1], &p[..1], None).expect("ends");
        assert_eq!(s.scope, Scope::All);
    }

    #[test]
    fn a_new_start_clears_the_in_flight_marks() {
        let p = ids(3);
        let mut o = Owner::default();
        o.toggle(Scope::All, A, 1, &p[..2], &p, &p);
        o.begin_transfer(&p[..2]);
        // Another window starts its own over the same panes before the move ended.
        o.toggle(Scope::Tab, B, 9, &p[..2], &p, &p);
        o.toggle(Scope::All, B, 9, &p, &p, &p);
        // The marks are gone: panes that exist nowhere are closed.
        let s = o.reconcile(Some(B), &p[2..], &p[2..], None).expect("ends");
        assert_eq!(s.why, Ended::TooFew);
    }

    #[test]
    fn mixed_prod_approval_clears_on_stop_reconcile_end_and_restart() {
        let p = ids(3);
        let mut o = Owner::default();
        // Cannot arm approval while broadcast is off.
        o.set_mixed_prod_approved(true);
        assert!(!o.mixed_prod_approved());

        o.toggle(Scope::Tab, A, 1, &p[..2], &p, &p);
        o.set_mixed_prod_approved(true);
        assert!(o.mixed_prod_approved());

        // Switching scope resets approval so the new broadcast must re-confirm if mixed.
        o.toggle(Scope::All, A, 1, &p[..2], &p, &p);
        assert!(!o.mixed_prod_approved());

        // Stopping clears approval.
        o.set_mixed_prod_approved(true);
        assert!(o.mixed_prod_approved());
        assert!(o.stop());
        assert!(!o.mixed_prod_approved());

        // Ending via reconcile clears approval.
        o.toggle(Scope::Tab, A, 1, &p[..2], &p, &p);
        o.set_mixed_prod_approved(true);
        assert!(o.reconcile(Some(A), &p[..1], &p[..1], Some(1)).is_some());
        assert!(!o.mixed_prod_approved());
    }
}
