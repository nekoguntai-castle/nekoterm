//! Broadcast typing: what you type in the active pane also goes to other panes.
//!
//! One value, [`Broadcast`], per window (the root keeps it next to the [`Workspace`]); a pure
//! function, [`targets`], decides who receives a keystroke; everything else (borders, the bar) is
//! derived from the same value by [`summary`].
//!
//! Rules this module enforces (and tests):
//! * The set is an explicit list of pane ids taken when broadcast starts (scope `Tab`: the panes of
//!   the shown tab; scope `All`: every pane of the window). A pane created later is NOT in it: it
//!   joins only by starting broadcast again. Pane ids are never reused, so a stale id can never
//!   name another pane.
//! * Scope `Tab` follows the shown tab: switching tabs takes the new tab's panes as the set.
//! * Broadcast is on only while the set has two or more panes. Closing panes shrinks the set; at
//!   one pane (or switching to a tab with one pane under scope `Tab`) it turns itself off, and
//!   nothing brings it back.
//! * A pane in the set receives only while it is *eligible* (its session is live and at its
//!   terminal: no prompt of the app, not ended, not connecting). An ineligible member stays in
//!   the set, is shown as excluded, and receives again when it becomes eligible.
//! * A key typed while the active pane is not eligible (or not in the set) goes to that pane only.

use super::panes::PaneId;

/// How far broadcast reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scope {
    /// The panes of the shown tab; follows the shown tab.
    Tab,
    /// Every terminal pane of the window, in every tab.
    All,
}

/// What [`Broadcast::toggle`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggled {
    Started(Scope),
    Stopped,
    /// Fewer than two panes in that scope: nothing started.
    NeedsTwoPanes,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Broadcast {
    scope: Option<Scope>,
    /// Scope `Tab`: the tab (by its id) the set was taken from. The set is taken again only when
    /// another tab is shown, never because the shown tab got a new pane.
    tab: Option<u64>,
    /// The members, in the order they were given. At least two while `scope` is `Some`.
    set: Vec<PaneId>,
}

impl Broadcast {
    /// On (two or more panes in the set).
    pub fn is_on(&self) -> bool {
        self.scope.is_some()
    }

    pub fn scope(&self) -> Option<Scope> {
        self.scope
    }

    pub fn members(&self) -> &[PaneId] {
        if self.is_on() { &self.set } else { &[] }
    }

    pub fn contains(&self, id: PaneId) -> bool {
        self.is_on() && self.set.contains(&id)
    }

    fn begin(&mut self, scope: Scope, tab: u64, panes: &[PaneId]) -> bool {
        let mut set: Vec<PaneId> = Vec::with_capacity(panes.len());
        for p in panes {
            if !set.contains(p) {
                set.push(*p);
            }
        }
        if set.len() < 2 {
            self.stop();
            return false;
        }
        self.scope = Some(scope);
        self.tab = (scope == Scope::Tab).then_some(tab);
        self.set = set;
        true
    }

    /// The toggle actions. The same scope while on stops; the other scope while on switches to it.
    /// `tab`: the id of the shown tab and `shown_tab` its panes; `all`: every pane of the window.
    pub fn toggle(
        &mut self,
        scope: Scope,
        tab: u64,
        shown_tab: &[PaneId],
        all: &[PaneId],
    ) -> Toggled {
        if self.scope == Some(scope) {
            self.stop();
            return Toggled::Stopped;
        }
        let panes = match scope {
            Scope::Tab => shown_tab,
            Scope::All => all,
        };
        if self.begin(scope, tab, panes) {
            Toggled::Started(scope)
        } else {
            Toggled::NeedsTwoPanes
        }
    }

    /// The stop action and the Stop button. True when it was on.
    pub fn stop(&mut self) -> bool {
        let was = self.is_on();
        self.scope = None;
        self.tab = None;
        self.set.clear();
        was
    }

    /// A pane is gone. Ends broadcast when the set falls below two.
    pub fn pane_closed(&mut self, id: PaneId) {
        self.set.retain(|p| *p != id);
        if self.set.len() < 2 {
            self.stop();
        }
    }

    /// Tab `tab` is shown, with these panes. Scope `Tab` takes that tab's panes as the set when
    /// it is a different tab from the one the set came from (and ends when it has one pane).
    /// Scope `All`, and the same tab with new panes in it, are left alone.
    pub fn shown_tab_changed(&mut self, tab: u64, shown_tab: &[PaneId]) {
        if self.scope == Some(Scope::Tab) && self.tab != Some(tab) {
            self.begin(Scope::Tab, tab, shown_tab);
        }
    }
}

/// The panes that receive one keystroke typed in `active`: the members that are eligible, in
/// member order, the active pane among them. Empty when broadcast is off, when `active` is not
/// eligible (it shows a prompt, ended, ...) or not a member, and, under scope `Tab`, when the
/// active pane or a member is not in the shown tab. Empty means "the active pane alone, as without
/// broadcast".
pub fn targets(
    b: &Broadcast,
    shown_tab: &[PaneId],
    active: PaneId,
    eligible: &[PaneId],
) -> Vec<PaneId> {
    if !b.contains(active) || !eligible.contains(&active) {
        return Vec::new();
    }
    let in_scope = |p: &PaneId| b.scope != Some(Scope::Tab) || shown_tab.contains(p);
    if !in_scope(&active) {
        return Vec::new();
    }
    b.members()
        .iter()
        .filter(|p| in_scope(p) && eligible.contains(p))
        .copied()
        .collect()
}

/// What the bar and the borders say, derived from the same inputs as [`targets`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Panes that receive now (eligible members).
    pub receiving: usize,
    /// Members that are paused (a prompt, ended, connecting).
    pub paused: Vec<PaneId>,
    /// Receivers not on screen because the shown tab is zoomed.
    pub hidden_by_zoom: usize,
    /// Receivers in tabs that are not shown.
    pub other_tabs: usize,
}

pub fn summary(
    b: &Broadcast,
    shown_tab: &[PaneId],
    zoomed: Option<PaneId>,
    eligible: &[PaneId],
) -> Summary {
    let mut s = Summary::default();
    for p in b.members() {
        if !eligible.contains(p) {
            s.paused.push(*p);
            continue;
        }
        s.receiving += 1;
        if !shown_tab.contains(p) {
            s.other_tabs += 1;
        } else if zoomed.is_some_and(|z| z != *p) {
            s.hidden_by_zoom += 1;
        }
    }
    s
}

/// The sentence in the bar.
pub fn bar_text(scope: Scope, s: &Summary) -> String {
    let n = s.receiving;
    let mut t = format!("Typing goes to {n} pane{}", if n == 1 { "" } else { "s" },);
    let mut notes = Vec::new();
    if scope == Scope::All {
        notes.push("all tabs".to_string());
    }
    if s.other_tabs > 0 {
        notes.push(format!("{} in other tabs", s.other_tabs));
    }
    if s.hidden_by_zoom > 0 {
        notes.push(format!("{} hidden by zoom", s.hidden_by_zoom));
    }
    if !s.paused.is_empty() {
        notes.push(format!("{} paused", s.paused.len()));
    }
    if !notes.is_empty() {
        t.push_str(" (");
        t.push_str(&notes.join(", "));
        t.push(')');
    }
    t
}

/// The border colour of a receiving pane (distinct from the accent of the active pane and the
/// attention colour of a waiting one).
pub const COLOUR: (u8, u8, u8) = (0xd9, 0x46, 0xef);

/// The paste question's text: said once for all receivers.
pub fn paste_question(lines: usize, panes: usize) -> String {
    format!(
        "Paste {lines} lines into {panes} panes? Each line is sent to every one of them, and a line break runs it."
    )
}

/// Is this paste worth asking about: several lines going to several panes.
pub fn paste_needs_question(text: &str, receivers: usize) -> bool {
    receivers > 1 && text.trim_end_matches(['\r', '\n']).contains(['\r', '\n'])
}

/// Number of lines a paste has (at least one).
pub fn paste_lines(text: &str) -> usize {
    text.trim_end_matches(['\r', '\n'])
        .split(['\r', '\n'])
        .count()
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: usize) -> Vec<PaneId> {
        (0..n).map(|_| PaneId::alloc()).collect()
    }

    fn on(scope: Scope, set: &[PaneId]) -> Broadcast {
        let mut b = Broadcast::default();
        assert_eq!(b.toggle(scope, 1, set, set), Toggled::Started(scope));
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
    fn a_pane_with_a_prompt_or_ended_does_not_receive() {
        let p = ids(3);
        let b = on(Scope::Tab, &p);
        let eligible = [p[0], p[2]];
        assert_eq!(targets(&b, &p, p[0], &eligible), vec![p[0], p[2]]);
    }

    #[test]
    fn a_key_typed_in_a_prompt_pane_goes_to_nobody_else() {
        let p = ids(3);
        let b = on(Scope::Tab, &p);
        // The active pane shows a prompt: not eligible.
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
        // A Tab set that still holds a pane of another tab (it should not, but the function
        // does not rely on that).
        let mut tab = Broadcast::default();
        tab.toggle(Scope::Tab, 1, &p, &p);
        assert_eq!(targets(&tab, shown, p[0], &p), vec![p[0], p[1]]);
        assert!(targets(&tab, shown, p[3], &p).is_empty());
    }

    #[test]
    fn it_needs_two_panes_to_start() {
        let p = ids(2);
        let mut b = Broadcast::default();
        assert_eq!(b.toggle(Scope::Tab, 1, &p[..1], &p), Toggled::NeedsTwoPanes);
        assert!(!b.is_on());
        assert_eq!(
            b.toggle(Scope::All, 1, &p[..1], &p),
            Toggled::Started(Scope::All)
        );
    }

    #[test]
    fn toggling_the_same_scope_stops_and_the_other_switches() {
        let p = ids(3);
        let mut b = Broadcast::default();
        b.toggle(Scope::Tab, 1, &p[..2], &p);
        assert_eq!(b.members(), &p[..2]);
        assert_eq!(
            b.toggle(Scope::All, 1, &p[..2], &p),
            Toggled::Started(Scope::All)
        );
        assert_eq!(b.members(), &p[..]);
        assert_eq!(b.toggle(Scope::All, 1, &p[..2], &p), Toggled::Stopped);
        assert!(!b.is_on() && b.members().is_empty());
    }

    #[test]
    fn closing_down_to_one_pane_ends_it_and_it_does_not_come_back() {
        let p = ids(3);
        let mut b = on(Scope::All, &p);
        b.pane_closed(p[0]);
        assert!(b.is_on());
        b.pane_closed(p[1]);
        assert!(!b.is_on());
        // A new pane (or any later change) does not revive it.
        b.shown_tab_changed(2, &p);
        assert!(!b.is_on());
        assert!(targets(&b, &p, p[2], &p).is_empty());
    }

    #[test]
    fn scope_tab_follows_the_shown_tab_and_ends_on_a_single_pane_tab() {
        let p = ids(5);
        let mut b = on(Scope::Tab, &p[..2]);
        b.shown_tab_changed(2, &p[2..5]);
        assert_eq!(b.members(), &p[2..5]);
        b.shown_tab_changed(3, &p[4..5]);
        assert!(!b.is_on());
        b.shown_tab_changed(4, &p);
        assert!(!b.is_on(), "once ended it stays ended");
    }

    #[test]
    fn a_new_pane_in_the_same_tab_does_not_join_scope_tab() {
        let p = ids(3);
        let mut b = on(Scope::Tab, &p[..2]);
        // The shown tab (id 1) now has a third pane: the set is not taken again.
        b.shown_tab_changed(1, &p);
        assert_eq!(b.members(), &p[..2]);
    }

    #[test]
    fn scope_all_ignores_tab_switches() {
        let p = ids(4);
        let mut b = on(Scope::All, &p);
        b.shown_tab_changed(9, &p[..1]);
        assert_eq!(b.members(), &p[..]);
    }

    #[test]
    fn a_pane_created_later_is_not_a_member() {
        let p = ids(3);
        let b = on(Scope::All, &p[..2]);
        assert!(!b.contains(p[2]));
        assert!(targets(&b, &p, p[2], &p).is_empty());
        assert_eq!(targets(&b, &p, p[0], &p), p[..2].to_vec());
    }

    #[test]
    fn duplicate_ids_are_one_member() {
        let p = ids(2);
        let mut b = Broadcast::default();
        let dup = [p[0], p[0]];
        assert_eq!(b.toggle(Scope::Tab, 1, &dup, &dup), Toggled::NeedsTwoPanes);
    }

    #[test]
    fn the_summary_counts_receivers_paused_hidden_and_other_tabs() {
        let p = ids(5);
        let b = on(Scope::All, &p);
        let shown = &p[..3];
        // p[1] paused; zoom on p[0] hides p[2]; p[3], p[4] are in another tab.
        let eligible = [p[0], p[2], p[3], p[4]];
        let s = summary(&b, shown, Some(p[0]), &eligible);
        assert_eq!(s.receiving, 4);
        assert_eq!(s.paused, vec![p[1]]);
        assert_eq!(s.hidden_by_zoom, 1);
        assert_eq!(s.other_tabs, 2);
        let t = bar_text(Scope::All, &s);
        assert!(t.starts_with("Typing goes to 4 panes"), "{t}");
        assert!(
            t.contains("1 hidden by zoom") && t.contains("2 in other tabs"),
            "{t}"
        );
        assert!(t.contains("1 paused") && t.contains("all tabs"), "{t}");
    }

    #[test]
    fn the_bar_says_one_pane_in_the_singular() {
        let s = Summary {
            receiving: 1,
            paused: vec![PaneId::alloc()],
            ..Summary::default()
        };
        assert_eq!(bar_text(Scope::Tab, &s), "Typing goes to 1 pane (1 paused)");
    }

    #[test]
    fn a_paste_asks_only_when_it_has_several_lines_and_several_receivers() {
        assert!(paste_needs_question("a\nb", 2));
        assert!(paste_needs_question("a\r\nb\r\n", 3));
        assert!(!paste_needs_question("a\nb", 1));
        assert!(!paste_needs_question("one line\n", 3));
        assert!(!paste_needs_question("one line", 3));
        assert_eq!(paste_lines("a\nb\nc\n"), 3);
        assert_eq!(paste_lines("a"), 1);
        assert!(paste_question(3, 4).contains("3 lines into 4 panes"));
    }
}
