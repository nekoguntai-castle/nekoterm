//! The left panel's window side: the icon rail and the views it picks, the files area (the
//! Server view, a remote browser for the host of the active SSH tab, and the This computer view,
//! a local browser; shown alone or together), and the keyboard rules around them. The decisions
//! are plain data in `left_panel.rs`.
//!
//! The remote browser is the Files pane's own view: a Files-mode `SshView` made through the
//! ordinary connect flow (`Placement::Dock`), so trust questions, the unlock queue, passwords,
//! reconnect, the transfer queue and its conflict dialog are the ones the pane has. It simply
//! lives here instead of in a tab's split tree. One exists per host and stays (with its listing
//! and transfers) while the user looks at other tabs.

use super::*;
use crate::files::local::{LocalEvent, LocalView};
use crate::files::{BarAction, BarState};
use crate::left_panel::{
    self, Arrange, Docking, FilesKey, Icon, Part, Remote, Side, Sides, Slot, View, Which, Zone,
};
use crate::ui::flex::LayoutExt;
use crate::ui::menu::{ContextMenu, MenuEvent, MenuItem};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::widgets::SegPick;
use gpui::{ClickEvent, Div};

/// A remote browser docked in the left panel.
pub(super) struct Dock {
    pub id: PaneId,
    /// The SSH terminal whose place this browser shows (`files_place`), with the file browser
    /// entity it was shown in (a browser made again after a retarget starts without an owner);
    /// None until it has shown one.
    pub owner: Option<(PaneId, gpui::EntityId)>,
    pub host: files_toggle::HostKey,
    pub state: PaneState,
}

/// Each SSH terminal's place in its host's docked Server view (`files_place`).
pub(super) type ServerPlaces =
    crate::files_place::Places<PaneId, files_toggle::HostKey, crate::files::Place>;

/// A confirmed terminal drag-and-drop upload waiting for a host's docked SFTP browser to open.
pub(super) struct PendingDropUpload {
    pub expected_dest: nekoterm_store::Destination,
    pub target_dir: Option<String>,
    pub paths: Vec<std::path::PathBuf>,
    /// The list it shows under: the Server list of the terminal it was dropped on.
    pub route: crate::transfer_strip::StripRoute,
}

/// Pure TOCTOU check run when the user answers `DropUploadDialog`, before touching any Files view,
/// docked browser, or terminal session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropTargetCheck {
    Ok,
    Closed,
    Disconnected,
    TargetChanged,
}

fn check_drop_target_valid<H: PartialEq, D: PartialEq>(
    pane_exists: bool,
    ssh_dead: bool,
    current_host: Option<&H>,
    confirmed_host: &H,
    current_dest: Option<&D>,
    confirmed_dest: &D,
) -> DropTargetCheck {
    if !pane_exists {
        return DropTargetCheck::Closed;
    }
    if ssh_dead {
        return DropTargetCheck::Disconnected;
    }
    match (current_host, current_dest) {
        (Some(h), Some(d)) if h == confirmed_host && d == confirmed_dest => DropTargetCheck::Ok,
        _ => DropTargetCheck::TargetChanged,
    }
}

/// Count dropped local paths that have a file name (excluding bare roots like `/` or `C:\`).
fn uploadable_drop_count(paths: &[std::path::PathBuf]) -> usize {
    paths.iter().filter(|p| p.file_name().is_some()).count()
}

/// Warning text when `TerminalView::paste_text` refuses a drop-paste (e.g. active in-band
/// transfer or ended session).
fn drop_paste_failure_warning(pasted: bool) -> Option<&'static str> {
    if pasted {
        None
    } else {
        Some("Could not paste dropped path(s) while the session is busy or ended.")
    }
}

/// Pure helper pruning orphaned host-keyed queues when no SSH pane remains for those hosts.
fn prune_orphaned_hosts<K: Eq + std::hash::Hash + Clone, V>(
    pending: &mut std::collections::HashMap<K, Vec<V>>,
    opening: &mut std::collections::HashMap<K, std::time::Instant>,
    present: &[K],
) -> usize {
    let orphaned: Vec<K> = pending
        .keys()
        .filter(|h| !present.contains(h))
        .cloned()
        .collect();
    let mut dropped = 0;
    for h in orphaned {
        if let Some(items) = pending.remove(&h) {
            dropped += items.len();
        }
        opening.remove(&h);
    }
    dropped
}

/// Said when a Server view is closed because it is for another place than the bookmark's now.
/// How long a "show the Server view when it is there" request lasts (a connection may wait on a
/// password or a trust question first).
const PENDING_FILES_FOR: std::time::Duration = std::time::Duration::from_secs(300);

const STALE_DOCK_WHY: &str = "This Server view is for another place than the bookmark now says: the bookmark was edited after it was opened.";

const DRAG_LEFT: u64 = 7001;
const DRAG_FILES: u64 = 7002;
const DRAG_RIGHT: u64 = 7003;
// 7004 is the right side's width grip (root.rs). The dividers between two places side by side:
const DRAG_LEFT_BESIDE: u64 = 7005;
const DRAG_RIGHT_BESIDE: u64 = 7006;
// The bottom dock: its stacked divider (a window too narrow for side by side), the one between
// its two places side by side, and its height grip (root.rs, by `BOTTOM_GRIP`).
const DRAG_BOTTOM: u64 = 7007;
const DRAG_BOTTOM_BESIDE: u64 = 7008;
pub(super) const DRAG_BOTTOM_GRIP: u64 = 7009;

/// A side's last plan and what it was made from (for the divider drags and nudges).
pub(super) type PlanCell = Rc<Cell<Option<(left_panel::DockInput, left_panel::DockPlan)>>>;

/// The payload of a rail icon (or a panel tab: its view's icon of one) dragged to dock its view,
/// or with the Files icon the file views as one place, somewhere.
#[derive(Clone, Copy, Debug)]
pub(super) struct RailDrag(pub Icon);

impl Root {
    // ------------------------------------------------------------ facts

    pub(super) fn dock_at(&self, host: &files_toggle::HostKey) -> Option<usize> {
        self.docks.iter().position(|d| &d.host == host)
    }

    /// What the docked browser at `i` is connected to (its own view's target).
    pub(super) fn dock_destination(
        &self,
        i: usize,
        cx: &gpui::App,
    ) -> Option<nekoterm_store::Destination> {
        match &self.docks.get(i)?.state.view {
            Pane::Ssh(v) => Some(v.read(cx).current_destination()),
            _ => None,
        }
    }

    /// The saved bookmarks the docked browsers belong to were read again: a dock whose bookmark
    /// now points to another host or port (`files_toggle::dock_outdated`) is closed, asking first
    /// while transfers run. It served the old place; a tab opened from the bookmark goes to the
    /// new one.
    pub(super) fn retire_outdated_docks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let reads: Vec<(files_toggle::HostKey, String, nekoterm_store::Destination)> = self
            .docks
            .iter()
            .enumerate()
            .filter_map(|(i, d)| match &d.host {
                files_toggle::HostKey::Bookmark(b) => {
                    Some((d.host.clone(), b.clone(), self.dock_destination(i, cx)?))
                }
                files_toggle::HostKey::Target { .. } => None,
            })
            .collect();
        if reads.is_empty() {
            return;
        }
        let svc = app::services(cx);
        app::bg_in(
            window,
            cx,
            move || {
                let st = svc.as_ref()?.store().clone();
                Some(
                    reads
                        .into_iter()
                        .filter_map(|(host, id, dock)| {
                            let b = st.get_bookmark(&id).ok()?;
                            matches!(b.session, nekoterm_store::model::Session::Ssh(_)).then(|| {
                                (
                                    host,
                                    dock,
                                    nekoterm_store::Destination::of_session(&b.session),
                                )
                            })
                        })
                        .collect::<Vec<_>>(),
                )
            },
            move |root: &mut Root, r, window, cx| {
                for (host, dock, stored) in r.unwrap_or_default() {
                    // Still the dock that was read for (it may have been closed or replaced).
                    let same = root
                        .dock_at(&host)
                        .and_then(|i| root.dock_destination(i, cx))
                        .is_some_and(|now| now == dock);
                    let outdated = same && files_toggle::dock_outdated(&dock, &stored);
                    // At most one question per dock, however often the bookmarks are read.
                    let asked = root.stale_dock_asked.contains(&host);
                    match files_toggle::stale_dock_step(outdated, asked) {
                        files_toggle::StaleDock::Ask => {
                            root.stale_dock_asked.insert(host.clone());
                            root.request_close_dock_for(
                                host,
                                Some(STALE_DOCK_WHY),
                                None,
                                window,
                                cx,
                            );
                        }
                        files_toggle::StaleDock::Wait => {}
                        files_toggle::StaleDock::Forget => {
                            root.stale_dock_asked.remove(&host);
                        }
                    }
                }
            },
        );
    }

    pub(super) fn dock_by_id(&self, id: PaneId) -> Option<usize> {
        self.docks.iter().position(|d| d.id == id)
    }

    /// The SSH view of the docked browser with this pane id.
    pub(super) fn dock_view(&self, id: PaneId) -> Option<Entity<SshView>> {
        self.dock_by_id(id)
            .and_then(|i| match &self.docks[i].state.view {
                Pane::Ssh(v) => Some(v.clone()),
                _ => None,
            })
    }

    /// The file browser of pane `id`, in the tabs or docked.
    pub(super) fn files_of_id(
        &self,
        id: PaneId,
        cx: &gpui::App,
    ) -> Option<Entity<crate::files::FilesView>> {
        self.ws.pane(id).and_then(|p| p.view.files(cx)).or_else(|| {
            self.dock_by_id(id)
                .and_then(|i| self.docks[i].state.view.files(cx))
        })
    }

    /// The host of the active pane when it is an SSH session (a Files pane counts as its host's),
    /// with the name to show for it.
    fn active_host(&self, cx: &gpui::App) -> Option<(files_toggle::HostKey, String)> {
        let (_, ps) = self.ws.active_pane()?;
        match &ps.view {
            Pane::Ssh(v) => Some((
                v.read(cx).host_key(),
                crate::ui::display::title_text(&ps.open_label, "this host"),
            )),
            _ => None,
        }
    }

    /// Where a side's body last painted: (x, y, width, height) in window coordinates.
    fn stack_cell(&self, side: Side) -> &Rc<Cell<Option<(f32, f32, f32, f32)>>> {
        match side {
            Side::Left => &self.left_stack,
            Side::Right => &self.right_stack,
            Side::Bottom => &self.bottom_stack,
        }
    }

    /// A side's last plan and what it was made from.
    fn plan_cell(&self, side: Side) -> &PlanCell {
        match side {
            Side::Left => &self.last_plan,
            Side::Right => &self.right_last_plan,
            Side::Bottom => &self.bottom_last_plan,
        }
    }

    /// The plan of `side` as it is now: from the size it last painted at and the current state,
    /// so a query made right after a change (before the next draw) never sees a stale layout.
    /// None before the side was first drawn, or when it shows nothing. Made as the next draw
    /// makes it: from the side's whole height (the stored input's lost that draw's tab rows),
    /// through `plan_with_tabs`.
    pub(super) fn side_plan(&self, side: Side) -> Option<left_panel::DockPlan> {
        let state = self.panel.side_state(side)?;
        let (mut inp, _) = self.plan_cell(side).get()?;
        if let Some((_, _, w, h)) = self.stack_cell(side).get() {
            inp.width = w;
            inp.height = h;
        }
        inp.state = state;
        inp.prefer_bookmarks = self.prefer_bookmarks;
        inp.active = self.files_active;
        Some(left_panel::plan_with_tabs(&inp).1)
    }

    /// Is `v` on screen (on a side, the sides open)? Not whether it is folded to a bar.
    pub(super) fn view_on_screen(&self, v: View) -> bool {
        // Along the bottom of a window too short to draw the dock: not on screen.
        self.sidebar_visible
            && self.panel.sides.shows(v)
            && (self.bottom_drawn() || self.panel.sides.side_of(v) != Some(Side::Bottom))
    }

    /// Is the files area (the Server view, This computer, or both, on either side) on screen?
    pub(super) fn dock_visible(&self) -> bool {
        self.view_on_screen(View::Files) || self.view_on_screen(View::LocalFiles)
    }

    /// The bookmark the active tab belongs to when that tab has ended or failed: what a sidebar
    /// "Connect" replaces (`Dest::ActiveIfDead`).
    fn active_ended_bookmark(&self, cx: &gpui::App) -> Option<String> {
        self.active_ended_pane(cx).and_then(|(_, b)| b)
    }

    /// Is the Server view (the docked remote browser) on screen, on either side?
    pub(super) fn server_visible(&self) -> bool {
        self.view_on_screen(View::Files)
    }

    /// Is `v`, a view that is not a browser, drawn on its side (not folded to a bar beside a
    /// files area in a side too short for both)?
    fn other_half_shown(&self, v: View) -> bool {
        // Drawn: a tab that is not active is on its side but not on screen.
        if !self.view_on_screen(v) {
            return false;
        }
        let Some(side) = self.panel.sides.side_of(v) else {
            return false;
        };
        self.side_plan(side).is_none_or(|p| p.bookmarks.is_shown())
    }

    /// Is the dedicated Quick Commands drawer currently shown (on either side)?
    pub(super) fn quick_drawer_shown(&self) -> bool {
        self.other_half_shown(View::QuickCommands)
    }

    /// Is the bookmark list or Recent list (rendered by `self.sidebar`) currently shown
    /// (not hidden and not collapsed to a bar)?
    pub(super) fn sidebar_view_shown(&self) -> bool {
        self.other_half_shown(View::Bookmarks) || self.other_half_shown(View::Recent)
    }

    /// Is the bookmark list (or Recent list) currently shown (not hidden and not collapsed to a bar)?
    pub(super) fn bookmarks_shown(&self) -> bool {
        self.sidebar_view_shown()
    }

    /// Is the docked History / Transfers panel currently shown and instantiated?
    pub(super) fn transfers_shown(&self) -> bool {
        self.other_half_shown(View::Transfers) && self.transfers_panel.is_some()
    }

    /// Which browsers are currently drawn, wherever they are docked: `(local_shown,
    /// remote_shown)`.
    pub(super) fn dock_shown_sides(&self) -> (bool, bool) {
        let drawn = |v: View, part: fn(&left_panel::DockPlan) -> Part| {
            self.view_on_screen(v)
                && self.panel.sides.side_of(v).is_some_and(|side| {
                    self.side_plan(side)
                        .is_none_or(|p| p.files.is_shown() && part(&p).is_shown())
                })
        };
        (
            drawn(View::LocalFiles, |p| p.local),
            drawn(View::Files, |p| p.remote),
        )
    }

    /// Index of the docked remote browser currently shown for the active tab, if any.
    pub(super) fn shown_remote_dock(&self, cx: &gpui::App) -> Option<usize> {
        let active = self.active_host(cx).map(|a| a.0);
        match left_panel::remote_for_iter(active.as_ref(), self.docks.iter().map(|d| &d.host)) {
            Remote::Shown(i) => Some(i),
            _ => None,
        }
    }

    fn dock_entry_has_focus(d: &Dock, window: &Window, cx: &gpui::App) -> bool {
        match &d.state.view {
            Pane::Ssh(v) => v
                .read(cx)
                .handles(cx)
                .iter()
                .any(|h| h.contains_focused(window, cx)),
            _ => false,
        }
    }

    /// The keyboard is inside a currently shown browser of the docked Files view (local or the
    /// active host's remote browser, a prompt in it, or a dialog field of it).
    pub(super) fn dock_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        let (show_local, show_remote) = self.dock_shown_sides();
        let in_local = show_local
            && self.local.as_ref().is_some_and(|(l, _)| {
                l.read(cx)
                    .handles(cx)
                    .iter()
                    .any(|h| h.contains_focused(window, cx))
            });
        let in_remote = show_remote
            && self
                .shown_remote_dock(cx)
                .is_some_and(|i| Self::dock_entry_has_focus(&self.docks[i], window, cx));
        in_local || in_remote
    }

    // ------------------------------------------------------------ state

    pub(super) fn load_panel(
        &mut self,
        settings: &AppSettings,
        read_gen: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let f = |k: &str| settings.extra.get(k).and_then(|v| v.as_f64());
        // Every settings write (the panel's own included) reloads the settings. A read that
        // started before the panel's last write landed is older than the panel's own state and
        // is dropped (it put an old Show mode back); a newer one (an import) applies.
        // Both sides' stored widths first: the sync below compares and restores widths, and
        // must never see the right side's old width beside the left side's new one.
        if let Some(w) = settings
            .extra
            .get(left_panel::keys::RIGHT_WIDTH)
            .and_then(|v| v.as_f64())
            .and_then(left_panel::stored_side_width)
        {
            self.right_width = w;
        }
        // The bottom dock's height as the user set it (fitted to the window when drawn); a read
        // older than its own last write (or while one is in flight) is not taken.
        if let Some(h) =
            f(left_panel::keys::BOTTOM_HEIGHT).and_then(left_panel::stored_bottom_height)
            && crate::files_follow::reload_applies(
                read_gen,
                self.bottom_written_gen,
                self.bottom_pending_writes,
            )
            && (h - self.bottom_height).abs() > 0.5
        {
            self.bottom_height = h;
            self.resize_all(window, cx);
        }
        self.panel_reads(settings, read_gen, window, cx);
        // The follow switch is a plain key; a read that lands while its own save is in flight
        // could be older than the choice, so it waits.
        if crate::files_follow::reload_applies(
            read_gen,
            self.follow_written_gen,
            self.follow_pending_writes,
        ) {
            let on = settings
                .extra
                .get(left_panel::keys::FOLLOW)
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if on != self.follow_terminal {
                self.follow_terminal = on;
                self.follow.forget_looks();
            }
        }
        self.ensure_local(window, cx);
    }

    /// The app-wide panel state in a settings read (`read_gen`: the generation it started at),
    /// offered to its owners for every read the runtime takes, changed or not (one that brings
    /// nothing new still tells the panel's hub that its write is on disk): the layout and its
    /// memory (`window_hub::panel_on_read`), the views in windows (`view_window::on_settings`)
    /// and the toolbar's place (`rail_window`). Each owner takes the read only when it is newer
    /// than what it holds; this window then follows them, never the read itself.
    pub(super) fn panel_reads(
        &mut self,
        settings: &AppSettings,
        read_gen: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let s = |k: &str| {
            settings
                .extra
                .get(k)
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        let f = |k: &str| settings.extra.get(k).and_then(|v| v.as_f64());
        // The views in windows on disk; the panel is read with the list in memory while that one
        // is not written yet (`view_window::list_for_read`), so a panel reload that lands before
        // the list write never strips a view just docked, nor keeps one just put in a window.
        let disk_list = s(left_panel::keys::VIEW_WINDOWS)
            .as_deref()
            .map_or(left_panel::Floats::NONE, left_panel::Floats::parse_list);
        let in_memory = crate::view_window::list_for_read(disk_list, cx);
        let stored = Docking::from_settings_using(s, f, |_| in_memory);
        let floats_before = self.panel.floats;
        // The layout and the memory saved with it (`ui.panel_memory`: what the Files icon hid,
        // the views the user closed, the widths before a pair widened a side) go to the app's
        // one value (`window_hub::panel_on_read`), which takes them only when the read is newer
        // than what it holds; this window then follows that value, never the read itself.
        let memory = s(left_panel::keys::MEMORY)
            .as_deref()
            .and_then(|w| left_panel::PanelMemory::parse(w, stored.sides));
        crate::window_hub::panel_on_read(stored, memory, read_gen, cx);
        self.panel_follow(window, cx);
        // A layout of the old Remote / Local / Both switch was just moved to the two browser
        // views: write it back now, which removes the old key, so the next start does not move a
        // later choice again.
        if Docking::needs_migration_write(|k| settings.extra.contains_key(k)) {
            crate::window_hub::panel_write_again(cx);
        }
        // The views in their own windows: the list read goes to the app-wide state, which takes
        // it only when it is newer than what it holds (`view_window::FloatsState::on_read`); this
        // window's copy is then set from that state, never from the read itself.
        let stored_bounds = s(left_panel::keys::VIEW_WINDOW_BOUNDS)
            .as_deref()
            .map(crate::view_window::Remembered::parse)
            .unwrap_or_default();
        crate::view_window::on_bounds_settings(stored_bounds, read_gen, cx);
        crate::view_window::on_settings(disk_list, read_gen, cx);
        self.mirror_floats(floats_before, window, cx);
        // Where the toolbar is: the same, one app-wide value written on its own
        // (`rail_window`); this window's copy is set from it, never from the read itself. A word
        // that is not a place is the left edge.
        let stored_place = s(crate::rail_place::keys::PLACE).as_deref().map_or_else(
            crate::rail_place::Place::default,
            crate::rail_place::Place::parse,
        );
        // Where its window was: the same (a newer read, an import, replaces it).
        let stored_origin = s(crate::rail_place::keys::WINDOW_BOUNDS)
            .as_deref()
            .and_then(crate::rail_place::parse_origin);
        crate::rail_window::on_origin_settings(stored_origin, read_gen, cx);
        crate::rail_window::on_settings(stored_place, read_gen, cx);
        let now = crate::rail_window::place(cx);
        self.rail_moved(now, window, cx);
    }

    /// Follow the app's panel value (`window_hub::panel`, decision 1: one layout for the app,
    /// every window follows it) when this window's copy is of another version or was never set:
    /// the sides the user chose, the dividers and the memory are the app's; views this window
    /// shows for now stay while the chosen sides are the same (`left_panel::mirror`), and the
    /// memory records them in this window's overlay only (`panel_shown`), never in the base.
    /// Views in their own windows are this window's copy of their own list (`mirror_floats`
    /// keeps it).
    pub(crate) fn panel_follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((v, version)) = crate::window_hub::panel(cx) else {
            return;
        };
        if self.panel_loaded && version == self.panel_seen {
            return;
        }
        // The overlay this window had (what it shows for now over the value it knew).
        let old = (self.panel_base, self.panel_shown);
        let floats = self.panel.floats;
        let stored = Docking {
            floats,
            sides: floats.strip(v.layout.sides),
            ..v.layout
        };
        let current = self.panel_loaded.then_some((self.panel, self.panel_saved));
        let (state, saved) = left_panel::mirror(current, stored);
        // The way back is the app's (`PanelMemory::quick`), forgotten by the hub for another layout.
        self.quick_drawer_prev_mode = v.memory.quick;
        self.widened = v.memory.widened;
        self.panel = state;
        self.panel_saved = saved;
        self.panel_loaded = true;
        self.panel_seen = version;
        // The base: the value as this window draws it with nothing shown for now.
        self.view_last = v.memory.last.record(saved);
        self.panel_base = self.app_panel();
        if state.sides == saved {
            self.panel_shown = self.panel_base;
            // Read, not chosen: a narrow window is not announced.
            self.sync_widths(false, window, cx);
        } else {
            // The views shown for now stay (`mirror`), and so does what they did to the memory
            // (what they hid, the widths they took): the overlay is moved onto the new value part
            // by part, as a write is (`AppPanel::rebase`), never derived again from it (the value
            // never held what the overlay hid). Then recorded as shown, with its widths.
            let (old_base, old_shown) = old;
            let moved = self.panel_base.rebase(old_base, old_shown).memory;
            self.for_now(
                false,
                |r| {
                    r.view_last = moved.last.record(r.panel.sides);
                    r.widened = moved.widened;
                    r.quick_drawer_prev_mode = moved.quick;
                },
                window,
                cx,
            );
        }
        self.clear_stale_sidebar_open_flags(window, cx);
        self.ensure_local(window, cx);
        cx.notify();
    }

    /// Clear temporary sidebar-open flags when their view is no longer shown on any docked side,
    /// re-applying sidebar visibility if either flag changed.
    fn clear_stale_sidebar_open_flags(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;
        if self.quick_drawer_opened_sidebar && !self.panel.sides.shows(View::QuickCommands) {
            self.quick_drawer_opened_sidebar = false;
            changed = true;
        }
        if self.files_reveal_opened_sidebar && !self.panel.sides.shows(View::Files) {
            self.files_reveal_opened_sidebar = false;
            changed = true;
        }
        if changed {
            self.apply_sidebar_shown(window, cx);
        }
    }

    /// Do again what the user did to the sides before the first read (`panel_or_later`), once
    /// all of that read is applied (`Root::apply_settings` calls it last: the panel value, the
    /// views in their own windows, the toolbar's place and whether the panel is shown), so each
    /// action acts on the window as the user saved it. Nothing before the panel is read.
    pub(super) fn replay_panel_early(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.panel_loaded {
            return;
        }
        for op in std::mem::take(&mut self.panel_early) {
            op(self, window, cx);
        }
    }

    /// While the store still opens (the window drawn, the panel value not read yet), what the
    /// user does to the sides is kept as the action (`op`) and done again once the first read is
    /// applied (`replay_panel_early`): it acts on the layout the user saved, never on the default one shown
    /// until then. True when it was kept (the caller does nothing now). At most
    /// `left_panel::PANEL_EARLY_MAX` are kept; later ones are dropped. A window whose store is
    /// open (or failed to open: nothing is drawn but the error) never waits.
    pub(super) fn panel_or_later(
        &mut self,
        op: impl FnOnce(&mut Root, &mut Window, &mut Context<Root>) + 'static,
    ) -> bool {
        if self.panel_loaded || !matches!(self.phase, super::Phase::Opening) {
            return false;
        }
        if self.panel_early.len() < left_panel::PANEL_EARLY_MAX {
            self.panel_early.push(Box::new(op));
        }
        true
    }

    /// This window's copy of the app's panel value: the sides the user chose (`panel_saved`:
    /// transient reveals never become the saved choice), the dividers and the memory.
    pub(super) fn app_panel(&self) -> left_panel::AppPanel {
        let mut layout = self.panel.with_pair_of(self.panel_saved);
        layout.sides = self.panel_saved;
        left_panel::AppPanel::new(
            layout,
            left_panel::PanelMemory {
                last: self.view_last,
                widened: self.widened,
                quick: self.quick_drawer_prev_mode,
            },
        )
    }

    /// Send this window's change of the panel to the app's value (`window_hub::panel_change`:
    /// applied as a change to what the app holds, saved by its one writer with `widths`, the
    /// sides' widths to save with it; the other windows follow). While views are shown for now
    /// the change is made from what this window shows (`panel_shown`): only what the user did is
    /// sent, the overlay stays this window's. Once no view is shown for now (the user made them
    /// the saved choice, or put the sides back) the overlay is committed as a whole: the change is
    /// made from the base, with the memory records the overlay caused and both sides' widths.
    /// Held while a change for now is under way (`for_now`). This window's copy is the value
    /// from then on when nothing else changed it meanwhile; otherwise it follows on a later turn.
    pub(crate) fn send_panel(&mut self, widths: [Option<f32>; 2], cx: &mut Context<Self>) {
        if self.panel_holding {
            return;
        }
        let after = self.app_panel();
        let overlay = self.panel_shown != self.panel_base;
        let committed = self.panel.sides == self.panel_saved;
        if committed {
            let widths = if overlay {
                let min = left_panel::MIN_SIDE_WIDTH;
                [
                    Some(self.sidebar_width.max(min)),
                    Some(self.right_width.max(min)),
                ]
            } else {
                widths
            };
            crate::window_hub::panel_change(self.panel_base, after, widths, cx);
            self.panel_base = after;
        } else {
            crate::window_hub::panel_change(self.panel_shown, after, widths, cx);
            self.panel_base = self.panel_base.rebase(self.panel_shown, after);
        }
        // Sent: nothing of it is sent again.
        self.panel_shown = after;
        if let Some((v, version)) = crate::window_hub::panel(cx)
            && v == after
        {
            self.panel_seen = version;
        }
    }

    /// A change this window makes only for now (a view shown for a drop or a shortcut): `f`
    /// and the widths that go with it (`sync_widths`, `announce`) make the overlay over the
    /// app's value (`panel_shown`); nothing of it is sent, the base is not touched.
    fn for_now(
        &mut self,
        announce: bool,
        f: impl FnOnce(&mut Self),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.panel_holding = true;
        f(self);
        self.sync_widths(announce, window, cx);
        self.panel_holding = false;
        self.panel_shown = self.app_panel();
    }

    /// Save the panel state: this window's change goes to the app's one value
    /// ([`Root::send_panel`]), whose writer saves every key of both sides, the memory and the
    /// retired keys' removal in one settings update.
    fn save_panel(&mut self, cx: &mut Context<Self>) {
        // The saved layout holds the browser pair: how it sits is the pair's preference.
        self.panel = self.panel.with_pair_of(self.panel_saved);
        self.send_panel([None, None], cx);
    }

    pub(super) fn ensure_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.local.is_some() || !self.view_present(View::LocalFiles) {
            return;
        }
        // Its subscription is bound to this root's own window, never to a view window (it would
        // end with that window).
        if self.foreign(window) {
            self.in_own_window(false, cx, |r, window, cx| r.ensure_local(window, cx));
            return;
        }
        let view = cx.new(LocalView::new);
        let sub = cx.subscribe_in(&view, window, |this, _v, ev, window, cx| match ev {
            LocalEvent::App(r) => this.handle_request(r.clone(), None, window, cx),
            LocalEvent::Leave => this.leave_browser(View::LocalFiles, window, cx),
            LocalEvent::Menu(m) => {
                this.open_files_menu(m.clone(), Some(View::LocalFiles), window, cx)
            }
        });
        self.local = Some((view, sub));
    }

    /// Update the Quick Commands drawer with the active pane's bookmark id and title.
    pub(super) fn sync_quick_drawer_bookmark(&self, cx: &mut Context<Self>) {
        let (id, title) = match self.ws.active_pane() {
            Some((_, ps)) => {
                let id = ps.live_bookmark_id(cx).map(str::to_string);
                let title = id
                    .as_ref()
                    .map(|_| crate::ui::display::title_text(&ps.open_label, "this host"));
                (id, title)
            }
            None => (None, None),
        };
        if self
            .quick_drawer
            .read(cx)
            .matches_active_bookmark(id.as_deref(), title.as_deref())
        {
            return;
        }
        self.quick_drawer
            .update(cx, |q, cx| q.set_active_bookmark(id, title, cx));
    }

    /// Toggle the Quick Commands drawer in the left panel (`left_panel::quick_toggle` decides:
    /// in a pair it only leaves the pair; alone it goes back to what it replaced; with the panel
    /// collapsed and the drawer in the saved mode, the panel opens as it was).
    pub(super) fn toggle_quick_commands(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Before the first read: done again on the layout read (`panel_or_later`).
        if self.panel_or_later(move |r, w, cx| r.toggle_quick_commands(w, cx)) {
            return;
        }
        // In its own window: the shortcut brings that window up.
        if self.bring_up_view_window(View::QuickCommands, cx) {
            return;
        }
        // What is saved comes from the saved sides only (`quick_saved_after_toggle`): a view on
        // screen for the moment is never saved, on either side.
        let saved = left_panel::quick_saved_after_toggle(
            self.rail_state(),
            self.panel_saved,
            self.quick_drawer_prev_mode,
        );
        let (next, prev) = left_panel::quick_toggle(
            self.rail_state(),
            self.panel_saved,
            self.quick_drawer_prev_mode,
        );
        self.quick_drawer_prev_mode = prev;
        if self.quick_drawer_shown() {
            let had_left_focus = self.left_has_focus(window, cx);
            self.panel.sides = next.sides;
            // The pick made before the drawer, not a transient reveal that is on screen.
            self.panel_saved = saved;
            // Before the widths are synced: what they save carries it.
            self.view_last = next.last;
            self.sync_widths(true, window, cx);
            self.save_panel(cx);
            let opened_for_drawer = std::mem::take(&mut self.quick_drawer_opened_sidebar);
            // `!next.open`: the drawer was the only view on screen (the sides collapse).
            if self.sidebar_forced || !next.open {
                self.set_sidebar_visible(false, window, cx);
            } else if opened_for_drawer {
                self.apply_sidebar_shown(window, cx);
            }
            if had_left_focus || !self.left_has_focus(window, cx) {
                self.intent = Some(Intent::ActivePane);
            }
            self.sync_focus(window, cx);
            cx.notify();
            return;
        }
        if !self.sidebar_visible {
            self.quick_drawer_opened_sidebar = true;
            self.apply_sidebar_shown(window, cx);
        }
        self.show_sides(next.sides, saved, true, window, cx);
        // What `quick_toggle` decided the drawer replaces stands; saved again when `show_sides`
        // had put another value in the app's memory.
        let stored = std::mem::replace(&mut self.quick_drawer_prev_mode, prev);
        if stored != prev {
            self.send_panel([None, None], cx);
        }
        self.intent = Some(Intent::Sidebar);
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// What the two sides show, as the user chose it (saved; the tests' way in).
    #[cfg(all(test, not(windows)))]
    pub(super) fn set_sides(&mut self, sides: Sides, window: &mut Window, cx: &mut Context<Self>) {
        self.set_sides_inner(sides, true, window, cx);
    }

    fn set_sides_inner(
        &mut self,
        sides: Sides,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_sides(sides, sides, save, window, cx);
    }

    /// Show `sides` and save `saved` (the same, except where a view on screen for the moment
    /// must not become the user's choice).
    fn show_sides(
        &mut self,
        sides: Sides,
        saved: Sides,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_sides_with(sides, saved, save, None, window, cx);
    }

    /// [`Root::show_sides`] with where the views were remembered decided by the caller (`last`:
    /// a placement on purpose, [`left_panel::LastSides::placed`]) instead of merged from the
    /// change. Either way the final value is what the saves below write (the widths' and the
    /// panel's), so the disk never keeps what the window dropped.
    fn show_sides_with(
        &mut self,
        sides: Sides,
        saved: Sides,
        save: bool,
        last: Option<left_panel::LastSides>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_in_left = self.left_has_focus(window, cx);
        let changed = self.panel_saved != saved;
        // What the drawer's side goes back to when the drawer alone is toggled off
        // (`left_panel::quick_toggle`).
        let qc = View::QuickCommands;
        if !sides.shows(qc) {
            // From the saved layout, never from the sides on screen: a view shown for now is not
            // what the drawer replaced, and the value goes to the app's memory.
            self.quick_drawer_prev_mode =
                left_panel::QuickBack::hidden_from(saved, self.view_last.get(qc));
        } else if !self.panel_saved.shows(qc) {
            // The saved choice, not a transient reveal that happens to be showing; a saved layout
            // that already holds the drawer is not what it replaces, so the value stays. Collapsed
            // sides open with the drawer alone: its side showed nothing.
            let side = sides.side_of(qc).unwrap_or_default();
            self.quick_drawer_prev_mode = if self.sidebar_visible {
                left_panel::QuickBack::of(self.panel_saved.get(side))
            } else {
                left_panel::QuickBack::Empty
            };
        }
        // File views this takes off the sides are remembered where they were, for the Files
        // icon to bring back (`LastSides::moved`).
        let before = self.panel.sides;
        self.panel.sides = sides;
        self.panel_saved = saved;
        // Before the widths are synced: what they save carries it.
        let last_before = self.view_last;
        self.view_last =
            last.unwrap_or_else(|| self.view_last.moved(before, sides, self.panel.floats));
        self.sync_widths(true, window, cx);
        // A view that comes onto a side leaves its own window: never in both places. The
        // app-wide list changes first, so the panel save below (which leaves the views in windows
        // off the sides) keeps the view just docked.
        let floats_before = self.panel.floats;
        self.panel.floats = floats_before.off(sides).off(saved);
        self.floats_changed(floats_before, window, cx);
        if left_panel::show_sides_saves(save, changed, self.view_last != last_before) {
            self.save_panel(cx);
        }
        if !sides.shows(qc) && self.quick_drawer_opened_sidebar {
            self.quick_drawer_opened_sidebar = false;
            self.set_sidebar_visible(true, window, cx);
        } else if !sides.shows(View::Files) && self.files_reveal_opened_sidebar {
            self.files_reveal_opened_sidebar = false;
            self.set_sidebar_visible(true, window, cx);
        } else if !self.sidebar_visible {
            self.set_sidebar_visible(true, window, cx);
        }
        self.ensure_local(window, cx);
        // Choosing Server for an SSH tab is a request for its files: connect now (the one place
        // that opens a connection by itself; following tab switches never does).
        if sides.shows(View::Files) {
            self.open_dock_for_active(window, cx);
        }
        if sides.shows(qc) {
            self.sync_quick_drawer_bookmark(cx);
            self.quick_drawer.update(cx, |q, cx| q.reload(cx));
        }
        // The keyboard cannot stay in a view that is no longer drawn.
        if was_in_left && !self.left_has_focus(window, cx) {
            self.intent = Some(Intent::ActivePane);
        }
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// "Show local files" on the Server view of a tab that is not SSH: This computer takes the
    /// Server view's place (as the old switch's Local did).
    /// In its own window, This computer takes that window (`left_panel::local_instead`).
    pub(super) fn show_local_instead(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.foreign(window) {
            self.in_own_window(false, cx, |r, window, cx| r.show_local_instead(window, cx));
            return;
        }
        let s = self.rail_state();
        let next = left_panel::local_instead(s);
        if next == s {
            return;
        }
        // A placement on purpose: recorded as decided (`LastSides::placed`).
        self.apply_rail(next, window, cx);
    }

    /// Is `v` anywhere: on a side, or in its own window?
    pub(super) fn view_present(&self, v: View) -> bool {
        self.rail_state().present(v)
    }

    /// Bookmark shortcuts need the list on screen: add it to the panel when it is hidden.
    pub(super) fn ensure_bookmarks_visible(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Before the first read: done again on the layout read (`panel_or_later`).
        if self.panel_or_later(move |r, w, cx| r.ensure_bookmarks_visible(w, cx)) {
            return;
        }
        // In a panel too short for both, Both shows the bookmarks only as a bar: ask for the list
        // itself, or the shortcut would put the keyboard in a field that is not drawn.
        if !self.prefer_bookmarks {
            self.prefer_bookmarks = true;
            cx.notify();
        }
        // The list in its own window: that window comes up instead. The shortcut's keyboard
        // target (the list's search) is not moved into that window.
        if self.bring_up_view_window(View::Bookmarks, cx) {
            return;
        }
        if let Some((side, mode)) =
            left_panel::with_bookmarks(self.panel.sides, self.view_last.get(View::Bookmarks))
        {
            // For now only: the user's saved choice (`panel_saved`) is not touched. A file
            // place that gives way to the list is remembered for the Files icon.
            let before = self.panel.sides;
            self.for_now(
                true,
                |r| {
                    r.panel.sides = r.panel.sides.put(side, mode);
                    r.view_last = r.view_last.moved(before, r.panel.sides, r.panel.floats);
                },
                window,
                cx,
            );
            if !self.sidebar_visible {
                self.set_sidebar_visible(true, window, cx);
            }
            self.ensure_local(window, cx);
            cx.notify();
        }
    }

    // ------------------------------------------------------------ the remote browser

    /// Release an in-flight `dock_opening` slot and drop any queued terminal-drop uploads waiting
    /// on that connection, notifying the user once.
    pub(super) fn cancel_dock_opening(
        &mut self,
        host: &files_toggle::HostKey,
        cx: &mut Context<Self>,
    ) {
        self.dock_opening.remove(host);
        if let Some(pending) = self.pending_drop_uploads.remove(host)
            && !pending.is_empty()
        {
            self.toast(
                ToastLevel::Warning,
                "Could not open the file transfer connection; queued upload was cancelled.".into(),
                cx,
            );
        }
    }

    /// Open the docked browser for the active SSH pane's host, unless there is one already.
    pub(super) fn open_dock_for_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, _)) = self.ws.active_pane() else {
            return;
        };
        self.open_dock_for_pane(id, window, cx);
    }

    /// Open the docked browser for SSH pane `pane_id`'s host, unless one already exists or is
    /// currently opening.
    pub(super) fn open_dock_for_pane(
        &mut self,
        pane_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Connecting may ask questions (dialogs) and makes the browser's subscriptions: in this
        // root's own window, not the view window the request came from.
        if self.foreign(window) {
            self.in_own_window(false, cx, move |r, window, cx| {
                r.open_dock_for_pane(pane_id, window, cx)
            });
            return;
        }
        let (host, pane_dest) = match self.ws.pane(pane_id).map(|p| &p.view) {
            Some(Pane::Ssh(v)) => (v.read(cx).host_key(), v.read(cx).current_destination()),
            _ => return,
        };
        // A dock found by the bookmark's id that is connected somewhere else (the bookmark was
        // edited after it opened) is not this tab's Server view: it is closed (asking first
        // while transfers run), never shared.
        if let Some(i) = self.dock_at(&host)
            && let Some(dock_dest) = self.dock_destination(i, cx)
            && !files_toggle::dock_serves(&dock_dest, &pane_dest)
        {
            self.request_close_dock_for(host, Some(STALE_DOCK_WHY), Some(pane_id), window, cx);
            return;
        }
        let opening_for = self.dock_opening.get(&host).map(|t| t.elapsed());
        let Some(ps) = self.ws.pane(pane_id) else {
            return;
        };
        let Pane::Ssh(v) = &ps.view else {
            return;
        };
        if !left_panel::may_open_dock(self.dock_at(&host).is_some(), opening_for) {
            return;
        }
        self.dock_opening
            .insert(host.clone(), std::time::Instant::now());
        let (bookmark, overrides, view) = (
            v.read(cx).bookmark_id().map(str::to_string),
            ps.layers.clone(),
            v.clone(),
        );
        match bookmark {
            Some(b) => self.connect_bookmark(b, Dest::Files(Placement::Dock), window, cx),
            None => {
                // A quick-connect pane has no bookmark: its own options (no saved secrets) again.
                let start = view
                    .read(cx)
                    .start_for_files(self.settings.ssh_connection_sharing);
                if self
                    .open_ssh_at(
                        start,
                        SavedSecrets::default(),
                        overrides,
                        None,
                        Placement::Dock,
                        window,
                        cx,
                    )
                    .is_none()
                {
                    self.cancel_dock_opening(&host, cx);
                }
            }
        }
    }

    /// A Files-mode view was made for the dock (`push_tab` with `Placement::Dock`). A browser for
    /// the same host that is already there is closed (its transfers are cancelled).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn install_dock(
        &mut self,
        id: PaneId,
        view: Pane,
        title: String,
        opened_from: OpenedFrom,
        layers: Layers,
        log: LogMeta,
        sub: Subscription,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Pane::Ssh(v) = &view else {
            return false;
        };
        let host = v.read(cx).host_key();
        let focus_after = matches!(
            &self.focus_dock_for,
            Some((h, at)) if *h == host && at.elapsed() < PENDING_FILES_FOR
        );
        let ssh_entity = v.clone();
        self.dock_opening.remove(&host);
        let queued = self.pending_drop_uploads.remove(&host).unwrap_or_default();
        // If every SSH pane for this host closed while the dock was opening, do not install an
        // orphaned docked browser and drop any queued uploads with a warning.
        let host_still_open = self.ws.panes().any(|(_, p)| match &p.view {
            Pane::Ssh(pane_ssh) => pane_ssh.read(cx).host_key() == host,
            _ => false,
        });
        if !host_still_open {
            if !queued.is_empty() {
                self.toast(
                    ToastLevel::Warning,
                    "The SSH pane closed before the queued upload could start.".into(),
                    cx,
                );
            }
            return false;
        }
        // A second opening that finished after the first one is dropped, not put in its place:
        // the first may be showing a prompt the user is answering.
        if let Some(existing_idx) = self.dock_at(&host) {
            if !queued.is_empty()
                && let Pane::Ssh(existing_ssh) = &self.docks[existing_idx].state.view
            {
                let existing_ssh = existing_ssh.clone();
                existing_ssh.update(cx, |s, cx| {
                    for item in queued {
                        let _ = s.queue_drop_upload(
                            item.expected_dest,
                            item.target_dir,
                            item.paths,
                            item.route,
                            cx,
                        );
                    }
                });
            }
            return false;
        }
        let private = host_is_private(&host);
        let state = PaneState {
            view,
            title: title.clone(),
            osc: String::new(),
            opened_from,
            fingerprint: None,
            layers,
            log,
            private,
            quick_text: None,
            open_label: title,
            activity: Default::default(),
            history_target: None,
            broadcast_opt_out: false,
            origin: LocalOrigin::DefaultShell,
            _sub: Some(sub),
        };
        self.docks.push(Dock {
            id,
            owner: None,
            host,
            state,
        });
        self.sync_share_roster(cx);
        self.sync_files_prod_locks(cx);
        // Not cleared yet: a dialog that closes after the install (the vault's unlock, a trust
        // question) gives the keyboard back to the terminal; the login that follows
        // (`SshEvent::Established`) puts it in the browser again and ends the request.
        if focus_after {
            self.focus_dock(window, cx);
        }
        if !queued.is_empty() {
            ssh_entity.update(cx, |s, cx| {
                for item in queued {
                    let _ = s.queue_drop_upload(
                        item.expected_dest,
                        item.target_dir,
                        item.paths,
                        item.route,
                        cx,
                    );
                }
            });
        }
        cx.notify();
        true
    }

    // ------------------------------------------------------------ terminal file drop (SSH)

    /// Reveal the remote Files view in the left panel transiently without altering saved mode,
    /// side, or sidebar visibility preferences and without stealing keyboard focus from the active
    /// terminal.
    pub(super) fn reveal_dock_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Before the first read: done again on the layout read (`panel_or_later`).
        if self.panel_or_later(move |r, w, cx| r.reveal_dock_files(w, cx)) {
            return;
        }
        let before = self.panel.sides;
        let (next_panel, prefer_bookmarks, opened_sidebar) = left_panel::reveal_dock_files_state(
            self.panel,
            self.view_last.get(View::Files),
            self.sidebar_visible,
            self.files_reveal_opened_sidebar,
        );
        // Recorded like any other change of the sides, so Server is never remembered hidden while
        // it is docked (in this window only: it is shown for now).
        self.for_now(
            true,
            |r| {
                r.panel = next_panel;
                r.view_last = r.view_last.moved(before, r.panel.sides, r.panel.floats);
            },
            window,
            cx,
        );
        self.prefer_bookmarks = prefer_bookmarks;
        if opened_sidebar != self.files_reveal_opened_sidebar {
            self.files_reveal_opened_sidebar = opened_sidebar;
            self.apply_sidebar_shown(window, cx);
        }
        self.ensure_local(window, cx);
        cx.notify();
    }

    /// Find an existing non-dead Files-mode `SshView` for `host` (either in a tab pane or docked),
    /// preferring one whose SFTP session is already connected. Returns `(view, is_docked)`.
    fn find_live_files_ssh_for_host(
        &self,
        pane_id: PaneId,
        host: &files_toggle::HostKey,
        cx: &gpui::App,
    ) -> Option<(Entity<SshView>, bool)> {
        let mut fallback: Option<(Entity<SshView>, bool)> = None;
        let consider = |v: &Entity<SshView>,
                        is_docked: bool,
                        fallback: &mut Option<(Entity<SshView>, bool)>|
         -> Option<(Entity<SshView>, bool)> {
            let ssh = v.read(cx);
            if !ssh.is_files() || &ssh.host_key() != host || ssh.is_failed_or_ended() {
                return None;
            }
            if ssh.files_view().is_some_and(|f| f.read(cx).is_connected()) {
                return Some((v.clone(), is_docked));
            }
            if fallback.is_none() {
                *fallback = Some((v.clone(), is_docked));
            }
            None
        };

        // 1. Files panes in the same tab as the drop target.
        if let Some(tab) = self.ws.tab_index_of(pane_id) {
            for (_, ps) in self.ws.panes_of(tab) {
                if let Pane::Ssh(v) = &ps.view
                    && let Some(found) = consider(v, false, &mut fallback)
                {
                    return Some(found);
                }
            }
        }
        // 2. Docked browser for this host.
        if let Some(i) = self.dock_at(host)
            && let Pane::Ssh(v) = &self.docks[i].state.view
            && let Some(found) = consider(v, true, &mut fallback)
        {
            return Some(found);
        }
        // 3. Files panes in any other tab.
        for (_, ps) in self.ws.panes() {
            if let Pane::Ssh(v) = &ps.view
                && let Some(found) = consider(v, false, &mut fallback)
            {
                return Some(found);
            }
        }
        fallback
    }

    /// Current remote folder of any open `FilesView` for `host`, if known.
    fn open_files_cwd_for_host(
        &self,
        pane_id: PaneId,
        host: &files_toggle::HostKey,
        cx: &gpui::App,
    ) -> Option<String> {
        let (ssh, _) = self.find_live_files_ssh_for_host(pane_id, host, cx)?;
        let files = ssh.read(cx).files_view()?;
        files.read(cx).cwd_str().map(str::to_string)
    }
    /// The host of the SSH session whose Files view is `origin` (in a tab or docked).
    fn host_of_files_view(
        &self,
        origin: &gpui::WeakEntity<crate::files::FilesView>,
        cx: &gpui::App,
    ) -> Option<files_toggle::HostKey> {
        let origin = origin.upgrade()?;
        let in_tabs = self.ws.panes().find_map(|(_, ps)| match &ps.view {
            Pane::Ssh(v) if v.read(cx).files_view().as_ref() == Some(&origin) => {
                Some(v.read(cx).host_key())
            }
            _ => None,
        });
        in_tabs.or_else(|| {
            self.docks.iter().find_map(|d| match &d.state.view {
                Pane::Ssh(v) if v.read(cx).files_view().as_ref() == Some(&origin) => {
                    Some(v.read(cx).host_key())
                }
                _ => None,
            })
        })
    }

    /// Server files were dropped on the SSH terminal `pane_id`: paste their paths when the
    /// browser they came from belongs to the same host, else say why not.
    pub(super) fn ssh_remote_drop(
        &mut self,
        pane_id: PaneId,
        origin: Option<gpui::WeakEntity<crate::files::FilesView>>,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let Some(Pane::Ssh(v)) = self.ws.pane(pane_id).map(|ps| ps.view.clone()) else {
            return;
        };
        let terminal_host = v.read(cx).host_key();
        let browser_host = origin.and_then(|o| self.host_of_files_view(&o, cx));
        match crate::term_drop::paste_allowed(&terminal_host, browser_host.as_ref()) {
            Ok(()) => self.paste_in(pane_id, text, false, false, window, cx),
            Err(notice) => self.toast(ToastLevel::Warning, notice.into(), cx),
        }
    }
    /// Handle OS file(s) dropped onto a running SSH terminal pane: always open the confirmation
    /// dialog so untrusted OSC 7 CWD text is verified before uploading (or offer pasting paths).
    pub(super) fn ssh_external_drop(
        &mut self,
        pane_id: PaneId,
        paths: Vec<std::path::PathBuf>,
        reported_cwd: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        if paths.is_empty() {
            return;
        }
        let Some(ps) = self.ws.pane(pane_id) else {
            return;
        };
        let Pane::Ssh(v) = &ps.view else {
            return;
        };
        let (confirmed_host, confirmed_dest) = {
            let ssh = v.read(cx);
            if ssh.is_files() || ssh.is_failed_or_ended() || ssh.has_prompt() {
                return;
            }
            (ssh.host_key(), ssh.current_destination())
        };
        let host_label = {
            let stable = ps.stable_label(cx);
            if stable.trim().is_empty() {
                v.read(cx).target_display()
            } else {
                stable
            }
        };
        let open_files_cwd = self.open_files_cwd_for_host(pane_id, &confirmed_host, cx);
        let initial_dir = crate::drop_escape::resolve_drop_remote_dir(
            reported_cwd.as_deref(),
            open_files_cwd.as_deref(),
        );
        let summary = crate::drop_escape::drop_summary_label(&paths);
        let folder_count = paths.iter().filter(|p| p.is_dir()).count();

        let this_upload = cx.entity();
        let upload_paths = paths.clone();
        let upload_host = confirmed_host.clone();
        let upload_dest = confirmed_dest.clone();
        let this_paste = cx.entity();
        let paste_paths = paths;

        let spec = crate::drop_upload_dialog::DropUploadSpec {
            host_label,
            summary,
            folder_count,
            initial_dir,
            on_upload: std::rc::Rc::new(move |target_dir, window, cx| {
                this_upload.update(cx, |r, cx| {
                    r.start_ssh_drop_upload(
                        pane_id,
                        upload_host.clone(),
                        upload_dest.clone(),
                        target_dir,
                        upload_paths.clone(),
                        window,
                        cx,
                    )
                })
            }),
            on_paste: std::rc::Rc::new(move |_window, cx| {
                this_paste.update(cx, |r, cx| {
                    r.paste_ssh_drop_paths(
                        pane_id,
                        confirmed_host.clone(),
                        confirmed_dest.clone(),
                        paste_paths.clone(),
                        cx,
                    )
                })
            }),
        };
        self.open_dialog(DialogKind::DropUpload(spec), window, cx);
    }

    #[allow(clippy::too_many_arguments)]
    fn start_ssh_drop_upload(
        &mut self,
        pane_id: PaneId,
        confirmed_host: files_toggle::HostKey,
        confirmed_dest: nekoterm_store::Destination,
        target_dir: Option<String>,
        paths: Vec<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let uploadable = uploadable_drop_count(&paths);
        if uploadable == 0 {
            self.toast(
                ToastLevel::Warning,
                "Dropped path has no file name, so nothing was uploaded.".into(),
                cx,
            );
            return;
        }
        let target_state = self.ws.pane(pane_id).and_then(|ps| match &ps.view {
            Pane::Ssh(v) => {
                let ssh = v.read(cx);
                Some((
                    ssh.is_failed_or_ended(),
                    ssh.host_key(),
                    ssh.current_destination(),
                ))
            }
            _ => None,
        });
        let check = match &target_state {
            None => DropTargetCheck::Closed,
            Some((dead, cur_host, cur_dest)) => check_drop_target_valid(
                true,
                *dead,
                Some(cur_host),
                &confirmed_host,
                Some(cur_dest),
                &confirmed_dest,
            ),
        };
        match check {
            DropTargetCheck::Ok => {}
            DropTargetCheck::Closed => {
                self.toast(
                    ToastLevel::Warning,
                    "The SSH pane closed before upload started.".into(),
                    cx,
                );
                return;
            }
            DropTargetCheck::Disconnected => {
                self.toast(
                    ToastLevel::Warning,
                    "The SSH session disconnected before upload started.".into(),
                    cx,
                );
                return;
            }
            DropTargetCheck::TargetChanged => {
                self.toast(
                    ToastLevel::Warning,
                    "The SSH pane target changed before upload started; upload was cancelled."
                        .into(),
                    cx,
                );
                return;
            }
        }
        let host = confirmed_host;
        // Shown under the Server list while it shows this terminal (`transfer_strip`).
        let route = crate::transfer_strip::StripRoute::Server(Some(pane_id));

        let items = if uploadable == 1 {
            "1 item".to_string()
        } else {
            format!("{uploadable} items")
        };
        let dest_label = match target_dir.as_deref() {
            Some(d) if !d.is_empty() => crate::ui::display::display_text(d, 80),
            _ => "remote home".to_string(),
        };
        let toast_msg = format!("Uploading {items} to {dest_label}");

        // Reuse an already live/connecting Files view for this host if present.
        if let Some((files_ssh, is_docked)) = self.find_live_files_ssh_for_host(pane_id, &host, cx)
        {
            let queued = files_ssh.update(cx, |s, cx| {
                s.queue_drop_upload(confirmed_dest, target_dir, paths, route, cx)
            });
            if queued {
                if is_docked {
                    self.reveal_dock_files(window, cx);
                }
                self.toast(ToastLevel::Info, toast_msg, cx);
            }
            return;
        }

        // If a disconnected docked browser exists for this host, queue BEFORE reconnecting so
        // synchronous reconnects see the queued upload immediately, and cancel if synchronous
        // reconnect fails leaving the view failed/ended.
        if let Some(i) = self.dock_at(&host) {
            let dock_id = self.docks[i].id;
            let Some(dock_ssh) = self.dock_view(dock_id) else {
                return;
            };
            let is_bookmark = dock_ssh.read(cx).bookmark_id().is_some();
            let queued = dock_ssh.update(cx, |s, cx| {
                s.queue_drop_upload_for_reconnect(confirmed_dest, target_dir, paths, route, cx)
            });
            if !queued {
                return;
            }
            self.reveal_dock_files(window, cx);
            self.reconnect_dock(dock_id, false, window, cx);
            if !is_bookmark && dock_ssh.read(cx).is_failed_or_ended() {
                dock_ssh.update(cx, |s, cx| s.cancel_pending_drop_uploads(cx));
                return;
            }
            if is_bookmark && !dock_ssh.read(cx).has_pending_drop_uploads() {
                return;
            }
            self.toast(ToastLevel::Info, toast_msg, cx);
            return;
        }

        // Otherwise open a docked Files browser for this host (reusing the active SSH lease when
        // possible) and hand off the upload as soon as the dock is installed.
        if self.pending_drop_uploads.get(&host).map_or(0, Vec::len)
            >= crate::drop_escape::MAX_PENDING_DROP_UPLOADS
        {
            self.toast(
                ToastLevel::Warning,
                "Too many uploads are already queued for this host.".into(),
                cx,
            );
            return;
        }
        self.pending_drop_uploads
            .entry(host.clone())
            .or_default()
            .push(PendingDropUpload {
                expected_dest: confirmed_dest,
                target_dir,
                paths,
                route,
            });
        self.reveal_dock_files(window, cx);
        self.open_dock_for_pane(pane_id, window, cx);
        // Only announce uploading if the dock opened or is actively opening (not cancelled sync).
        if self.dock_at(&host).is_some() || self.dock_opening.contains_key(&host) {
            self.toast(ToastLevel::Info, toast_msg, cx);
        }
    }

    fn paste_ssh_drop_paths(
        &mut self,
        pane_id: PaneId,
        confirmed_host: files_toggle::HostKey,
        confirmed_dest: nekoterm_store::Destination,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let target_state = self.ws.pane(pane_id).and_then(|ps| match &ps.view {
            Pane::Ssh(v) => {
                let ssh = v.read(cx);
                Some((
                    ssh.is_failed_or_ended(),
                    ssh.host_key(),
                    ssh.current_destination(),
                    ssh.terminal_view(),
                ))
            }
            _ => None,
        });
        let term = match target_state {
            None => {
                self.toast(
                    ToastLevel::Warning,
                    "The SSH pane is no longer running; nothing was pasted.".into(),
                    cx,
                );
                return;
            }
            Some((dead, cur_host, cur_dest, term_opt)) => {
                match check_drop_target_valid(
                    true,
                    dead,
                    Some(&cur_host),
                    &confirmed_host,
                    Some(&cur_dest),
                    &confirmed_dest,
                ) {
                    DropTargetCheck::Ok => {}
                    DropTargetCheck::Closed | DropTargetCheck::Disconnected => {
                        self.toast(
                            ToastLevel::Warning,
                            "The SSH session is not running; nothing was pasted.".into(),
                            cx,
                        );
                        return;
                    }
                    DropTargetCheck::TargetChanged => {
                        self.toast(
                            ToastLevel::Warning,
                            "The SSH pane target changed; nothing was pasted.".into(),
                            cx,
                        );
                        return;
                    }
                }
                let Some(term) = term_opt else {
                    self.toast(
                        ToastLevel::Warning,
                        "The SSH session is not running; nothing was pasted.".into(),
                        cx,
                    );
                    return;
                };
                term
            }
        };
        if !term.read(cx).session_live() {
            self.toast(
                ToastLevel::Warning,
                "The SSH session is not running; nothing was pasted.".into(),
                cx,
            );
            return;
        }
        if term.read(cx).input_hidden() {
            self.toast(
                ToastLevel::Warning,
                "Did not paste dropped path(s) into a password prompt.".into(),
                cx,
            );
            return;
        }
        let Some(formatted) = crate::drop_escape::format_paths_for_shell(
            &paths,
            nekoterm_core::shell::ShellKind::Posix,
        ) else {
            self.toast(
                ToastLevel::Warning,
                "Could not paste dropped path(s): unsupported characters.".into(),
                cx,
            );
            return;
        };
        let pasted = term.update(cx, |v, cx| v.paste_text(&formatted, cx));
        if let Some(msg) = drop_paste_failure_warning(pasted) {
            self.toast(ToastLevel::Warning, msg.into(), cx);
        }
    }

    /// A browser leaves the panel: its transfers are cancelled and the clean-up of partial files
    /// is waited for when the app quits.
    fn retire_dock(&mut self, old: Dock, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_share_roster(cx);
        self.track_cleanup(&old.state.view, window, cx);
        self.pending.drop_pane(old.id);
        self.sync_unlock_dialog(window, cx);
    }

    /// Close the docked browser of `host`, asking first while transfers run.
    pub(super) fn request_close_dock(
        &mut self,
        host: files_toggle::HostKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_close_dock_for(host, None, None, window, cx);
    }

    /// [`Root::request_close_dock`] that says why when it asks (`why`), and opens the Server view
    /// again for `reopen` once the old one is closed, so the press that found it stale is not lost.
    fn request_close_dock_for(
        &mut self,
        host: files_toggle::HostKey,
        why: Option<&'static str>,
        reopen: Option<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(i) = self.dock_at(&host) else {
            return;
        };
        let (id, title) = (self.docks[i].id, self.docks[i].state.title.clone());
        match self.transfers_note(&[id], cx) {
            Some(note) => {
                let this = cx.entity();
                let spec = app::ConfirmSpec {
                    title: "Close these files?".into(),
                    message: match why {
                        Some(why) => format!("\"{title}\": {note}\n\n{why}"),
                        None => format!("\"{title}\": {note}"),
                    },
                    confirm_label: "Close files".into(),
                    cancel_label: None,
                    danger: true,
                    starts_on_confirm: false,
                    unattended: false,
                    quiet_period: false,
                    alt: None,
                    details: Vec::new(),
                    require_phrase: None,
                    then: std::rc::Rc::new(move |window, cx| {
                        this.update(cx, |r, cx| {
                            r.close_dock(host.clone(), window, cx);
                            if let Some(p) = reopen {
                                r.open_dock_for_pane(p, window, cx);
                            }
                        })
                    }),
                };
                self.open_dialog(DialogKind::Confirm(spec), window, cx);
            }
            None => {
                self.close_dock(host, window, cx);
                if let Some(p) = reopen {
                    self.open_dock_for_pane(p, window, cx);
                }
            }
        }
    }

    fn close_dock(
        &mut self,
        host: files_toggle::HostKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stale_dock_asked.remove(&host);
        if let Some(i) = self.dock_at(&host) {
            let had_focus = Self::dock_entry_has_focus(&self.docks[i], window, cx);
            let d = self.docks.remove(i);
            self.retire_dock(d, window, cx);
            if had_focus {
                self.intent = Some(Intent::ActivePane);
            }
            self.sync_focus(window, cx);
            // Its transfers are gone: the Transfers views and the rail badge read again.
            self.notify_transfers_changed(cx);
            cx.notify();
        }
    }

    /// What a docked browser's view says to the root (the pane handlers look panes up in the
    /// tabs, and a docked one is in none).
    pub(super) fn dock_event(
        &mut self,
        id: PaneId,
        ev: &SshEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            SshEvent::App(r) => {
                let closed = matches!(r, AppRequest::CloseDialogOf(_));
                self.handle_request(r.clone(), None, window, cx);
                // Every dialog of a file browser closes through this request: a terminal switch
                // that waited for the dialog happens now (`server_place_check`).
                if closed {
                    self.follow_terminal_check(cx);
                }
            }
            SshEvent::Notice(n) => self.toast(ToastLevel::Warning, n.clone(), cx),
            SshEvent::ReconnectRequested { auto } => self.reconnect_dock(id, *auto, window, cx),
            SshEvent::SavePassword { secret, dest } => {
                let bm = self
                    .dock_view(id)
                    .and_then(|v| v.read(cx).bookmark_id().map(str::to_string));
                self.save_password(id, bm, dest.clone(), secret.clone(), window, cx);
            }
            SshEvent::OfferGone => {
                self.pending.drop_offer(id);
                self.sync_unlock_dialog(window, cx);
            }
            SshEvent::LeaveFiles => self.leave_browser(View::Files, window, cx),
            SshEvent::FilesMenu(m) => {
                self.open_files_menu(m.clone(), Some(View::Files), window, cx)
            }
            SshEvent::PortForwards => {
                if let Some(v) = self.dock_view(id) {
                    self.open_port_forwards_for(&v, window, cx);
                }
            }
            // A prompt or a failed transfer in a browser nobody is looking at: the switch says so.
            SshEvent::SeparateConnection => self.separate_connection_question(id, window, cx),
            SshEvent::TitleChanged => {
                self.sync_share_roster(cx);
                cx.notify();
            }
            SshEvent::WantsFocus => cx.notify(),
            SshEvent::Established => {
                // A Server view asked for by "Open files" and not focused yet: now it is up.
                if let Some(i) = self.dock_by_id(id) {
                    let host = self.docks[i].host.clone();
                    if matches!(
                        &self.focus_dock_for,
                        Some((h, at)) if *h == host && at.elapsed() < PENDING_FILES_FOR
                    ) && self.focus_dock(window, cx)
                    {
                        self.focus_dock_for = None;
                    }
                }
                // Its own starts (a ledger resume below included) go to the Server list.
                self.sync_dock_list_route(id, cx);
                if let Some(v) = self.dock_view(id)
                    && let Some(f) = v.read(cx).files_view()
                {
                    let dest = v.read(cx).files_destination();
                    let route = v.read(cx).files_route();
                    self.drain_pending_ledger_resumes(&f, dest, route, cx);
                }
                self.follow_terminal_check(cx);
                self.sync_files_prod_locks(cx);
                cx.notify();
            }
            SshEvent::TransfersChanged => {
                self.notify_transfers_changed(cx);
            }
            SshEvent::FilesLocalChanged(p) => {
                self.refresh_local_if_affected(p, cx);
            }
            _ => {}
        }
    }

    pub(super) fn reconnect_dock(
        &mut self,
        id: PaneId,
        auto: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reconnect_dock_with_mode(id, false, auto, window, cx);
    }

    pub(super) fn reconnect_dock_with_mode(
        &mut self,
        id: PaneId,
        fresh: bool,
        auto: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(i) = self.dock_by_id(id) else {
            return;
        };
        let Pane::Ssh(v) = &self.docks[i].state.view else {
            return;
        };
        let v = v.clone();
        let bookmark = v.read(cx).bookmark_id().map(str::to_string);
        // Only a request made now may restart this view if it is still alive when the answer comes.
        v.update(cx, |v, cx| {
            if !auto {
                v.on_manual_reconnect(cx);
            }
            v.mark_reconnect();
        });
        match bookmark {
            Some(b) => {
                self.connect_bookmark_with(b, Dest::Pane { id, fresh }, None, auto, window, cx)
            }
            None => v.update(cx, |v, cx| {
                v.restart_same_with_mode(SavedSecrets::default(), fresh, window, cx)
            }),
        }
    }

    // ------------------------------------------------------------ keyboard

    /// Put the keyboard in the files area: the remote browser when the Server view is shown and
    /// has one, else the local one when This computer is shown.
    ///
    /// True when the request was placed: a browser in its own window was told to take the
    /// keyboard, or the docked browser is drawn and owns the handle. False when there was nothing
    /// to put it in yet (not drawn, no browser): the caller keeps the request pending.
    pub(super) fn focus_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let floats = self.panel.floats;
        let (remote_floats, local_floats) =
            (floats.holds(View::Files), floats.holds(View::LocalFiles));
        if !self.dock_visible() && !remote_floats && !local_floats {
            return false;
        }
        let active = self.active_host(cx).map(|a| a.0);
        let remote = match left_panel::remote_for_iter(
            active.as_ref(),
            self.docks.iter().map(|d| &d.host),
        ) {
            Remote::Shown(i) if self.server_visible() || remote_floats => {
                match &self.docks[i].state.view {
                    Pane::Ssh(v) => v.read(cx).files_view().map(|f| f.focus_handle(cx)),
                    _ => None,
                }
            }
            _ => None,
        };
        let local = self
            .local
            .as_ref()
            .filter(|_| self.view_on_screen(View::LocalFiles) || local_floats)
            .map(|(l, _)| l.focus_handle(cx));
        // In a panel too short for everything, the side that takes the keyboard is the one shown
        // (the files rather than the bookmarks, this browser rather than the other).
        self.prefer_bookmarks = false;
        let target = match left_panel::dock_focus_target(remote.is_some(), local.is_some()) {
            Some(Which::Remote) => remote.map(|h| (h, Which::Remote)),
            Some(Which::Local) => local.map(|h| (h, Which::Local)),
            None => None,
        };
        let mut landed = false;
        if let Some((h, side)) = target {
            self.files_active = side;
            let view = match side {
                Which::Remote => View::Files,
                Which::Local => View::LocalFiles,
            };
            if floats.holds(view) {
                // In its own window: that window comes up with the keyboard in the browser.
                cx.defer(move |cx| {
                    if !crate::view_window::focus_in(view, h, cx) {
                        crate::view_window::reconcile(cx);
                    }
                });
                landed = true;
            } else if self.sidebar_layer_owns_handle(&h, window, cx) {
                self.intent = Some(Intent::Dock(h));
                self.sync_focus(window, cx);
                landed = true;
            }
        }
        cx.notify();
        landed
    }

    /// Esc in the browser of `view` (Server or This computer) with nothing to clear: the keyboard
    /// goes back to the active tab. A browser in its own window is drawn only there, so that is
    /// where the Esc came from: the terminal window comes up with the keyboard.
    pub(super) fn leave_browser(
        &mut self,
        view: View,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.panel.floats.holds(view) {
            self.in_own_window(true, cx, |r, window, cx| {
                r.intent = Some(Intent::ActivePane);
                r.sync_focus(window, cx);
            });
            return;
        }
        self.leave_dock(window, cx);
    }

    /// Give the keyboard back to the active tab.
    pub(super) fn leave_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.foreign(window) {
            self.in_own_window(true, cx, |r, window, cx| {
                r.intent = Some(Intent::ActivePane);
                r.sync_focus(window, cx);
            });
            return;
        }
        if self.dock_has_focus(window, cx) {
            self.intent = Some(Intent::ActivePane);
            self.sync_focus(window, cx);
        }
    }

    /// The action "Open files for this host" (Ctrl+Shift+Y, the toolbar's Files button, the
    /// terminal menu): the Server view of the panel for the active SSH tab, as
    /// [`left_panel::files_key`] decides. The Files pane of the tab is `open_files`
    /// ("Open files as a pane").
    pub(super) fn open_files_in_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_is_ssh = self.active_host(cx).is_some();
        let in_dock = self.dock_has_focus(window, cx);
        match left_panel::files_key(in_dock, active_is_ssh) {
            FilesKey::LeaveDock => self.leave_dock(window, cx),
            // Not an SSH tab: the Server view says so and offers what to do (a toast would say
            // the same in fewer words and vanish).
            FilesKey::NotSsh => {
                self.reveal_dock_files(window, cx);
                self.focus_dock(window, cx);
            }
            FilesKey::ShowDock => self.show_files_for_active(window, cx),
        }
    }

    /// Show the Server view (revealed for now: the saved panel layout is not changed), open the
    /// docked browser for the active SSH tab's host unless there is one, and put the keyboard in
    /// it.
    fn show_files_for_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reveal_dock_files(window, cx);
        self.open_dock_for_active(window, cx);
        let landed = self.focus_dock(window, cx);
        // The browser may come later (a question first, such as the vault's unlock), or it is not
        // drawn until the next frame: the request stays pending; the install, the login
        // (`SshEvent::Established`) and the next frames (`retry_dock_focus`) put the keyboard in it.
        self.focus_dock_for = None;
        self.focus_dock_retries = 0;
        if let Some((host, _)) = self.active_host(cx)
            && left_panel::dock_focus_pending(self.dock_at(&host).is_some(), landed)
        {
            self.focus_dock_for = Some((host, std::time::Instant::now()));
        }
    }

    /// One frame's retry of a pending "Open files" keyboard request. It ends the request once the
    /// keyboard has landed in an installed browser; a request whose host is no longer the active
    /// one is dropped.
    pub(super) fn retry_dock_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((host, _)) = self.focus_dock_for.clone() else {
            return;
        };
        if self.active_host(cx).map(|a| a.0).as_ref() != Some(&host) {
            self.focus_dock_for = None;
            return;
        }
        let landed = self.focus_dock(window, cx);
        if !left_panel::dock_focus_pending(self.dock_at(&host).is_some(), landed) {
            self.focus_dock_for = None;
        }
    }

    /// `show_files_for_active` for the tab `pane` is in (it comes up first).
    pub(super) fn show_files_for_pane(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(pane, window, cx);
        self.show_files_for_active(window, cx);
    }

    /// Is `bookmark` the one a bookmark "Open files" is waiting on (asked less than
    /// [`PENDING_FILES_FOR`] ago)? Then the wait is over. An old request is dropped.
    pub(super) fn take_pending_files(&mut self, bookmark: &str) -> bool {
        let Some((b, at)) = &self.files_after_connect else {
            return false;
        };
        match files_toggle::pending_files(b, at.elapsed(), PENDING_FILES_FOR, bookmark) {
            files_toggle::PendingFiles::Other => false,
            files_toggle::PendingFiles::Mine => {
                self.files_after_connect = None;
                true
            }
            files_toggle::PendingFiles::Stale => {
                self.files_after_connect = None;
                false
            }
        }
    }

    /// A bookmark's "Open files" in the sidebar: the Server view for the tab that bookmark is
    /// open in (that tab comes up). A bookmark with no live tab is connected in a new one; the
    /// request is remembered ([`Root::files_after_connect`]) and that tab shows its Server view
    /// and takes the keyboard into it as soon as it is placed.
    pub(super) fn open_files_for_bookmark(
        &mut self,
        bookmark: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = self.ws.active_pane_id();
        let mut facts = Vec::new();
        for tab in 0..self.ws.tabs.len() {
            for (id, ps) in self.ws.panes_of(tab) {
                facts.push(match &ps.view {
                    Pane::Ssh(v) => {
                        let v = v.read(cx);
                        files_toggle::PaneFacts {
                            id,
                            files: v.is_files(),
                            host: Some(v.host_key()),
                            ended: v.is_failed_or_ended(),
                        }
                    }
                    _ => files_toggle::PaneFacts {
                        id,
                        files: false,
                        host: None,
                        ended: false,
                    },
                });
            }
        }
        match files_toggle::bookmark_pane(&facts, &bookmark, active) {
            Some(pane) => {
                self.focus_pane(pane, window, cx);
                self.show_files_for_active(window, cx);
            }
            None => {
                // The tab that connects shows the Server view when it is placed
                // (`take_pending_files`); until then the view is up, saying nothing is open.
                self.files_after_connect = Some((bookmark.clone(), std::time::Instant::now()));
                self.connect_bookmark(bookmark, Dest::NewTab, window, cx);
                self.reveal_dock_files(window, cx);
            }
        }
    }

    // ------------------------------------------------------------ the Files view's toolbar

    /// The browser a key for the files acts on: the only one present (on a side or in its own
    /// window), else the one used last. A browser that is a tab not active does not count: with
    /// Server and This computer tabs of one place, the key acts on the one drawn.
    fn acting_side(&self) -> Which {
        let drawn_or_floated = |v: View| self.panel.sides.shows(v) || self.panel.floats.holds(v);
        left_panel::acting_browser(
            drawn_or_floated(View::LocalFiles),
            drawn_or_floated(View::Files),
            self.files_active,
        )
    }

    /// The browser the toolbar of the files area on `side` acts on: the only one there, else
    /// (both there) the one used last.
    fn acting_on(&self, side: Side) -> Which {
        match self.panel.sides.get(side) {
            Some(m) => left_panel::acting_side(m, self.files_active),
            None => self.files_active,
        }
    }

    /// The browser a menu opened for `w` acts on now: `w` while its view is on a side, else
    /// the other one (so a choice made after it left does nothing, `menu_still_applies`).
    fn still_acting(&self, w: Which) -> Which {
        let view = match w {
            Which::Local => View::LocalFiles,
            Which::Remote => View::Files,
        };
        let present = self.panel.sides.shows(view) || self.panel.floats.holds(view);
        match (present, w) {
            (true, _) => w,
            (false, Which::Local) => Which::Remote,
            (false, Which::Remote) => Which::Local,
        }
    }

    /// Are both browsers (Server and This computer) shown together, on one side?
    fn both_browsers(&self) -> bool {
        self.panel.sides.browsers_side().is_some()
    }

    /// The docked remote browser shown for the active tab, if there is one.
    fn shown_remote(&self, cx: &gpui::App) -> Option<(usize, Entity<crate::files::FilesView>)> {
        let active = self.active_host(cx).map(|a| a.0);
        match left_panel::remote_for_iter(active.as_ref(), self.docks.iter().map(|d| &d.host)) {
            Remote::Shown(i) => match &self.docks[i].state.view {
                Pane::Ssh(v) => v.read(cx).files_view().map(|f| (i, f)),
                _ => None,
            },
            _ => None,
        }
    }

    /// The side the toolbar acts on and the side the keyboard was last seen in, after a look at
    /// where gpui focus is inside the docked Files view. A pure read: render uses it to notice
    /// that the stored pair is stale, `follow_files_focus` stores it from an event path.
    fn follow_focus_target(
        &self,
        shown_remote: Option<&(usize, Entity<crate::files::FilesView>)>,
        window: &Window,
        cx: &gpui::App,
    ) -> (Which, Option<Which>) {
        let in_local = self.local.as_ref().is_some_and(|(l, _)| {
            l.read(cx)
                .handles(cx)
                .iter()
                .any(|h| h.contains_focused(window, cx))
        });
        let in_remote = shown_remote.is_some_and(|(_, f)| {
            f.read(cx)
                .handles(cx)
                .iter()
                .any(|h| h.contains_focused(window, cx))
        });
        let now = if in_local {
            Some(Which::Local)
        } else if in_remote {
            Some(Which::Remote)
        } else {
            None
        };
        // A click wins: the keyboard only takes over when it moves, and only into a side that
        // was drawn (gpui keeps the keyboard in a view that is no longer on screen).
        let (local_shown, remote_shown) = self.dock_shown_sides();
        left_panel::follow_focus(
            self.files_active,
            self.focus_seen,
            now,
            local_shown,
            remote_shown,
        )
    }

    /// The side that holds the keyboard is the one the toolbar acts on. Stored from event paths
    /// (`sync_focus_with`), never from render.
    pub(super) fn follow_files_focus(&mut self, window: &Window, cx: &gpui::App) {
        let shown_remote = self.shown_remote(cx);
        let (active, seen) = self.follow_focus_target(shown_remote.as_ref(), window, cx);
        self.files_active = active;
        self.focus_seen = seen;
    }

    /// Does the stored Files side differ from what a look at the keyboard says now?
    pub(super) fn files_focus_stale(
        &self,
        shown_remote: Option<&(usize, Entity<crate::files::FilesView>)>,
        window: &Window,
        cx: &gpui::App,
    ) -> bool {
        self.follow_focus_target(shown_remote, window, cx) != (self.files_active, self.focus_seen)
    }

    fn bar_state(&self, which: Which, cx: &gpui::App) -> BarState {
        let sr = self.shown_remote(cx);
        self.bar_state_with(which, sr.as_ref(), cx)
    }

    fn bar_state_with(
        &self,
        which: Which,
        shown_remote: Option<&(usize, Entity<crate::files::FilesView>)>,
        cx: &gpui::App,
    ) -> BarState {
        match which {
            Which::Local => self
                .local
                .as_ref()
                .map(|(l, _)| l.read(cx).bar_state())
                .unwrap_or_default(),
            Which::Remote => shown_remote
                .map(|(_, f)| f.read(cx).bar_state())
                .unwrap_or_default(),
        }
    }

    /// Which docked file browser currently holds keyboard focus (`Local` or `Remote`), if any.
    pub(super) fn focused_dock_side(&self, window: &Window, cx: &gpui::App) -> Option<Which> {
        let (show_local, show_remote) = self.dock_shown_sides();
        let in_local = show_local
            && self.local.as_ref().is_some_and(|(l, _)| {
                l.read(cx)
                    .handles(cx)
                    .iter()
                    .any(|h| h.contains_focused(window, cx))
            });
        if in_local {
            return Some(Which::Local);
        }
        let in_remote = show_remote
            && self.shown_remote(cx).is_some_and(|(_, f)| {
                f.read(cx)
                    .handles(cx)
                    .iter()
                    .any(|h| h.contains_focused(window, cx))
            });
        if in_remote {
            return Some(Which::Remote);
        }
        None
    }

    /// Run a command of the toolbar on a specific docked side.
    pub(super) fn bar_act_on(
        &mut self,
        side: Which,
        a: BarAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match side {
            Which::Local => {
                if let Some((l, _)) = &self.local {
                    let l = l.clone();
                    l.update(cx, |v, cx| v.bar(a, window, cx));
                }
            }
            Which::Remote => {
                if let Some((_, f)) = self.shown_remote(cx) {
                    f.update(cx, |v, cx| v.bar(a, window, cx));
                }
            }
        }
        cx.notify();
    }

    /// A command of a toolbar, on the browser it acts on.
    pub(super) fn bar_act(
        &mut self,
        which: Which,
        a: BarAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if a == BarAction::CompareSync {
            self.open_dock_compare(cx);
            return;
        }
        self.bar_act_on(which, a, window, cx);
    }

    fn dock_compare_state(
        &self,
        shown_remote: Option<&(usize, Entity<crate::files::FilesView>)>,
        cx: &gpui::App,
    ) -> (bool, &'static str) {
        let remote_ok = shown_remote.is_some_and(|(_, f)| f.read(cx).can_compare());
        if !remote_ok {
            return (false, "Compare & sync: connect to a remote folder first");
        }
        // When only the remote browser is shown, Compare opens the local folder picker rather
        // than silently pairing with a hidden local browser.
        if !self.view_present(View::LocalFiles) {
            return (true, "Compare & sync remote folder with a local folder...");
        }
        let local_dir = self.local.as_ref().and_then(|(l, _)| l.read(cx).cwd_path());
        if local_dir.is_some() {
            (true, "Compare & sync local and remote folders")
        } else {
            (
                false,
                "Compare & sync: open a local folder first (cannot compare Drives root)",
            )
        }
    }

    fn open_dock_compare(&mut self, cx: &mut Context<Self>) {
        let Some((_, remote)) = self.shown_remote(cx) else {
            return;
        };
        if !remote.read(cx).can_compare() {
            return;
        }
        if !self.view_present(View::LocalFiles) {
            remote.update(cx, |v, cx| v.open_compare_picker(cx));
            cx.notify();
            return;
        }
        let Some(local_dir) = self.local.as_ref().and_then(|(l, _)| l.read(cx).cwd_path()) else {
            return;
        };
        remote.update(cx, |v, cx| v.open_compare_with(local_dir, cx));
        cx.notify();
    }

    /// Refresh the docked local browser if its shown directory overlaps `changed`.
    pub(super) fn refresh_local_if_affected(
        &mut self,
        changed: &std::path::Path,
        cx: &mut Context<Self>,
    ) {
        if let Some((l, _)) = &self.local {
            let overlaps = l.read(cx).cwd_path().is_some_and(|cwd| {
                cwd == changed || cwd.starts_with(changed) || changed.starts_with(&cwd)
            });
            if overlaps {
                let l = l.clone();
                l.update(cx, |v, cx| v.refresh(cx));
            }
        }
    }

    /// Make `side` the one the toolbar acts on (a click into it, or the short panel's switch).
    fn set_files_active(&mut self, side: Which, window: &mut Window, cx: &mut Context<Self>) {
        if self.files_active != side {
            let was_in_dock = self.dock_has_focus(window, cx);
            self.files_active = side;
            if was_in_dock && !self.dock_has_focus(window, cx) {
                self.intent = Some(Intent::ActivePane);
            }
            self.sync_focus(window, cx);
            cx.notify();
        }
    }

    /// The width `side` was last drawn at (before its first draw: its remembered width).
    fn side_drawn_width(&self, side: Side, window: &Window) -> f32 {
        let stored = match side {
            Side::Left => self.sidebar_width,
            Side::Right => self.right_width,
            // Across the window (beside a toolbar attached left or right): the width it was
            // drawn at, else that span's.
            Side::Bottom => {
                let (a, b) = self.bottom_span(window);
                b - a
            }
        };
        self.stack_cell(side).get().map_or(stored, |m| m.2)
    }

    // ------------------------------------------------------------ each terminal's place

    /// The docked Server view keeps a place per SSH terminal (`files_place`): when the active pane
    /// is an SSH terminal that is not the one its host's browser shows the place of, save that
    /// one's place and show this one's. Cheap and idempotent (called from `follow_terminal_check`,
    /// so from `sync_focus` and when a dock connects). Only the tabs' active pane counts: the
    /// keyboard in the dock does not change it, and a Files pane in a tab is not a terminal.
    /// False while the switch waits: "Follow terminal folder" must not look at the active
    /// terminal then (`files_place::follow_may_look`).
    fn server_place_check(&mut self, cx: &mut Context<Self>) -> bool {
        use crate::files_place::Switch;
        let Some((pane, ps)) = self.ws.active_pane() else {
            return true;
        };
        let host = match &ps.view {
            Pane::Ssh(v) if !v.read(cx).is_files() => v.read(cx).host_key(),
            _ => return true,
        };
        let Some(i) = self.dock_at(&host) else {
            return true;
        };
        let Some(f) = (match &self.docks[i].state.view {
            Pane::Ssh(d) => d.read(cx).files_view(),
            _ => None,
        }) else {
            return true;
        };
        let view_id = f.entity_id();
        let owner = self.docks[i]
            .owner
            .filter(|(_, e)| *e == view_id)
            .map(|(p, _)| p);
        if owner == Some(pane) {
            return true; // the usual case, without the look-ups below
        }
        let ready = {
            let v = f.read(cx);
            crate::files_place::browser_ready(crate::files_place::BrowserFacts {
                connected: v.is_connected(),
                dialog_open: !v.open_dialog_entities().is_empty(),
                editing_path: v.is_editing_path(),
                shown: self.dock_shown_sides().1,
            })
        };
        let owner_alive = owner.is_some_and(|o| self.ws.pane(o).is_some());
        let has_record = self.places.has(pane, &host);
        let switch = crate::files_place::on_active(owner, pane, ready, owner_alive, has_record);
        let may_look = crate::files_place::follow_may_look(&switch);
        match switch {
            Switch::Same | Switch::Wait => {}
            Switch::Change { save_into, restore } => {
                if save_into.is_some() {
                    // `save_into` is the owner, still open (`files_place::on_active`).
                    Self::keep_owner_place(&mut self.places, &self.docks[i], cx);
                }
                self.docks[i].owner = Some((pane, view_id));
                let rec = if restore {
                    self.places.get(pane, &host).cloned()
                } else {
                    None
                };
                // What the browser's own starts go to follows the terminal it shows.
                let route = self.dock_list_route(i, &f);
                f.update(cx, |v, cx| {
                    v.set_list_route(route);
                    match rec {
                        Some(p) => v.restore_place(p, cx),
                        None => v.fresh_place(cx),
                    }
                });
                cx.notify();
            }
        }
        may_look
    }

    /// The place dock `d` shows for its owner terminal is written into `places` (`files_place`).
    /// That place lives only in the browser, so this is the one way it is kept before the owner and
    /// the browser part: a switch to another terminal (`server_place_check`), the owner's tab
    /// moving to another window (`take_moved_files`), and a browser that came along retired in
    /// favour of the receiving window's own (`adopt_moved_files`). False when there was nothing to
    /// write (no owner, a browser made again since, or no folder known yet).
    fn keep_owner_place(places: &mut ServerPlaces, d: &Dock, cx: &gpui::App) -> bool {
        let Some(f) = (match &d.state.view {
            Pane::Ssh(v) => v.read(cx).files_view(),
            _ => None,
        }) else {
            return false;
        };
        let Some((owner, _)) = d.owner.filter(|(_, e)| *e == f.entity_id()) else {
            return false;
        };
        match f.read(cx).place(cx) {
            Some(p) => {
                places.save(owner, d.host.clone(), p);
                true
            }
            None => false,
        }
    }

    /// A tab left for another window (`tab_move`; its panes `moved`, already out of `self.ws`):
    /// take what the Files view kept for its panes (the places its owner terminals showed written
    /// first), the docked browser of each host that has no pane left here, and what the strips
    /// hold for them. A browser that goes is not closed: its listing, transfers and owner go with
    /// it, and nothing is asked. No other browser is touched: a move is not a close.
    pub(super) fn take_moved_files(
        &mut self,
        moved: &[PaneId],
        tab: &crate::ui::panes::DetachedTab<PaneState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> MovedFiles {
        use crate::tab_move::{DockOnMove, OwnerOnMove};
        let ssh_hosts =
            |panes: &mut dyn Iterator<Item = &PaneState>| -> Vec<files_toggle::HostKey> {
                panes
                    .filter_map(|p| match &p.view {
                        Pane::Ssh(v) => Some(v.read(cx).host_key()),
                        _ => None,
                    })
                    .collect()
            };
        let staying = ssh_hosts(&mut self.ws.panes().map(|(_, p)| p));
        let leaving = ssh_hosts(&mut tab.panes.iter().map(|(_, p)| p));
        let mut docks = Vec::new();
        let mut owners_left = Vec::new();
        let mut had_focus = false;
        let mut i = 0;
        while i < self.docks.len() {
            let host = &self.docks[i].host;
            let on_move =
                crate::tab_move::dock_on_move(staying.contains(host), leaving.contains(host));
            let owner = match self.docks[i].owner {
                None => crate::tab_move::Owner::None,
                Some((o, _)) if moved.contains(&o) => crate::tab_move::Owner::Moved,
                Some(_) => crate::tab_move::Owner::NotMoved,
            };
            match crate::tab_move::owner_on_move(owner, on_move) {
                OwnerOnMove::Unaffected => {}
                OwnerOnMove::LeftBehind => self.docks[i].owner = None,
                OwnerOnMove::WithBrowser => {
                    Self::keep_owner_place(&mut self.places, &self.docks[i], cx);
                }
                OwnerOnMove::LeavesBrowser => {
                    Self::keep_owner_place(&mut self.places, &self.docks[i], cx);
                    self.docks[i].owner = None;
                    owners_left.push(self.docks[i].id);
                }
            }
            match on_move {
                DockOnMove::Travel => {
                    had_focus |= Self::dock_entry_has_focus(&self.docks[i], window, cx);
                    let mut d = self.docks.remove(i);
                    // Its events go to the window it lands in from now on.
                    d.state._sub = None;
                    self.pending.drop_pane(d.id);
                    docks.push(d);
                }
                DockOnMove::Stay | DockOnMove::Untouched => i += 1,
            }
        }
        // A browser that stays without its owner sends its own starts to its host's list again.
        for id in owners_left {
            self.sync_dock_list_route(id, cx);
        }
        // Drop uploads waiting for a browser of a host whose last pane left, and that opening,
        // travel with the tab: put back if the move is rolled back, dropped (saying so) once
        // another window has the tab (`adopt_moved_files`).
        let mut queue = MovedQueue {
            from: self.window_id,
            hosts: Vec::new(),
        };
        for host in leaving.iter().filter(|h| !staying.contains(h)) {
            let opening = self.dock_opening.remove(host);
            let uploads = self.pending_drop_uploads.remove(host);
            if opening.is_some() || uploads.is_some() {
                queue.hosts.push((host.clone(), uploads, opening));
            }
        }
        // The strips' rows of the browsers and terminals that go, and what was dismissed of them.
        let mut owners: Vec<crate::transfer_strip::Owner> = moved
            .iter()
            .map(|p| crate::transfer_strip::Owner::Terminal(*p))
            .collect();
        owners.extend(docks.iter().filter_map(|d: &Dock| {
            match &d.state.view {
                Pane::Ssh(v) => v
                    .read(cx)
                    .files_view()
                    .map(|f| crate::transfer_strip::Owner::Browser(f.entity_id().as_u64())),
                _ => None,
            }
        }));
        let strip = self.strips.data.update(cx, |s, _| s.take_owners(&owners));
        if !docks.is_empty() {
            if had_focus {
                self.intent = Some(Intent::ActivePane);
            }
            self.sync_share_roster(cx);
            self.notify_transfers_changed(cx);
        }
        MovedFiles {
            places: self.places.take_panes(moved),
            follow: self.follow.take_panes(moved),
            docks,
            strip,
            queue,
        }
    }

    /// A tab came from another window with what the Files view kept for it (`take_moved_files`).
    /// A browser that came along is docked here, unless this window has its own for that host:
    /// then that one stays and the one that came is closed, after the place it showed for its
    /// owner is written here (`tab_move::dock_arrival`; one with transfers or a question open was
    /// refused before the move).
    pub(super) fn adopt_moved_files(
        &mut self,
        files: MovedFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.places.absorb(files.places);
        self.follow.absorb(files.follow);
        self.strips.data.update(cx, |s, _| s.absorb(files.strip));
        self.refresh_strips(cx);
        let back_home = files.queue.from == self.window_id;
        match crate::tab_move::queue_arrival(back_home) {
            crate::tab_move::QueueArrival::Restore => {
                for (host, uploads, opening) in files.queue.hosts {
                    if let Some(u) = uploads {
                        self.pending_drop_uploads.insert(host.clone(), u);
                    }
                    if let Some(t) = opening {
                        self.dock_opening.insert(host, t);
                    }
                }
            }
            crate::tab_move::QueueArrival::Drop => {
                let dropped: usize = files
                    .queue
                    .hosts
                    .iter()
                    .map(|(_, u, _)| u.as_ref().map_or(0, Vec::len))
                    .sum();
                if dropped > 0 {
                    self.toast(
                        ToastLevel::Warning,
                        crate::tab_move::QUEUED_UPLOAD_MOVED.into(),
                        cx,
                    );
                }
            }
        }
        if files.docks.is_empty() {
            return;
        }
        for mut d in files.docks {
            // Only a moved pane, now in this window, may own a browser here (the source dropped
            // an owner that stayed; this holds it).
            if d.owner.is_some_and(|(o, _)| self.ws.pane(o).is_none()) {
                d.owner = None;
            }
            match crate::tab_move::dock_arrival(self.dock_at(&d.host).is_some()) {
                crate::tab_move::DockArrival::Install => {
                    d.state._sub = Some(self.subscribe_pane(d.id, &d.state.view, None, window, cx));
                    let id = d.id;
                    self.docks.push(d);
                    self.sync_dock_list_route(id, cx);
                }
                crate::tab_move::DockArrival::Retire => {
                    Self::keep_owner_place(&mut self.places, &d, cx);
                    self.retire_dock(d, window, cx);
                }
            }
        }
        self.sync_share_roster(cx);
        self.sync_files_prod_locks(cx);
        self.notify_transfers_changed(cx);
    }

    /// The docked browsers that would go along with `tab_id` if it moved now (`take_moved_files`),
    /// each with what it is doing (transfers, a question open).
    pub(crate) fn travelling_docks(
        &self,
        tab_id: u64,
        cx: &gpui::App,
    ) -> Vec<(files_toggle::HostKey, crate::tab_move::DockActivity)> {
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return Vec::new();
        };
        let in_tab = self.ws.tabs[idx].all_panes();
        let host_of = |p: &PaneState| match &p.view {
            Pane::Ssh(v) => Some(v.read(cx).host_key()),
            _ => None,
        };
        let (mut staying, mut leaving) = (Vec::new(), Vec::new());
        for (id, p) in self.ws.panes() {
            if let Some(h) = host_of(p) {
                if in_tab.contains(&id) {
                    leaving.push(h);
                } else {
                    staying.push(h);
                }
            }
        }
        self.docks
            .iter()
            .filter(|d| {
                crate::tab_move::dock_on_move(staying.contains(&d.host), leaving.contains(&d.host))
                    == crate::tab_move::DockOnMove::Travel
            })
            .map(|d| {
                let dialogs = self
                    .files_of_id(d.id, cx)
                    .is_some_and(|f| !f.read(cx).open_dialog_entities().is_empty());
                let activity = crate::tab_move::DockActivity {
                    transfers: self.transfers_note(&[d.id], cx).is_some(),
                    asking: d.state.view.has_prompt(cx) || dialogs,
                };
                (d.host.clone(), activity)
            })
            .collect()
    }

    /// Would a tab bringing these browsers (`travelling_docks` of the other window) be refused
    /// here (`tab_move::dock_arrival_refusal`)?
    pub(crate) fn dock_arrival_refusal(
        &self,
        arriving: &[(files_toggle::HostKey, crate::tab_move::DockActivity)],
    ) -> Option<crate::tab_move::Refused> {
        arriving.iter().find_map(|(host, activity)| {
            crate::tab_move::dock_arrival_refusal(self.dock_at(host).is_some(), *activity)
        })
    }

    /// Drop what is kept per pane for panes that are gone (and places of a pane whose host is not
    /// the one it was kept for).
    fn prune_pane_records(&mut self, cx: &gpui::App) {
        let live: Vec<(PaneId, files_toggle::HostKey)> = self
            .ws
            .panes()
            .filter_map(|(id, p)| match &p.view {
                Pane::Ssh(v) if !v.read(cx).is_files() => Some((id, v.read(cx).host_key())),
                _ => None,
            })
            .collect();
        self.places.retain_live(&live);
        let alive = |id: &PaneId| live.iter().any(|(l, _)| l == id);
        self.follow.retain(alive);
        for d in &mut self.docks {
            if d.owner.is_some_and(|(o, _)| !alive(&o)) {
                d.owner = None;
            }
        }
    }

    // ------------------------------------------------------------ follow the terminal's folder

    /// What the active tab's terminal reports now, when the active pane is an SSH session. A
    /// report from another host than the pane's own server (a nested `ssh`) counts as no folder.
    fn terminal_look(&mut self, cx: &gpui::App) -> Option<crate::files_follow::Seen<PaneId>> {
        self.terminal_look_on(cx).map(|(seen, _)| seen)
    }

    /// `terminal_look` with the connection the pane is on now.
    fn terminal_look_on(
        &mut self,
        cx: &gpui::App,
    ) -> Option<(
        crate::files_follow::Seen<PaneId>,
        crate::ssh_view::ConnectionIdentity,
    )> {
        let (id, ps) = self.ws.active_pane()?;
        let (dir, conn) = match &ps.view {
            Pane::Ssh(v) => {
                let v = v.read(cx);
                (v.terminal_reported_dir(cx), v.connection_identity())
            }
            _ => return None,
        };
        let folder = dir.and_then(|(host, path)| {
            self.follow
                .accept(&id, &conn, host.as_deref())
                .then_some(path)
        });
        Some((crate::files_follow::Seen { pane: id, folder }, conn))
    }

    /// The facts about the docked remote browser of the active tab's host.
    fn follow_browser_facts(
        &self,
        cx: &gpui::App,
    ) -> (crate::files_follow::DockFacts<'static>, Option<String>) {
        let host = self.active_host(cx).map(|a| a.0);
        let dock = host.as_ref().and_then(|h| self.dock_at(h));
        let view = dock.and_then(|i| match &self.docks[i].state.view {
            Pane::Ssh(v) => v.read(cx).files_view(),
            _ => None,
        });
        let (connected, editing, dialog, cwd) = match &view {
            Some(f) => {
                let v = f.read(cx);
                (
                    v.is_connected(),
                    v.is_editing_path(),
                    !v.open_dialog_entities().is_empty(),
                    v.cwd_str().map(str::to_string),
                )
            }
            None => (false, false, false, None),
        };
        (
            crate::files_follow::DockFacts {
                has_dock: dock.is_some(),
                has_view: view.is_some(),
                connected,
                shown: self.dock_shown_sides().1,
                dialog_open: dialog,
                editing_path: editing,
                cwd: None,
            },
            cwd,
        )
    }

    /// Move the docked remote browser to the terminal's folder when "Follow terminal folder" is on
    /// and `files_follow::decide` says so. Cheap and idempotent: it acts only on a change of the
    /// active pane or of its reported folder (called from `sync_focus` and when a dock connects).
    pub(super) fn follow_terminal_check(&mut self, cx: &mut Context<Self>) {
        use crate::files_follow::Follow;
        // First the terminal's own place, so following acts on the place of the terminal in front.
        let may_look = self.server_place_check(cx);
        if !self.follow_terminal {
            self.follow.forget_looks();
            return;
        }
        if !may_look {
            return;
        }
        let Some((now, conn)) = self.terminal_look_on(cx) else {
            return;
        };
        let (mut facts, cwd) = self.follow_browser_facts(cx);
        facts.cwd = cwd.as_deref();
        let browser = crate::files_follow::browser_state(facts);
        match crate::files_follow::decide(self.follow.last(&now.pane, &conn), &now, browser) {
            Follow::Wait => {}
            Follow::Idle => {
                self.follow.note(&conn, now);
            }
            Follow::Go(path) => {
                self.follow.note(&conn, now);
                if let Some((_, f)) = self.shown_remote(cx) {
                    f.update(cx, |v, cx| {
                        v.go(
                            nekoterm_core::ssh::sftp::RemotePath::new(path.into_bytes()),
                            cx,
                        )
                    });
                }
            }
        }
    }

    /// The "Follow terminal folder" switch (menu and palette). Turning it on goes to the
    /// terminal's folder at once.
    pub(super) fn toggle_follow_terminal(&mut self, cx: &mut Context<Self>) {
        self.follow_terminal = !self.follow_terminal;
        self.follow.forget_looks();
        let on = self.follow_terminal;
        self.follow_pending_writes = self.follow_pending_writes.saturating_add(1);
        app::with_store(
            cx,
            move |s| {
                let _ = s.store().update_settings(|st| {
                    st.extra
                        .insert(left_panel::keys::FOLLOW.to_string(), on.into());
                });
            },
            |root: &mut Root, _, cx| {
                root.follow_pending_writes = root.follow_pending_writes.saturating_sub(1);
                root.follow_written_gen = Some(crate::window_hub::current_read_gen(cx));
                cx.notify();
            },
        );
        self.follow_terminal_check(cx);
        cx.notify();
    }

    /// "Go to terminal folder": once, whether or not the switch is on.
    pub(super) fn go_terminal_folder(&mut self, cx: &mut Context<Self>) {
        let target = self
            .terminal_look(cx)
            .and_then(|l| crate::files_follow::one_shot(&l));
        let Some(path) = target else {
            self.toast(
                ToastLevel::Info,
                crate::files_follow::NOT_REPORTED.into(),
                cx,
            );
            return;
        };
        match self.shown_remote(cx) {
            Some((_, f)) if f.read(cx).is_connected() => {
                f.update(cx, |v, cx| {
                    v.go(
                        nekoterm_core::ssh::sftp::RemotePath::new(path.into_bytes()),
                        cx,
                    )
                });
            }
            _ => self.toast(
                ToastLevel::Info,
                "The file browser for this server is not open and connected.".into(),
                cx,
            ),
        }
    }

    /// Server and This computer together: side by side or stacked (the "..." menu and the
    /// palette). Without the two shown on one side, they are put together on one side
    /// (`left_panel::arrange_sides`), as the pair's own preference says, not flipped: the user
    /// asked to see both. Side by side widens the side to fit two lists (`sync_widths`, which
    /// tells the user when the window is too narrow for that).
    pub(super) fn toggle_arrangement(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Before the first read: done again on the layout read (`panel_or_later`).
        if self.panel_or_later(move |r, w, cx| r.toggle_arrangement(w, cx)) {
            return;
        }
        if self.panel.sides.browsers_side() == Some(Side::Bottom) {
            // Along the bottom the two lists always sit side by side; the pair's preference for
            // the sides is not changed by it.
            let refused = self
                .side_plan(Side::Bottom)
                .is_some_and(|p| p.side_by_side_refused);
            self.toast(
                ToastLevel::Info,
                left_panel::bottom_arrange_toast(refused).into(),
                cx,
            );
            return;
        }
        if let Some(side) = self.panel.sides.browsers_side() {
            // The arrangement is the side's (`PanelMode::arrange`): flipped on screen, and in the
            // saved choice where that holds the same pair there (a Server shown for now is not
            // saved). Either way it is the pair's preference from now on.
            let flip = |s: Sides| match s.get(side) {
                Some(m) if s.browsers_side() == Some(side) => {
                    s.put(side, m.arranged(m.arrange().toggled()))
                }
                _ => s,
            };
            let (sides, saved) = (flip(self.panel.sides), flip(self.panel_saved));
            let pair = sides
                .get(side)
                .map_or(Arrange::Stacked, left_panel::PanelMode::arrange);
            let pref_changed = self.panel.pair_arrange != pair;
            self.panel.pair_arrange = pair;
            let saved_changed = saved != self.panel_saved;
            self.show_sides(sides, saved, true, window, cx);
            if pref_changed && !saved_changed {
                self.save_panel(cx);
            }
        } else {
            let sides = left_panel::arrange_sides(
                self.panel.sides,
                self.view_last.get(View::Files),
                self.panel.pair_arrange,
            );
            self.set_sides_inner(sides, false, window, cx);
            self.save_panel(cx);
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn bar_button(
        &self,
        id: &'static str,
        icon: &'static [crate::ui::icons::Seg],
        tip: &str,
        enabled: bool,
        a: BarAction,
        which: Which,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let p = self.palette;
        let hover = p.hover;
        let colour = if enabled { p.text } else { p.disabled_fg };
        let mut b = div()
            .id(id)
            .w(px(24.0))
            .h(px(22.0))
            .flex_none()
            .flex_center()
            .rounded(px(R_CONTROL))
            .child(crate::ui::icons::icon(icon, hsla(colour)))
            .tooltip(crate::ui::tooltip::tooltip(tip.to_string(), p));
        if enabled {
            b = b
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(hover)))
                .on_click(cx.listener(move |this, _e: &ClickEvent, window, cx| {
                    this.bar_act(which, a, window, cx)
                }));
        } else {
            b = b.opacity(0.6);
        }
        b
    }

    /// The one toolbar of the Files view. It acts on one side: that side's colour as its left
    /// edge and its name as a label ("This computer" or "Server: name"), so which one is plain.
    /// `side` is the browser it acts on and `panel_w` the width it is drawn in (a docked side,
    /// or a view in its own window).
    fn files_toolbar(
        &mut self,
        side: Which,
        panel_w: f32,
        shown_remote: Option<&(usize, Entity<crate::files::FilesView>)>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use crate::ui::icons;
        let p = self.palette;
        let s = self.bar_state_with(side, shown_remote, cx);
        let (colour, label, label_tooltip) = match side {
            Which::Local => (
                p.side_local,
                "This computer".to_string(),
                "This computer".to_string(),
            ),
            Which::Remote => {
                let host = self.active_host(cx);
                let (name, private) = host.as_ref().map_or_else(
                    || ("no server".to_string(), false),
                    |a| (a.1.clone(), host_is_private(&a.0)),
                );
                let mark = if private { " (private)" } else { "" };
                let label = format!("Server: {name}{mark}");
                let shared = host
                    .as_ref()
                    .and_then(|(k, _)| self.dock_at(k))
                    .and_then(|i| match &self.docks[i].state.view {
                        Pane::Ssh(v) => {
                            let live = crate::share_chip::live_windows(cx);
                            let n = v.read(cx).sharing_tab_count_in(&live, cx);
                            (n > 1).then_some(n)
                        }
                        _ => None,
                    });
                let tip = match shared {
                    Some(n) => format!(
                        "{label}\n{}",
                        crate::share_chip::tab_tooltip_line(n).unwrap_or_default()
                    ),
                    None => label.clone(),
                };
                (p.side_remote, label, tip)
            }
        };
        let remote = side == Which::Remote;
        let hover = p.hover;
        let more = div()
            .id("files-bar-more")
            .w(px(24.0))
            .h(px(22.0))
            .flex_none()
            .flex_center()
            .rounded(px(R_CONTROL))
            .cursor_pointer()
            .hover(move |st| st.bg(hsla(hover)))
            .child(icons::icon(icons::MORE, hsla(p.text)))
            .tooltip(crate::ui::tooltip::tooltip(
                "More: upload a folder, rename, delete, copy path, hidden files, layout",
                p,
            ))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_bar_menu(ev.position, side, window, cx)
                }),
            );
        let (up_tip, dl_tip, ul_tip, mk_tip) = if remote {
            (
                "Upload files into this folder (Ctrl+U)",
                "Download the selected items (Ctrl+D)",
                "Up one folder (Backspace)",
                "New folder (F7)",
            )
        } else {
            (
                "Upload: works on the server side (click into it first)",
                "Download: works on the server side (click into it first)",
                "Up one folder (Backspace)",
                "New folder (F7)",
            )
        };
        let mut bar = div()
            .id("files-toolbar")
            .debug_selector(|| "files-toolbar".to_string())
            .h(px(left_panel::metrics::TOOLBAR))
            .flex_none()
            .hbox_center()
            .gap(px(1.0))
            .pr(px(4.0))
            .overflow_hidden()
            .border_b_1()
            .border_color(hsla(p.border))
            .child(div().w(px(3.0)).h_full().flex_none().bg(hsla(colour)))
            // Cut with "…" at paint time, the full name in the tooltip (rc.4 second on-screen
            // check, item 4: "Remote: nek" was cut with no mark).
            .child(
                crate::ui::ellipsis::fitted("files-bar-label", label, label_tooltip, p)
                    .ml(px(6.0))
                    .text_size(px(T_SMALL))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(hsla(colour)),
            )
            .child(self.bar_button(
                "files-bar-up",
                icons::UP,
                ul_tip,
                s.up,
                BarAction::Up,
                side,
                cx,
            ))
            .child(self.bar_button(
                "files-bar-refresh",
                icons::REFRESH,
                "Refresh (F5)",
                s.refresh,
                BarAction::Refresh,
                side,
                cx,
            ))
            .child(self.bar_button(
                "files-bar-home",
                icons::HOME,
                "Home folder",
                s.home,
                BarAction::Home,
                side,
                cx,
            ));
        let pin_shown = crate::files::pins::show_docked_pin_button(remote, panel_w);
        if pin_shown {
            let pin_tip = crate::files::pins::pin_button_tooltip(s.pin_private, s.pin, s.pinned);
            let mut pin_btn = self.bar_button(
                "files-bar-pin",
                icons::PIN,
                pin_tip,
                s.pin,
                BarAction::TogglePinCurrent,
                side,
                cx,
            );
            if s.pinned && s.pin {
                pin_btn = pin_btn
                    .bg(hsla(p.selected))
                    .border_1()
                    .border_color(hsla(p.accent));
            }
            bar = bar.child(pin_btn);
        }
        let preview_shown = crate::files::preview::show_docked_preview_button(remote, panel_w);
        if preview_shown {
            let preview_tip = if s.preview_will_close {
                "Close Quick Preview (Space)"
            } else if s.preview_open {
                "Preview selected file (Space)"
            } else {
                "Quick Preview (Space)"
            };
            let mut preview_btn = self.bar_button(
                "files-bar-preview",
                icons::PREVIEW,
                preview_tip,
                s.preview,
                BarAction::TogglePreview,
                side,
                cx,
            );
            if s.preview_open {
                preview_btn = preview_btn
                    .bg(hsla(p.selected))
                    .border_1()
                    .border_color(hsla(p.accent));
            }
            bar = bar.child(preview_btn);
        }
        let compare_avail_w =
            panel_w - if pin_shown { 25.0 } else { 0.0 } - if preview_shown { 25.0 } else { 0.0 };
        bar.child(self.bar_button(
            "files-bar-upload",
            icons::UPLOAD,
            up_tip,
            s.upload,
            BarAction::Upload,
            side,
            cx,
        ))
        .child(self.bar_button(
            "files-bar-download",
            icons::DOWNLOAD,
            dl_tip,
            s.download,
            BarAction::Download,
            side,
            cx,
        ))
        .child(self.bar_button(
            "files-bar-mkdir",
            icons::NEW_FOLDER,
            mk_tip,
            s.new_folder,
            BarAction::NewFolder,
            side,
            cx,
        ))
        .when(
            left_panel::metrics::toolbar_shows_compare(compare_avail_w),
            |d| {
                let (cmp_ok, cmp_tip) = self.dock_compare_state(shown_remote, cx);
                d.child(self.bar_button(
                    "files-bar-compare",
                    icons::COMPARE_SYNC,
                    cmp_tip,
                    cmp_ok,
                    BarAction::CompareSync,
                    side,
                    cx,
                ))
            },
        )
        .child(more)
        .into_any_element()
    }

    /// The toolbar's "..." menu: the commands that do not need a button of their own.
    fn open_bar_menu(
        &mut self,
        at: gpui::Point<gpui::Pixels>,
        side: Which,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::menu::{ContextMenu, MenuEvent, MenuItem};
        // Asked for in a view window: the menu lives in this root's own window (where it is
        // drawn and its subscription lives), opened at the same place on screen.
        if self.foreign(window) {
            let from = Some(crate::view_window::rect_of(window.bounds()));
            self.in_own_window(true, cx, move |r, window, cx| {
                let at = Root::point_in_own_window(at, from, window);
                r.open_bar_menu(at, side, window, cx)
            });
            return;
        }
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let s = self.bar_state(side, cx);
        let mut items = Vec::new();
        if side == Which::Remote {
            items.push(
                MenuItem::new(
                    "bar-preview",
                    if s.preview_will_close {
                        "\u{2713} Close Quick Preview"
                    } else if s.preview_open {
                        "Preview selected file"
                    } else {
                        "Quick Preview"
                    },
                )
                .shortcut("Space")
                .enabled(s.preview),
            );
            items.push(MenuItem::new("bar-upload-folder", "Upload folder...").enabled(s.upload));
            let pin_label = if s.pin_private {
                "Pinned folders disabled (Private)"
            } else if s.pinned {
                "Unpin this folder"
            } else {
                "Pin this folder"
            };
            items.push(MenuItem::new("bar-pin", pin_label).enabled(s.pin));
            let reported = self
                .terminal_look(cx)
                .and_then(|l| crate::files_follow::one_shot(&l))
                .is_some();
            items.push(
                MenuItem::new(
                    "bar-follow",
                    if self.follow_terminal {
                        "\u{2713} Follow terminal folder"
                    } else {
                        "Follow terminal folder"
                    },
                )
                .separator(),
            );
            items.push(
                MenuItem::new(
                    "bar-goto-terminal",
                    if reported {
                        "Go to terminal folder"
                    } else {
                        "Go to terminal folder (the shell does not report it)"
                    },
                )
                .enabled(reported && s.refresh),
            );
            if !s.pin_private
                && let Some((_, f)) = self.shown_remote(cx)
            {
                let pins = f.read(cx).pinned_paths().to_vec();
                for (i, pin) in pins.iter().take(12).enumerate() {
                    let text = format!("Pinned: {}", crate::files::pins::display_label(pin));
                    let mut item =
                        MenuItem::new(format!("bar-jump-pin:{}", pin.id), text).enabled(s.refresh);
                    if i == 0 {
                        item = item.separator();
                    }
                    items.push(item);
                }
            }
        } else if cfg!(windows) {
            items.push(MenuItem::new("bar-drives", "Drives").enabled(s.drives));
        }
        items.push(
            MenuItem::new("bar-rename", "Rename")
                .shortcut("F2")
                .enabled(s.rename),
        );
        items.push(
            MenuItem::new("bar-delete", "Delete")
                .shortcut("Delete")
                .enabled(s.delete)
                .danger(),
        );
        let sr = self.shown_remote(cx);
        let (cmp_ok, _) = self.dock_compare_state(sr.as_ref(), cx);
        items.push(MenuItem::new("bar-compare", "Compare & sync...").enabled(cmp_ok));
        items.push(
            MenuItem::new("bar-copy-path", "Copy path")
                .enabled(s.copy_path)
                .separator(),
        );
        items.push(MenuItem::new(
            "bar-hidden",
            if s.hidden_on {
                "\u{2713} Show hidden files"
            } else {
                "Show hidden files"
            },
        ));
        items.push(MenuItem::new("bar-filter", "Filter this folder").shortcut(
            if cfg!(target_os = "macos") {
                "Cmd+F"
            } else {
                "Ctrl+F"
            },
        ));
        items.push(MenuItem::new("bar-path", "Type a path").shortcut(
            if cfg!(target_os = "macos") {
                "Cmd+L"
            } else {
                "Ctrl+L"
            },
        ));
        if let Some(pair_side) = self.panel.sides.browsers_side() {
            let arrange = self
                .panel
                .sides
                .get(pair_side)
                .map_or(Arrange::Stacked, |m| m.arrange());
            // Side by side is always offered: choosing it widens the side (`sync_widths`, which
            // says so when the window itself is too narrow).
            let item = match arrange {
                Arrange::SideBySide => MenuItem::new("bar-arrange", "Stack the two lists"),
                Arrange::Stacked => MenuItem::new("bar-arrange", "The two lists side by side"),
            };
            items.push(item.separator());
        }
        if side == Which::Remote && self.shown_remote(cx).is_some() {
            items.push(MenuItem::new("bar-close", "Close this server's files").separator());
        }
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        // What the menu was opened for: a choice made after the side or the server changed
        // (a tab switch while it was open) does nothing rather than act on another browser.
        let opened_for = (side, self.active_host(cx).map(|a| a.0));
        let sub = cx.subscribe_in(
            &menu,
            window,
            move |this, _m, ev: &MenuEvent, window, cx| {
                if matches!(this.active_menu, Some(ActiveMenu::Files { .. })) {
                    this.active_menu = None;
                }
                if let MenuEvent::Chosen(id) = ev {
                    let now = (this.still_acting(side), this.active_host(cx).map(|a| a.0));
                    if left_panel::menu_still_applies(&opened_for, &now) {
                        this.bar_menu_chosen(id, side, window, cx);
                    } else {
                        this.toast(
                            ToastLevel::Info,
                            "The Files view changed while its menu was open: nothing was done."
                                .into(),
                            cx,
                        );
                    }
                }
                this.sync_focus(window, cx);
                cx.notify();
            },
        );
        self.active_menu = Some(ActiveMenu::Files { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn bar_menu_chosen(
        &mut self,
        id: &str,
        which: Which,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pin_id) = id.strip_prefix("bar-jump-pin:") {
            if let Some((_, f)) = self.shown_remote(cx) {
                f.update(cx, |v, cx| v.jump_to_pin(pin_id, cx));
            }
            return;
        }
        let a = match id {
            "bar-preview" => BarAction::TogglePreview,
            "bar-upload-folder" => BarAction::UploadFolder,
            "bar-pin" => BarAction::TogglePinCurrent,
            "bar-rename" => BarAction::Rename,
            "bar-delete" => BarAction::Delete,
            "bar-drives" => BarAction::Drives,
            "bar-copy-path" => BarAction::CopyPath,
            "bar-compare" => BarAction::CompareSync,
            "bar-hidden" => BarAction::ToggleHidden,
            "bar-filter" => BarAction::Filter,
            "bar-path" => BarAction::EditPath,
            "bar-arrange" => return self.toggle_arrangement(window, cx),
            "bar-follow" => return self.toggle_follow_terminal(cx),
            "bar-goto-terminal" => return self.go_terminal_folder(cx),
            "bar-close" => {
                if let Some((i, _)) = self.shown_remote(cx) {
                    let host = self.docks[i].host.clone();
                    self.request_close_dock(host, window, cx);
                }
                return;
            }
            _ => return,
        };
        self.bar_act(which, a, window, cx);
    }

    // ------------------------------------------------------------ drawing

    fn note_button(
        &self,
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Root, &mut Window, &mut Context<Root>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        let on = std::rc::Rc::new(on);
        let p = self.palette;
        let hover = p.hover;
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .px(px(8.0))
            .h(px(22.0))
            .flex_items_center()
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.raised))
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text))
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(hover)))
            .child(label)
            .on_click(cx.listener(move |this, _e: &ClickEvent, window, cx| {
                // In a view window: done in this root's own window (what it opens lives there).
                if this.foreign(window) {
                    let on = on.clone();
                    this.in_own_window(true, cx, move |r, window, cx| on(r, window, cx));
                } else {
                    on(this, window, cx)
                }
            }))
    }

    /// The divider between two halves: its own strip (never over a control), a line across and
    /// a grip in the middle, drawn the same in every state. Between local and remote the line
    /// is the two sides' colours, so the split reads at a glance.
    #[allow(clippy::too_many_arguments)]
    fn divider(
        &self,
        id: &'static str,
        drag_id: u64,
        axis: Axis,
        sides: bool,
        on_drag: impl Fn(f32, &mut Window, &mut gpui::App) + 'static,
        on_end: impl Fn(&mut Window, &mut gpui::App) + 'static,
        on_nudge: impl Fn(f32, &mut Window, &mut gpui::App) + 'static,
    ) -> gpui::AnyElement {
        let p = self.palette;
        let g = left_panel::metrics::GRIP;
        let across = axis == Axis::Vertical;
        let line = |c: nekoterm_store::Color| {
            let d = div().flex_none().bg(hsla(c));
            if across { d.h(px(1.0)) } else { d.w(px(1.0)) }
        };
        let lines = || {
            let d = div().flex_1().flex().justify_center();
            let d = if across { d.flex_col() } else { d.flex_row() };
            if sides {
                d.child(line(p.side_local)).child(line(p.side_remote))
            } else {
                d.child(line(p.border))
            }
        };
        let grip = {
            let d = div().flex_none().rounded(px(1.5)).bg(hsla(p.text_dim));
            if across {
                d.w(px(28.0)).h(px(3.0))
            } else {
                d.w(px(3.0)).h(px(28.0))
            }
        };
        let h = crate::ui::split::splitter_handle(
            id,
            axis,
            drag_id,
            &p,
            crate::ui::split::SplitLook::Bare,
            None,
            on_drag,
            on_end,
            on_nudge,
        )
        .debug_selector(move || format!("{id}-grip"))
        .bg(p.chrome_inner(p.panel))
        .flex_center();
        let h = if across {
            h.h(px(g))
                .w_full()
                .flex_row()
                .child(lines())
                .child(grip)
                .child(lines())
        } else {
            h.w(px(g))
                .h_full()
                .flex_col()
                .child(lines())
                .child(grip)
                .child(lines())
        };
        h.into_any_element()
    }

    /// The one-line bar that stands for a half without room.
    fn collapsed_bar(
        &self,
        id: &'static str,
        text: &'static str,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Root) + 'static,
    ) -> gpui::AnyElement {
        let p = self.palette;
        let hover = p.hover;
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .h(px(left_panel::metrics::BAR))
            .flex_none()
            .hbox_center()
            .gap(px(6.0))
            .px(px(8.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .overflow_hidden()
            .whitespace_nowrap()
            .cursor_pointer()
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text))
            .hover(move |s| s.bg(hsla(hover)))
            .child(div().flex_none().child(format!("\u{25b8} {text}")))
            .child({
                let (note, tip) = left_panel::notes::FOLDED;
                crate::ui::ellipsis::fitted((id, 1usize), note, tip, p).text_color(hsla(p.text_dim))
            })
            .on_click(cx.listener(move |this, _e: &ClickEvent, window, cx| {
                let was_in_left = this.left_has_focus(window, cx);
                on(this);
                if was_in_left && !this.left_has_focus(window, cx) {
                    this.intent = Some(Intent::ActivePane);
                }
                this.sync_focus(window, cx);
                cx.notify();
            }))
            .into_any_element()
    }

    /// Measure an area as it paints: (x, y, width, height) in window coordinates. A change of
    /// size draws the panel again with a new plan.
    fn measure(cell: Rc<Cell<Option<(f32, f32, f32, f32)>>>, me: Entity<Root>) -> gpui::AnyElement {
        gpui::canvas(
            move |b, window, cx| {
                let now = (
                    f32::from(b.origin.x),
                    f32::from(b.origin.y),
                    f32::from(b.size.width),
                    f32::from(b.size.height),
                );
                let old = cell.get();
                cell.set(Some(now));
                let resized =
                    old.is_none_or(|o| (o.2 - now.2).abs() > 0.5 || (o.3 - now.3).abs() > 0.5);
                if resized {
                    let me = me.clone();
                    window.defer(cx, move |_w, cx| me.update(cx, |_, cx| cx.notify()));
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
        .into_any_element()
    }

    // ------------------------------------------------------------ the icon rail

    /// Keep the Transfers view only while it is on screen: made when it first shows, dropped when
    /// the sides are collapsed, show something else, or fold its half to a bar (its store
    /// subscription goes with it; its chip and page stay in `history_view`).
    ///
    /// Derives `transfers_folded` from the current `sides` and `DockPlan` (using `known` when
    /// called from `render_side` with a freshly computed plan) so tab switches never observe a
    /// stale render cache.
    fn sync_transfers_panel_with(
        &mut self,
        known: Option<(Side, left_panel::DockPlan)>,
        cx: &mut Context<Self>,
    ) {
        let plan = self.panel.sides.side_of(View::Transfers).and_then(|s| {
            if let Some((ks, kp)) = known
                && ks == s
            {
                Some(kp)
            } else {
                self.side_plan(s)
            }
        });
        self.transfers_folded = left_panel::transfers_is_folded(self.panel.sides, plan);
        let need = self.panel.floats.holds(View::Transfers)
            || left_panel::transfers_panel_needed(
                self.sidebar_visible,
                self.panel.sides,
                self.transfers_folded,
            );
        if need && self.transfers_panel.is_none() {
            let live = self.collect_all_live_transfers(cx);
            let root = cx.weak_entity();
            let view = self.history_view.clone();
            let panel =
                cx.new(|cx| crate::transfers_panel::TransfersPanel::new(root, live, view, cx));
            let sub = cx.subscribe(
                &panel,
                |this: &mut Root, _p, ev: &crate::transfers_panel::TransfersEvent, cx| match ev {
                    crate::transfers_panel::TransfersEvent::Escape => {
                        if !this.panel.floats.holds(View::Transfers) {
                            this.in_own_window(false, cx, |r, window, cx| {
                                r.intent = Some(Intent::ActivePane);
                                r.sync_focus(window, cx);
                            });
                        }
                    }
                },
            );
            self.transfers_panel = Some(panel);
            self._transfers_panel_sub = Some(sub);
        } else if !need && self.transfers_panel.is_some() {
            self.transfers_panel = None;
            self._transfers_panel_sub = None;
        }
    }

    pub(super) fn sync_transfers_panel(&mut self, cx: &mut Context<Self>) {
        self.sync_transfers_panel_with(None, cx);
    }

    /// The History shortcut (the old Transfers one): the
    /// file views with History the drawn tab, or hidden when it is drawn already
    /// (`left_panel::history_toggle`). In its own window: that window comes up.
    pub(super) fn toggle_transfers_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Before the first read: done again on the layout read (`panel_or_later`).
        if self.panel_or_later(move |r, w, cx| r.toggle_transfers_view(w, cx)) {
            return;
        }
        if self.bring_up_view_window(View::Transfers, cx) {
            return;
        }
        let shown_before = self.transfers_shown();
        let next = left_panel::history_toggle(self.rail_state());
        self.apply_rail(next, window, cx);
        self.focus_history_after_opening(shown_before, window, cx);
    }

    /// Opening Transfer history puts the keyboard in it. Without this the Quick commands filter kept
    /// it (the sidebar home prefers the drawer), so typing went there. Closing it leaves focus alone.
    fn focus_history_after_opening(
        &mut self,
        shown_before: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !history_takes_focus(shown_before, self.transfers_shown()) {
            return;
        }
        let Some(h) = self
            .transfers_panel
            .as_ref()
            .map(|p| p.read(cx).focus_handle(cx))
        else {
            return;
        };
        self.intent = Some(Intent::Dock(h));
        self.sync_focus(window, cx);
    }

    /// The running transfers count of the status bar: the file list whose strip shows a running
    /// transfer comes up, by the route recorded on it (`transfer_strip::count_list`: the focused
    /// terminal's Server list when one goes there, else the first one's list), as the drawn tab
    /// (`left_panel::file_view_show`); History when only Files panes run. A list in its own
    /// window: that window comes up. Never hides anything; the History shortcut stays History's.
    pub(crate) fn show_running_transfers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Before the first read: done again on the layout read (`panel_or_later`).
        if self.panel_or_later(move |r, w, cx| r.show_running_transfers(w, cx)) {
            return;
        }
        let routes: Vec<crate::transfer_strip::StripRoute> = self
            .running_places(cx)
            .into_iter()
            .map(|p| p.route)
            .collect();
        let focused = self.ws.active_pane().map(|(id, _)| id);
        let v = match crate::transfer_strip::count_list(&routes, focused) {
            Some(crate::transfer_strip::CountList::Local) => View::LocalFiles,
            Some(crate::transfer_strip::CountList::Server) => View::Files,
            None => View::Transfers,
        };
        if self.bring_up_view_window(v, cx) {
            return;
        }
        let shown_before = self.transfers_shown();
        let next = left_panel::file_view_show(self.rail_state(), v);
        self.apply_rail(next, window, cx);
        if v == View::Transfers {
            self.focus_history_after_opening(shown_before, window, cx);
        }
    }

    /// What the rail's clicks, drags and menu work on: what each side shows, whether the sides
    /// are open, and where each view was last.
    fn rail_state(&self) -> left_panel::RailState {
        left_panel::RailState {
            sides: self.panel.sides,
            open: self.sidebar_visible,
            last: self.view_last,
            floats: self.panel.floats,
        }
    }

    /// A click on the icon `icon`. A view in its own window: that window comes up. The Files
    /// icon shows or hides the docked file views (`left_panel::files_click`); the ones in their
    /// own windows are not touched.
    pub(super) fn rail_pick(&mut self, icon: Icon, window: &mut Window, cx: &mut Context<Self>) {
        // Before the first read: done again on the layout read (`panel_or_later`).
        if self.panel_or_later(move |r, w, cx| r.rail_pick(icon, w, cx)) {
            return;
        }
        // Clicked on the floating toolbar: the sides are this root's window's, and the keyboard
        // goes back to it (the toolbar takes none).
        if self.foreign(window) {
            self.in_own_window(true, cx, move |r, w, cx| r.rail_pick(icon, w, cx));
            return;
        }
        let shown_before = self.transfers_shown();
        let next = match icon {
            Icon::One(v) => {
                if self.bring_up_view_window(v, cx) {
                    return;
                }
                left_panel::click(self.rail_state(), v)
            }
            Icon::Files => {
                left_panel::files_click_on(self.rail_state(), self.active_host(cx).is_some())
            }
        };
        self.apply_rail(next, window, cx);
        // The History icon, like its shortcut, puts the keyboard in the History view.
        if icon == Icon::One(View::Transfers) {
            self.focus_history_after_opening(shown_before, window, cx);
        }
    }

    /// When `v` is in its own window, bring that window up (deferred: this runs inside this
    /// window's update) and say so. A window that is gone is opened again.
    pub(super) fn bring_up_view_window(&mut self, v: View, cx: &mut Context<Self>) -> bool {
        if !self.panel.floats.holds(v) {
            return false;
        }
        cx.defer(move |cx| {
            if !crate::view_window::focus(v, cx) {
                crate::view_window::reconcile(cx);
            }
        });
        true
    }

    /// A rail icon dropped on a zone (`left_panel::place`, decided from what is on screen now;
    /// the Files icon: `left_panel::files_place`, the file views as one place). Two places it
    /// puts side by side widen their side (`sync_widths`, as every change of the sides does).
    pub(crate) fn rail_drop(
        &mut self,
        icon: Icon,
        z: Zone,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rail_drag = None;
        if self.panel_or_later(move |r, w, cx| r.rail_drop(icon, z, w, cx)) {
            return;
        }
        let before = self.rail_state();
        let v = match icon {
            Icon::One(v) => v,
            Icon::Files => {
                let next = left_panel::files_place(before, z);
                self.apply_rail(next, window, cx);
                return;
            }
        };
        let next = left_panel::place(before, v, z);
        self.apply_rail(next, window, cx);
    }

    /// Keep the sides' widths in step with what they show (`left_panel::sync_widths`): a side
    /// that becomes two places side by side (or side by side with other places) is made wide
    /// enough for two lists, as far as the window allows; a side that no longer shows two places
    /// side by side gets back the width it had, while it is still the width it was widened to.
    /// Called wherever the sides on screen change. A width is saved only when the saved layout
    /// agrees (a layout shown for now never saves one). `announce`: tell the user when the
    /// window is too narrow to draw a new pair side by side (not when the settings are read).
    pub(super) fn sync_widths(
        &mut self,
        announce: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = self.widths_for.replace(self.panel.sides);
        let widths = [self.sidebar_width, self.right_width];
        let s = left_panel::sync_widths(
            self.widened,
            before,
            self.panel.sides,
            self.panel_saved,
            widths,
        );
        self.widened = s.widened;
        if s.widths != widths {
            [self.sidebar_width, self.right_width] = s.widths;
            self.resize_all(window, cx);
            cx.notify();
        }
        if s.save.iter().any(|b| *b) {
            self.save_side_widths_of(s.save, cx);
        }
        if !announce || s.announce.is_empty() {
            return;
        }
        // A window too narrow to draw it that wide: stacked for now, and the user is told why.
        let need = left_panel::side_by_side_width();
        let (l, r) = self.drawn_side_widths(window);
        let narrow = s.announce.iter().any(|side| match side {
            Side::Left => l < need,
            Side::Right => r < need,
            Side::Bottom => false,
        });
        if narrow {
            self.toast(
                ToastLevel::Info,
                "Side by side needs a wider panel: widen the window or drag the panel's inner edge. Until then the two lists are stacked.".into(),
                cx,
            );
        }
    }

    /// Put the sides in the state a rail click, drop or menu choice decided, and the views'
    /// own windows with them (saved in the same write).
    fn apply_rail(
        &mut self,
        next: left_panel::RailState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let last_before = self.view_last;
        if !next.open {
            self.view_last = next.last;
        }
        let floats_before = self.panel.floats;
        self.panel.floats = next.floats;
        // The app-wide list first: the panel saves below leave its views off the sides.
        self.floats_changed(floats_before, window, cx);
        if !next.open {
            // Collapse to the rail: the views are kept for when it opens again. A view that went
            // to its own window is not among them (the sides are as decided).
            if self.panel.sides != next.sides
                || self.panel_saved != next.sides
                || self.view_last != last_before
            {
                self.panel.sides = next.sides;
                self.panel_saved = next.sides;
                self.save_panel(cx);
            }
            self.sync_widths(true, window, cx);
            self.set_sidebar_visible(false, window, cx);
            cx.notify();
            return;
        }
        // Recorded once, as decided, and saved so: merging the change again
        // (`LastSides::moved`) would put back what a placement on purpose forgot
        // (`LastSides::placed`).
        self.show_sides_with(next.sides, next.sides, true, Some(next.last), window, cx);
        // Sides that are already the saved ones and hidden: the call above opens them.
        if !self.sidebar_visible {
            self.set_sidebar_visible(true, window, cx);
        }
    }

    /// This window changed its copy of the views in windows from `before` (a rail click, drop
    /// or menu choice, or a view docked): the change goes to the app-wide list
    /// (`view_window::change`, which saves it and opens and closes the windows), and what showing
    /// a view does is done here (the Server view connects for the active SSH tab: only in the
    /// window where it was asked for).
    fn floats_changed(
        &mut self,
        before: left_panel::Floats,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = self.panel.floats;
        if now == before {
            return;
        }
        crate::view_window::change(before, now, cx);
        // The copy is the app-wide list from here on (it may hold windows this copy missed).
        self.mirror_floats(before, window, cx);
        if self.panel.floats.holds(View::Files) && !before.holds(View::Files) {
            self.open_dock_for_active(window, cx);
        }
    }

    /// The app-wide list of views in windows changed (`view_window::apply`): this window's copy
    /// follows it.
    pub(crate) fn floats_moved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.panel.floats;
        self.mirror_floats(before, window, cx);
    }

    /// Set this window's copy of the views in windows from the app-wide list (it was `before`):
    /// a view in a window leaves this window's sides (one place), and the views that a window
    /// needs are made (the local browser, the Transfers view, the drawer's bookmark).
    fn mirror_floats(
        &mut self,
        before: left_panel::Floats,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = crate::view_window::floats(cx);
        self.panel.floats = now;
        self.panel.sides = now.strip(self.panel.sides);
        self.panel_saved = now.strip(self.panel_saved);
        // A file view whose window the user closed (`view_window::close_by_user`, not a view
        // docked from its window or one whose window another view took) and that is on no side:
        // the Files icon brings it back (`LastSides::closed`).
        // Remembered in the app's value as an operation on what it holds (every window sees the
        // close and does the same; a copy that lags behind is never sent whole for it).
        let by_user = crate::view_window::closed_by_user(cx);
        for v in View::FILES {
            if before.holds(v) && !now.holds(v) && by_user.holds(v) && !self.panel.sides.holds(v) {
                self.view_last = self.view_last.closed(v);
                crate::window_hub::panel_update(
                    move |p| left_panel::AppPanel {
                        memory: left_panel::PanelMemory {
                            last: p.memory.last.closed(v),
                            ..p.memory
                        },
                        ..p
                    },
                    cx,
                );
            }
        }
        self.sync_widths(true, window, cx);
        self.clear_stale_sidebar_open_flags(window, cx);
        // A view that left the sides takes the keyboard home with it: stored now, not at this
        // window's next sync (a window in the background may not have one before the view comes
        // back, and the stale home would own the keyboard again).
        self.key_home = self.shown_key_home();
        if now == before {
            return;
        }
        self.ensure_local(window, cx);
        self.sync_transfers_panel(cx);
        if now.holds(View::QuickCommands) && !before.holds(View::QuickCommands) {
            self.sync_quick_drawer_bookmark(cx);
            self.quick_drawer.update(cx, |q, cx| q.reload(cx));
        }
        // The gate follows the stored home with it (its owner was Sidebar), and gpui focus follows
        // the gate: this window is its own here (`apply` runs each root in its window).
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// The right-click menu of a rail icon: Dock left, Dock right, Stack with each other shown
    /// view, Hide.
    pub(super) fn open_rail_menu(
        &mut self,
        icon: Icon,
        at: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Before the first read the choices would be the default layout's: the menu opens once
        // the layout is read.
        if self.panel_or_later(move |r, w, cx| r.open_rail_menu(icon, at, w, cx)) {
            return;
        }
        // Asked for on the floating toolbar: the menu opens in this root's window, at the same
        // place on screen.
        if self.foreign(window) {
            let from = crate::view_window::toolbar_rect(cx);
            self.in_own_window(true, cx, move |r, w, cx| {
                let at = Root::point_in_own_window(at, from, w);
                r.open_rail_menu(icon, at, w, cx)
            });
            return;
        }
        let s = self.rail_state();
        let choices = match icon {
            Icon::One(v) => left_panel::menu_choices(s, v),
            Icon::Files => left_panel::files_menu_choices(s),
        };
        // Only a view in its own window has a window to close (the Files icon never does).
        let floated = matches!(icon, Icon::One(v) if s.floats.holds(v));
        if choices.is_empty() {
            return;
        }
        let items: Vec<MenuItem> = choices
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let label = match c {
                    left_panel::Choice::Dock(Side::Left) => "Dock left".to_string(),
                    left_panel::Choice::Dock(Side::Right) => "Dock right".to_string(),
                    left_panel::Choice::Dock(Side::Bottom) => "Dock bottom".to_string(),
                    // Along the bottom two places sit side by side: "stack" would mislead.
                    left_panel::Choice::StackWith(o)
                        if s.sides.side_of(*o) == Some(Side::Bottom) =>
                    {
                        format!("Put beside {}", o.label())
                    }
                    left_panel::Choice::StackWith(o) => format!("Stack with {}", o.label()),
                    left_panel::Choice::OwnWindow if icon == Icon::Files => {
                        "Own windows".to_string()
                    }
                    left_panel::Choice::OwnWindow => "Own window".to_string(),
                    left_panel::Choice::Hide if floated => "Close window".to_string(),
                    left_panel::Choice::Hide => "Hide".to_string(),
                };
                MenuItem::new(format!("rail-{i}"), label)
            })
            .collect();
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        let sub = cx.subscribe_in(
            &menu,
            window,
            move |this, _m, ev: &MenuEvent, window, cx| {
                if matches!(this.active_menu, Some(ActiveMenu::Rail { .. })) {
                    this.active_menu = None;
                }
                if let MenuEvent::Chosen(id) = ev
                    && let Some(c) = id
                        .strip_prefix("rail-")
                        .and_then(|n| n.parse::<usize>().ok())
                        .and_then(|n| choices.get(n).copied())
                {
                    // Decided again from what is on screen now: a menu left open while the panel
                    // changed never acts on a stale picture.
                    let next = match icon {
                        Icon::One(v) => left_panel::choose(this.rail_state(), v, c),
                        Icon::Files => left_panel::files_choose(this.rail_state(), c),
                    };
                    this.apply_rail(next, window, cx);
                }
                this.sync_focus(window, cx);
                cx.notify();
            },
        );
        self.active_menu = Some(ActiveMenu::Rail { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// The tooltip of a rail icon: its name and shortcut, whether it is shown, and what a click
    /// does.
    fn rail_tip(
        &self,
        icon: Icon,
        shown: bool,
        attention: bool,
        running: crate::transfers_view::TransferCounts,
    ) -> String {
        match icon {
            Icon::One(v) => self.view_tip(v, shown),
            Icon::Files => self.files_tip(shown, attention, running),
        }
    }

    /// The tooltip of the icon of one view.
    fn view_tip(&self, v: View, shown: bool) -> String {
        let name = match v {
            View::QuickCommands => crate::discover::action_tip(
                &self.keymap,
                "Quick commands",
                &Action::ToggleQuickCommands,
            ),
            _ => v.label().to_string(),
        };
        let state = match (shown, self.panel.sides.side_of(v)) {
            _ if self.panel.floats.holds(v) => " - in its own window (click: bring it up)",
            (true, Some(Side::Right)) => " - shown on the right",
            (true, Some(Side::Bottom)) => " - shown along the bottom",
            (true, _) => " - shown",
            // A tab that is not the active one of its place (or on collapsed sides).
            (false, Some(_)) if self.sidebar_visible => " - a tab behind another (click: show it)",
            (false, _) => "",
        };
        left_panel::view_tip_line(&name, state)
    }

    /// The tooltip of the Files icon: the views it stands for with their shortcuts, whether
    /// they are shown, the running transfers, and what a click and a drag do.
    fn files_tip(
        &self,
        shown: bool,
        attention: bool,
        running: crate::transfers_view::TransferCounts,
    ) -> String {
        let server = crate::discover::action_tip(&self.keymap, "Server", &Action::OpenFiles);
        let history =
            crate::discover::action_tip(&self.keymap, "Transfer history", &Action::ToggleTransfers);
        let state = if shown {
            " - shown"
        } else if View::FILES.into_iter().any(|v| self.panel.floats.holds(v)) {
            " - some in their own windows (their windows stay)"
        } else {
            ""
        };
        let running_note = crate::transfers_view::badge_tip(running)
            .map(|t| format!(" {t}."))
            .unwrap_or_default();
        let note = if attention {
            " A \"!\" means a server's file browser that is not on screen wants a look: a question to answer or a transfer that failed."
        } else {
            ""
        };
        left_panel::files_tip_line(&server, &history, state, &running_note, note)
    }

    /// Are names shown with the toolbar's icons (`ui.rail_labels`)?
    pub(super) fn rail_labels(&self) -> bool {
        crate::rail_window::labels_in(&self.settings)
    }

    /// What the attached toolbar takes from each side of this window's body.
    pub(super) fn rail_insets(&self) -> crate::rail_place::Insets {
        crate::rail_place::insets(self.rail, self.rail_labels())
    }

    /// The window's body: below the tab bar and the global toolbar, above the status bar
    /// (window coordinates).
    pub(super) fn body_rect(&self, window: &Window) -> crate::view_window::Rect {
        self.body_rect_in(window.viewport_size())
    }

    /// [`Self::body_rect`] for a window whose content is `vp` large.
    pub(super) fn body_rect_in(&self, vp: gpui::Size<gpui::Pixels>) -> crate::view_window::Rect {
        let top = crate::ui::tabs::TAB_BAR_HEIGHT + self.tmux_row_height() + self.toolbar_height();
        crate::view_window::Rect {
            x: 0.0,
            y: top,
            w: f32::from(vp.width),
            h: (f32::from(vp.height) - top - self.status_bar_height()).max(0.0),
        }
    }

    /// The app-wide place of the toolbar changed (`rail_window::apply`): this window's copy
    /// follows it, and the terminal takes the room it leaves or gives.
    pub(crate) fn rail_moved(
        &mut self,
        now: crate::rail_place::Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rail != now {
            self.rail = now;
            self.resize_all(window, cx);
        }
        cx.notify();
    }

    /// What is being dragged from a toolbar this root draws, if anything.
    pub(crate) fn dragging(&self) -> Option<crate::rail_window::Dragged> {
        use crate::rail_window::Dragged;
        if self.rail_grip {
            Some(Dragged::Grip)
        } else {
            self.rail_drag.map(Dragged::Icon)
        }
    }

    /// A drag from a toolbar ended (let go somewhere else): its zones and preview go.
    pub(crate) fn drag_ended(&mut self, cx: &mut Context<Self>) {
        if self.rail_drag.is_some() || self.rail_grip {
            self.rail_drag = None;
            self.rail_grip = false;
            cx.notify();
        }
    }

    /// A rail icon let go at `p` (this window's coordinates) after a drag that started in another
    /// window (the floating toolbar, or another terminal window): it lands in the zone under it,
    /// as if it had been dropped there; over this window's own toolbar nothing happens.
    pub(crate) fn icon_let_go_at(
        &mut self,
        icon: Icon,
        p: (f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.zone_at(p, window) {
            Some(z) => self.rail_drop(icon, z, window, cx),
            None => self.drag_ended(cx),
        }
    }

    /// The toolbar's grip let go at `p` (this window's coordinates): near an edge it attaches
    /// there, anywhere else it floats with its grip under the pointer (`rail_place::snap`).
    pub(crate) fn grip_let_go_at(
        &mut self,
        p: (f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::rail_place::{self, Place};
        self.rail_grip = false;
        let vp = window.viewport_size();
        let win = (f32::from(vp.width), f32::from(vp.height));
        let place = rail_place::snap(p, win, self.body_rect(window));
        let b = window.bounds();
        let at = (f32::from(b.origin.x) + p.0, f32::from(b.origin.y) + p.1);
        let (len, thick) = crate::rail_window::window_size(self.rail_labels());
        // App-wide: on a later turn (it opens or closes windows and updates every root).
        cx.defer(move |cx| match place {
            Place::Floating => {
                crate::rail_window::float_at(Some(rail_place::floating_at(at, len, thick)), cx)
            }
            attached => crate::rail_window::set(attached, cx),
        });
        cx.notify();
    }

    /// The drop zone under `p` (this window's coordinates) for a rail icon let go there, as the
    /// zones drawn while it is dragged give it: None over this window's own toolbar (nothing
    /// happens, as for a drop on it); the edge strips, the quarters and middles of the docked
    /// views; anywhere else its own window.
    pub(crate) fn zone_at(&self, p: (f32, f32), window: &Window) -> Option<Zone> {
        use crate::rail_place::Edge;
        let (x, y) = p;
        let vw = f32::from(window.viewport_size().width);
        let body = self.body_rect(window);
        let ins = self.rail_insets();
        let (rx0, rx1) = (ins.left, vw - ins.right);
        let (ry0, ry1) = (body.y + ins.top, body.y + body.h - ins.bottom);
        // The row of the sides and the terminal ends where the bottom dock (and its grip) starts.
        let row_y1 = ry1 - self.bottom_taken(window);
        let in_row_y = y >= ry0 && y < row_y1;
        // Attached left or right, the toolbar runs the body's whole height (beside the dock too).
        let in_body_y = y >= body.y && y < body.y + body.h;
        let on_toolbar = match self.rail.edge() {
            Some(Edge::Left) => in_body_y && x < rx0,
            Some(Edge::Right) => in_body_y && x >= rx1,
            Some(Edge::Top) => y >= body.y && y < ry0,
            Some(Edge::Bottom) => y >= ry1 && y < body.y + body.h,
            None => false,
        };
        if on_toolbar {
            return None;
        }
        // The band along the bottom, under the terminal area, while no dock is drawn there.
        if left_panel::bottom_band_at(x, y, self.bottom_band_span(window), ry1) {
            return Some(Zone::Edge(Side::Bottom));
        }
        // In the bottom dock: its places across its span (the window's width, or from a toolbar
        // attached left or right to the other edge).
        let bottom_h = self.bottom_drawn_height(window);
        let (bx0, bx1) = self.bottom_span(window);
        if bottom_h > 0.0 && y >= ry1 - bottom_h && y < ry1 && x >= bx0 && x < bx1 {
            let fy = (y - (ry1 - bottom_h)) / bottom_h;
            let bw = bx1 - bx0;
            let fx = if bw > 1.0 { (x - bx0) / bw } else { 0.5 };
            return self.zone_in_side(Side::Bottom, fx, fy);
        }
        if !in_row_y || x < rx0 || x >= rx1 {
            return Some(Zone::OwnWindow);
        }
        if let Some(side) = left_panel::edge_at(x, rx0, rx1) {
            return Some(Zone::Edge(side));
        }
        let (l, r) = self.drawn_side_widths(window);
        let drawer = self.active_right_drawer_width(window);
        // The side under the pointer, from where it starts and how wide it is drawn.
        let side = if l > 0.0 && x < rx0 + l {
            Some((Side::Left, rx0, l))
        } else if r > 0.0 && x >= rx1 - drawer - r && x < rx1 - drawer {
            Some((Side::Right, rx1 - drawer - r, r))
        } else {
            None
        };
        let Some((side, x0, sw)) = side else {
            return Some(Zone::OwnWindow);
        };
        let frac = if row_y1 - ry0 > 1.0 {
            (y - ry0) / (row_y1 - ry0)
        } else {
            0.5
        };
        let fx = if sw > 1.0 { (x - x0) / sw } else { 0.5 };
        self.zone_in_side(side, fx, frac)
    }

    /// Where the band along the bottom runs across (window x), or None: not while a dock is
    /// drawn along the bottom (its own zones take the drops), else under the terminal area
    /// between the sides as drawn (`left_panel::bottom_band_span`).
    pub(super) fn bottom_band_span(&self, window: &Window) -> Option<(f32, f32)> {
        if self.bottom_drawn_height(window) > 0.0 {
            return None;
        }
        let vw = f32::from(window.viewport_size().width);
        let ins = self.rail_insets();
        let (l, r) = self.drawn_side_widths(window);
        let drawer = self.active_right_drawer_width(window);
        left_panel::bottom_band_span(ins.left, vw - ins.right, l, r + drawer)
    }

    /// The zone at `fx` of `side`'s width and `fy` of its height, as its bands were last drawn
    /// (for the layout it shows now; else an even split of it).
    fn zone_in_side(&self, side: Side, fx: f32, fy: f32) -> Option<Zone> {
        let (drawn_for, mut cols) = self.zone_bands[side.index()].borrow().clone();
        let shown = self.panel.sides.get(side);
        // Drawn for another layout of the side (other views, tabs or arrangement): not used.
        let stale = drawn_for != shown;
        if cols.is_empty() || stale {
            // Not drawn yet (or drawn before the side changed): the zones of an even split.
            cols = left_panel::even_columns(shown);
            if side == Side::Bottom {
                cols = left_panel::bottom_columns(cols);
            }
        }
        match left_panel::zone_in_columns(&cols, fx, fy) {
            Some(Some(z)) => Some(z),
            // Over a tab row: nothing happens (as for a drop on the row itself).
            Some(None) => None,
            None => Some(Zone::OwnWindow),
        }
    }

    /// The menu of the toolbar itself (its grip and its empty part): Attach left, right, top or
    /// bottom, and Float in its own window (every place but the one it is in).
    pub(super) fn open_rail_place_menu(
        &mut self,
        at: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Asked for in the floating toolbar's window: the menu opens in this root's window, at
        // the same place on screen.
        if self.foreign(window) {
            let from = crate::view_window::toolbar_rect(cx);
            self.in_own_window(true, cx, move |r, w, cx| {
                let at = Root::point_in_own_window(at, from, w);
                r.open_rail_place_menu(at, w, cx)
            });
            return;
        }
        let choices = crate::rail_place::menu_choices(self.rail);
        let items = rail_place_items(&choices);
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        let sub = cx.subscribe_in(
            &menu,
            window,
            move |this, _m, ev: &MenuEvent, window, cx| {
                if matches!(this.active_menu, Some(ActiveMenu::Rail { .. })) {
                    this.active_menu = None;
                }
                if let MenuEvent::Chosen(id) = ev
                    && let Some(c) = id
                        .strip_prefix("rail-place-")
                        .and_then(|n| n.parse::<usize>().ok())
                        .and_then(|n| choices.get(n).copied())
                {
                    cx.defer(move |cx| match c {
                        crate::rail_place::Place::Floating => {
                            crate::rail_window::float_at(None, cx)
                        }
                        attached => crate::rail_window::set(attached, cx),
                    });
                }
                this.sync_focus(window, cx);
                cx.notify();
            },
        );
        self.active_menu = Some(ActiveMenu::Rail { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// The side toolbar's "..." menu (a click on its grip): the AI assistant, Widgets and Fleet
    /// diff, which had no button, and "Move side toolbar..." (the menu of places).
    pub(super) fn open_rail_more_menu(
        &mut self,
        button: gpui::Bounds<gpui::Pixels>,
        press: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::entry_menus::RailMore;
        if self.foreign(window) {
            let from = crate::view_window::toolbar_rect(cx);
            self.in_own_window(true, cx, move |r, w, cx| {
                // The button was painted in the toolbar's own window: no second-press check.
                let press = Root::point_in_own_window(press, from, w);
                r.open_rail_more_menu(gpui::Bounds::default(), press, w, cx)
            });
            return;
        }
        if self.entry_press_closed_menu(button, press) {
            return;
        }
        let at = crate::ui::menu::menu_anchor_under(button, press);
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let items: Vec<MenuItem> = RailMore::ALL
            .into_iter()
            .map(|m| {
                let mut item = MenuItem::new(m.id(), m.label());
                if let Some(k) = m.action().and_then(|a| self.keymap.label(&a)) {
                    item = item.shortcut(k);
                }
                if m == RailMore::MoveToolbar {
                    item = item.separator();
                }
                item
            })
            .collect();
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            if matches!(this.active_menu, Some(ActiveMenu::Rail { .. })) {
                this.active_menu = None;
            }
            if matches!(ev, MenuEvent::Dismissed)
                && let Some(pos) = m.read(cx).dismissed_outside_at()
            {
                this.entry_menu_dismissed = Some((std::time::Instant::now(), pos));
            }
            this.intent = Some(Intent::ActivePane);
            this.sync_focus(window, cx);
            if let MenuEvent::Chosen(id) = ev
                && let Some(m) = RailMore::from_id(id)
            {
                match m.action() {
                    Some(a) => this.run_action(a, window, cx),
                    None => this.open_rail_place_menu(at, window, cx),
                }
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::Rail { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// The tab bar's menu button: sidebar, text size, themes, passwords and keys, logging, sync,
    /// "Report a problem" and "About" (`entry_menus::AppMenu`).
    pub(super) fn open_app_menu(
        &mut self,
        button: gpui::Bounds<gpui::Pixels>,
        press: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::entry_menus::AppMenuPage;
        if self.entry_press_closed_menu(button, press) {
            return;
        }
        let at = crate::ui::menu::menu_anchor_under(button, press);
        self.show_app_menu(AppMenuPage::Top, at, window, cx);
    }

    /// One list of the menu at `at`: the menu itself, or the list an entry of it opens.
    fn show_app_menu(
        &mut self,
        page: crate::entry_menus::AppMenuPage,
        at: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::entry_menus::AppMenu;
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        // The logging row says what the next click does for the active tab.
        let logging_on = self.ws.active_pane().is_some_and(|(_, ps)| {
            ps.view
                .terminal(cx)
                .is_some_and(|v| v.read(cx).log_status() != crate::streams::logging::LogStatus::Off)
        });
        let items = crate::entry_menus::app_menu_items(page, &self.keymap, logging_on);
        let submenu = page != crate::entry_menus::AppMenuPage::Top;
        let items = match page.parent_label() {
            Some(p) => crate::ui::menu::with_back_row(items, p),
            None => items,
        };
        let menu = cx.new(|cx| {
            let m = ContextMenu::new(items, at, self.palette, cx);
            if submenu { m.with_back() } else { m }
        });
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            if matches!(this.active_menu, Some(ActiveMenu::Rail { .. })) {
                this.active_menu = None;
            }
            if matches!(ev, MenuEvent::Dismissed)
                && let Some(pos) = m.read(cx).dismissed_outside_at()
            {
                this.entry_menu_dismissed = Some((std::time::Instant::now(), pos));
            }
            this.intent = Some(Intent::ActivePane);
            this.sync_focus(window, cx);
            if matches!(ev, MenuEvent::Chosen(id) if id == crate::ui::menu::BACK_ID) {
                this.show_app_menu(crate::entry_menus::AppMenuPage::Top, at, window, cx);
            } else if let MenuEvent::Chosen(id) = ev
                && let Some(m) = AppMenu::from_id(id)
            {
                match (m.action(), m.opens()) {
                    (Some(a), _) => this.run_action(a, window, cx),
                    (None, Some(next)) => this.show_app_menu(next, at, window, cx),
                    (None, None) => {}
                }
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::Rail { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// A press on `button` that closed the "More" or Split menu a moment ago opens nothing:
    /// the second press closes (`menu::toggle_click_closed_menu`, as for the "+" buttons).
    fn entry_press_closed_menu(
        &mut self,
        button: gpui::Bounds<gpui::Pixels>,
        press: gpui::Point<gpui::Pixels>,
    ) -> bool {
        match self.entry_menu_dismissed.take() {
            Some((when, pos)) => {
                crate::ui::menu::toggle_click_closed_menu(when.elapsed(), pos, press, button)
            }
            None => false,
        }
    }

    /// The tab bar's Split button: Split right, Split down, along the longer edge, beside a tab, and
    /// (for a pane whose plain split is not a local shell) the splits with a local shell.
    pub(super) fn open_split_menu(
        &mut self,
        button: gpui::Bounds<gpui::Pixels>,
        press: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::entry_menus::SplitEntry;
        if self.entry_press_closed_menu(button, press) {
            return;
        }
        let at = crate::ui::menu::menu_anchor_under(button, press);
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let tabs = self.ws.tabs.len();
        // A plain split of a remote pane opens another session to the host (a local pane its own
        // shell again): then the local-shell splits are entries of their own.
        let not_local = self.ws.active_pane().is_some_and(|(_, ps)| {
            let src = ps.split_source(cx);
            crate::term_menu::local_split_rows_shown(
                crate::tab_label::splits_to_same_host(&src),
                crate::tab_label::splits_to_same_target(&src).is_some(),
            )
        });
        let items: Vec<MenuItem> = SplitEntry::shown(not_local)
            .into_iter()
            .map(|e| {
                let mut item = MenuItem::new(e.id(), e.label());
                if let Some(k) = e.key(&self.keymap) {
                    item = item.shortcut(k);
                }
                if e == SplitEntry::RightLocal {
                    item = item.separator();
                }
                item.enabled(e != SplitEntry::WithTab || tabs > 1)
            })
            .collect();
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            if matches!(this.active_menu, Some(ActiveMenu::Rail { .. })) {
                this.active_menu = None;
            }
            if matches!(ev, MenuEvent::Dismissed)
                && let Some(pos) = m.read(cx).dismissed_outside_at()
            {
                this.entry_menu_dismissed = Some((std::time::Instant::now(), pos));
            }
            this.intent = Some(Intent::ActivePane);
            this.sync_focus(window, cx);
            if let MenuEvent::Chosen(id) = ev
                && let Some(e) = SplitEntry::from_id(id)
            {
                this.run_action(e.action(), window, cx);
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::Rail { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// The toolbar where this window draws it: on its edge when attached, nothing when floating
    /// (its own window draws it, `rail_window_content`).
    pub(super) fn rail(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let edge = self.rail.edge()?;
        Some(self.rail_el(Some(edge), cx))
    }

    /// What the floating toolbar's window shows (`rail_window`; drawn by the root of the terminal
    /// window used last): the toolbar, horizontal.
    pub(crate) fn rail_window_content(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.rail_el(None, cx)
    }

    /// While the toolbar's grip is dragged over this window: where it would attach if let go
    /// here (a band along that edge); nothing where it would float. Not for a grip dragged in
    /// the floating toolbar's window: this window's pointer is stale then
    /// (`rail_place::preview_edge`).
    pub(super) fn grip_preview(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        use crate::rail_place::{self, Edge, Place};
        if !self.rail_grip || !cx.has_active_drag() {
            return None;
        }
        let vp = window.viewport_size();
        let m = window.mouse_position();
        let body = self.body_rect(window);
        let edge = rail_place::preview_edge(
            self.rail,
            (f32::from(m.x), f32::from(m.y)),
            (f32::from(vp.width), f32::from(vp.height)),
            body,
        )?;
        let place = Place::Attached(edge);
        let p = self.palette;
        let t = rail_place::thickness(edge.orientation(), self.rail_labels());
        let band = div()
            .debug_selector(move || format!("rail-snap-{}", edge.key()))
            .absolute()
            .flex_center()
            .overflow_hidden()
            .border_1()
            .border_color(hsla(p.accent))
            .bg(crate::ui::palette::hsla_a(p.accent, 0.25))
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text))
            .child(place.menu_label());
        let band = match edge {
            Edge::Left => band.left_0().top(px(body.y)).w(px(t)).h(px(body.h)),
            Edge::Right => band.right_0().top(px(body.y)).w(px(t)).h(px(body.h)),
            Edge::Top => band.left_0().top(px(body.y)).w(px(body.w)).h(px(t)),
            Edge::Bottom => band
                .left_0()
                .top(px(body.y + body.h - t))
                .w(px(body.w))
                .h(px(t)),
        };
        Some(band.into_any_element())
    }

    /// The toolbar: one button per [`Icon`] (one Files icon for the three file views), always
    /// shown (also with the sides collapsed), then its grip. `edge` is where it is attached (None: in its own window); it runs along its edge
    /// (vertical on the left and right, horizontal on the top and bottom and when floating). A
    /// shown view has a filled background and a bar on the toolbar's outer side, so it never
    /// reads from colour alone. Icons only, or with their names (`ui.rail_labels`): under the
    /// icon when vertical, beside it when horizontal. The grip and the empty rest of the toolbar
    /// move it (drag) and say where to put it (right-click). Attached left with icons only it is
    /// the 38 px rail it always was (the end-to-end scripts click by position; none clicks the
    /// icons below Bookmarks, which moved up with the Files icon).
    fn rail_el(
        &self,
        edge: Option<crate::rail_place::Edge>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use crate::rail_place::{self, Edge, Orientation, metrics as m};
        use crate::ui::icons;
        let p = self.palette;
        let labels = self.rail_labels();
        let o = edge.map_or(Orientation::Horizontal, Edge::orientation);
        let vertical = o == Orientation::Vertical;
        let thick = rail_place::thickness(o, labels);
        let state = self.rail_state();
        let displayed = if self.server_visible() {
            self.active_host(cx).map(|a| a.0)
        } else {
            None
        };
        // Transfers running in every window: the number on the Files icon (History is its tab).
        let running = crate::window_hub::active_transfers_across_windows_with_local(
            Some((self.window_id, self.unified_active_transfers(cx))),
            cx,
        );
        // Server transfers waiting for their terminal: the tooltip of the Files icon, and its badge
        // when one of them failed.
        let unfocused = self.strip_unfocused(cx);
        let attention = self
            .docks_wanting_attention(cx)
            .iter()
            .any(|h| Some(h) != displayed.as_ref());
        let me = cx.entity();
        let mut col = div()
            .id("left-rail")
            .debug_selector(|| "left-rail".to_string())
            .flex_none()
            .flex_items_center()
            .gap(px(m::GAP))
            .bg(hsla(p.panel))
            .border_color(hsla(p.border))
            // An icon dropped back on the toolbar: nothing happens (elsewhere outside the zones
            // would give it its own window).
            .on_drop(cx.listener(|this, _d: &RailDrag, _, cx| {
                this.rail_drag = None;
                cx.notify();
            }))
            // Right-click on the toolbar itself (not on an icon): where to put it.
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                    this.open_rail_place_menu(ev.position, window, cx);
                    cx.stop_propagation();
                }),
            );
        col = if vertical {
            col.w(px(thick)).h_full().flex_col().pt(px(m::PAD))
        } else {
            col.h(px(thick)).w_full().flex_row().pl(px(m::PAD))
        };
        col = match edge {
            Some(Edge::Left) => col.border_r_1(),
            Some(Edge::Right) => col.border_l_1(),
            Some(Edge::Top) => col.border_b_1(),
            Some(Edge::Bottom) => col.border_t_1(),
            None => col,
        };
        for (i, v) in Icon::RAIL.into_iter().enumerate() {
            let files = v == Icon::Files;
            // In its own window it counts as shown (the mark), the tooltip says where. The Files
            // icon: shown while a file view is docked on screen (the ones in their own windows
            // do not count; a click would not touch them).
            let shown = match v {
                Icon::One(v) => state.is_shown(v) || state.floats.holds(v),
                Icon::Files => left_panel::files_docked(state),
            };
            let segs = match v {
                Icon::One(View::Bookmarks) => icons::BOOKMARK,
                Icon::One(View::Recent) => icons::RECENT,
                Icon::One(View::QuickCommands) => icons::QUICK_CMD,
                Icon::One(View::LocalFiles) => icons::LOCAL_COMPUTER,
                Icon::One(View::Transfers) => icons::TRANSFERS,
                Icon::Files | Icon::One(View::Files) => icons::FILES,
            };
            let color = hsla(if shown { p.selected_text } else { p.text_dim });
            let hover = p.hover;
            let mut tip = self.rail_tip(v, shown, files && attention, running);
            if files && let Some(note) = crate::transfer_strip::badge_note(unfocused) {
                tip.push_str(&note);
            }
            let mut item = div()
                .id(("rail-icon", i))
                .debug_selector(move || format!("rail-{}", v.key()))
                .relative()
                .flex_none()
                .flex_items_center()
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(hover)))
                .tooltip(crate::ui::tooltip::chrome_tooltip(tip, p))
                .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                    if !ev.standard_click() {
                        return;
                    }
                    this.rail_pick(v, window, cx);
                }))
                // Dragged: drop zones show at both edges and on the docked views
                // (`dock_edge_zones`, `zone_overlay`); back on the toolbar nothing happens,
                // anywhere else (also outside the window) gives the view its own window. From the
                // floating toolbar the drop is decided where it is let go (`rail_window::let_go`).
                .on_drag(RailDrag(v), {
                    let me = me.clone();
                    move |d: &RailDrag, _at, _w, cx| {
                        me.update(cx, |r, cx| {
                            r.rail_drag = Some(d.0);
                            cx.notify();
                        });
                        crate::ui::toolbar::make_drag_ghost(d.0.label().to_string(), p, cx)
                    }
                })
                .on_mouse_down(
                    gpui::MouseButton::Right,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                        this.open_rail_menu(v, ev.position, window, cx);
                        cx.stop_propagation();
                    }),
                );
            let icon = icons::icon_sized(segs, color, m::ICON);
            item = match (vertical, labels) {
                (true, false) => item.w_full().h(px(m::CELL)).justify_center().child(icon),
                (false, false) => item.h_full().w(px(m::CELL)).justify_center().child(icon),
                (true, true) => item
                    .w_full()
                    .h(px(m::LABELED_CELL_H))
                    .flex_col()
                    .justify_center()
                    .gap(px(3.0))
                    .child(icon)
                    .child(
                        div()
                            .max_w(px(thick - 6.0))
                            .truncate()
                            .text_size(px(m::UNDER_TEXT))
                            .text_color(color)
                            .child(v.label()),
                    ),
                (false, true) => item
                    .h_full()
                    .pl(px(8.0))
                    .pr(px(10.0))
                    .gap(px(6.0))
                    .child(icon)
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_size(px(m::SIDE_TEXT))
                            .text_color(color)
                            .child(v.label()),
                    ),
            };
            if shown {
                let mark = div()
                    .debug_selector(move || format!("rail-mark-{}", v.key()))
                    .absolute()
                    .bg(hsla(p.accent));
                // On the toolbar's outer side (the window's edge), along the button.
                let mark = match edge {
                    Some(Edge::Left) => mark.left_0().top(px(5.0)).bottom(px(5.0)).w(px(3.0)),
                    Some(Edge::Right) => mark.right_0().top(px(5.0)).bottom(px(5.0)).w(px(3.0)),
                    Some(Edge::Top) => mark.top_0().left(px(5.0)).right(px(5.0)).h(px(3.0)),
                    Some(Edge::Bottom) | None => {
                        mark.bottom_0().left(px(5.0)).right(px(5.0)).h(px(3.0))
                    }
                };
                item = item.bg(hsla(p.selected)).child(mark);
            }
            // On the left of the Files icon: the running count sits on its right.
            if files && attention {
                item = item.child(
                    div()
                        .absolute()
                        .top(px(3.0))
                        .left(px(5.0))
                        .text_size(px(11.0))
                        .text_color(hsla(p.accent))
                        .child("!"),
                );
            }
            // A number, not a colour alone: how many transfers run, in every window (History is
            // a tab of the Files icon); a failure waiting for its terminal turns it the failure
            // colour with a "!" (`files_badge`).
            if files && let Some(el) = self.files_badge(running.unfinished, unfocused, &p) {
                item = item.child(el);
            }
            col = col.child(item);
        }
        // The drag handle is the More button after the last icon; the empty rest
        // of the toolbar is part of it.
        let grip_drag = |id: &'static str| {
            let me = me.clone();
            div().id(id).debug_selector(move || id.to_string()).on_drag(
                crate::rail_window::RailGrip,
                move |_d, _at, _w, cx| {
                    me.update(cx, |r, cx| {
                        r.rail_grip = true;
                        cx.notify();
                    });
                    crate::ui::toolbar::make_drag_ghost("Side toolbar".to_string(), p, cx)
                },
            )
        };
        let rest = grip_drag("rail-rest").flex_1();
        let rest = if vertical {
            rest.w_full().min_h(px(0.0))
        } else {
            rest.h_full().min_w(px(0.0))
        };
        // A button with a name, so the three features that have no icon of their own can be
        // found: AI assistant, Widgets, Fleet diff. It is also the toolbar's drag handle (one button,
        // no second dotted grip): a click opens the menu, a drag moves the toolbar.
        let more_hover = p.hover;
        let more_cell = self.more_btn_bounds.clone();
        let more_cell2 = self.more_btn_bounds.clone();
        let more = grip_drag("rail-more")
            .relative()
            .flex_none()
            .flex_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(more_hover)))
            .tooltip(crate::ui::tooltip::chrome_tooltip(
                crate::entry_menus::MORE_TIP.to_string(),
                p,
            ))
            .child(
                gpui::canvas(move |b, _w, _cx| more_cell.set(b), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
                if ev.standard_click() {
                    let press = crate::ui::menu::press_position(ev);
                    this.open_rail_more_menu(more_cell2.get(), press, window, cx)
                }
            }))
            .child(icons::icon_sized(icons::MORE, hsla(p.text_dim), m::ICON));
        let more = if vertical {
            more.w_full().h(px(m::CELL))
        } else {
            more.h_full().w(px(m::CELL))
        };
        col.child(more).child(rest).into_any_element()
    }

    /// One half of the panel that is not the Files view.
    fn other_half(&self, slot: Slot) -> Div {
        match slot {
            Slot::Quick => div()
                .debug_selector(|| "left-quick-commands-body".to_string())
                .overflow_hidden()
                .child(self.quick_drawer.clone()),
            Slot::Transfers => div()
                .debug_selector(|| "left-transfers".to_string())
                .overflow_hidden()
                .children(self.transfers_panel.clone()),
            _ => div()
                .debug_selector(|| "left-bookmarks".to_string())
                .overflow_hidden()
                .child(self.sidebar.clone()),
        }
    }

    /// The whole content of one side: the views docked there, laid out by [`left_panel::plan`]
    /// when a browser is among them. While a rail icon is dragged, the quarters and middles of its
    /// views are drop zones over it; a place holding two or more views has a tab row at its top.
    pub(super) fn side_column(
        &mut self,
        side: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(state) = self.panel.side_state(side) else {
            self.zone_bands[side.index()].borrow_mut().1.clear();
            return div().into_any_element();
        };
        let mode = state.mode;
        let slots = mode.slots();
        let me = cx.entity();
        let other_slot = slots.iter().copied().find(|s| *s != Slot::Files);
        let files_first = slots.first() == Some(&Slot::Files);
        let part = slots.iter().find_map(|s| match s {
            Slot::Sidebar(p) => Some(*p),
            _ => None,
        });
        if let Some(part) = part {
            let stacked = slots.len() > 1;
            let save_refusal = self.active_tab_copy_refusal(super::tab_menu::TabCopy::SaveLayout);
            let ended = self.active_ended_bookmark(cx);
            self.sidebar.update(cx, |s, _| {
                s.set_ended_active_bookmark(ended);
                s.set_part(part);
                s.set_compact(stacked);
                s.set_save_layout_refusal(save_refusal);
            });
        }
        if slots.contains(&Slot::Quick) {
            self.sync_quick_drawer_bookmark(cx);
        }
        // The plan, from the size the side's body had when it last painted.
        let shown_remote = self.shown_remote(cx);
        let content = match other_slot {
            Some(Slot::Sidebar(_)) => self.sidebar.read(cx).content_height(),
            // The drawer takes whatever it is given.
            _ => 100_000.0,
        };
        // Render only notices that the Files side is stale; an event path stores the new one.
        if self.files_focus_stale(shown_remote.as_ref(), window, cx) {
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    r.sync_focus(window, cx);
                    cx.notify();
                })
            });
        }
        let (stack_cell, plan_cell) = (self.stack_cell(side).clone(), self.plan_cell(side).clone());
        let (w, h) = match stack_cell.get() {
            Some((_, _, w, h)) => (w, h),
            None if side == Side::Bottom => (
                self.side_drawn_width(side, window),
                self.bottom_drawn_height(window),
            ),
            None => (self.side_drawn_width(side, window), {
                let ins = self.rail_insets();
                left_panel::side_height(
                    self.body_rect(window).h,
                    ins.top + ins.bottom,
                    self.bottom_taken(window),
                )
            }),
        };
        let full_h = h;
        // What the remote side draws besides its usual parts (the row of open browsers, the
        // transfer strip, a banner of its connection): its height less its list's and the usual
        // parts', from the last draw.
        if mode.shows_server()
            && let (Some((_, _, _, side_h)), Some(list_h)) = (
                self.remote_side.get(),
                shown_remote
                    .as_ref()
                    .and_then(|(_, f)| f.read(cx).list_height()),
            )
        {
            use left_panel::metrics::{CRUMB, HEADER, STATUS};
            self.remote_extra = (side_h - list_h - CRUMB - HEADER - STATUS).max(0.0);
        }
        // This computer's strip under its list on this side: its least height grows by it (the
        // plan's `local_extra`), alone or with the Server list.
        let local_extra = match mode.browsers() {
            Some(left_panel::Browsers::Local | left_panel::Browsers::Both { .. })
                if self.local_strip_at() == crate::transfer_strip::LocalStripAt::Local =>
            {
                self.local_strip.get().map_or(0.0, |c| c.3)
            }
            _ => 0.0,
        };
        // The tab rows (a place that holds two or more views draws one) come off the height the
        // plan lays out, except the row of a place the plan folds or hides
        // (`left_panel::plan_with_tabs`): `h` from here on is what is left for the views
        // themselves, `full_h` the side's whole height.
        let (input, plan, kept) = left_panel::plan_with_tabs(&left_panel::DockInput {
            width: w,
            height: full_h,
            state,
            bookmarks_content: content,
            prefer_bookmarks: self.prefer_bookmarks,
            active: self.files_active,
            remote_extra: self.remote_extra,
            local_extra,
        });
        let h = input.height;
        plan_cell.set(Some((input, plan)));
        let tab_h = left_panel::metrics::TAB_ROW;
        let row_of = |v: View| if kept.contains(&v) { tab_h } else { 0.0 };
        // Two browsers in one files area: each place's row is drawn with its browser's half
        // (`files_view`), not across the top of the area.
        let shared_files = matches!(mode.browsers(), Some(left_panel::Browsers::Both { .. }));
        let rows_in = |slot: Slot| -> Vec<(View, Vec<View>)> {
            mode.tab_rows(slot)
                .into_iter()
                .filter(|(a, _)| kept.contains(a))
                .collect()
        };
        // The rows drawn in each slot, wherever in it (`first_tabs`: in the first one; a divider
        // below it is that much lower than the plan says).
        let slot_rows_h = |i: usize| {
            slots
                .get(i)
                .map_or(0.0, |s| rows_in(*s).len() as f32 * tab_h)
        };
        let (first_tabs, tabs_total) = (slot_rows_h(0), full_h - h);
        let mut top_rows = slots
            .iter()
            .map(|s| {
                if shared_files && *s == Slot::Files {
                    Vec::new()
                } else {
                    rows_in(*s)
                        .iter()
                        .map(|(a, t)| self.tab_row(*a, t, cx))
                        .collect::<Vec<_>>()
                }
            })
            .collect::<Vec<_>>()
            .into_iter();
        let (rows_a, rows_b) = (
            top_rows.next().unwrap_or_default(),
            top_rows.next().unwrap_or_default(),
        );
        let browser_rows: Vec<(View, gpui::AnyElement)> = if shared_files {
            rows_in(Slot::Files)
                .iter()
                .map(|(a, t)| (*a, self.tab_row(*a, t, cx)))
                .collect()
        } else {
            Vec::new()
        };
        // The Transfers view lives only while it is drawn (not folded to a bar).
        self.sync_transfers_panel_with(Some((side, plan)), cx);

        // While a rail icon is dragged: the quarters and middles of this side's views take a
        // drop; the tab rows do not (a tab let go on its own row is a click that moved a few
        // pixels: nothing happens). Each place's stretch of the height is the one drawn.
        let dragging = self.rail_drag.is_some() && cx.has_active_drag();
        let note = if plan.side_by_side_refused {
            left_panel::metrics::NOTE_BAR
        } else {
            0.0
        };
        let head = left_panel::metrics::TOOLBAR + note;
        // Two places side by side: each column the whole height, with its row at its top (any
        // two places) or under the files toolbar (the browser pair).
        let layout = if plan.columns.is_some() {
            left_panel::SpanLayout::Columns { rows_at: 0.0 }
        } else if slots.len() == 2 {
            if !mode.shows_files() {
                left_panel::SpanLayout::Slots {
                    fixed: left_panel::pair_sizes(h, state.split).0,
                    fixed_first: true,
                    divider: true,
                }
            } else {
                // The Files view takes the rest (the other view its planned size, or the bar);
                // with the Files view hidden, the other view takes it all.
                let files_hidden = plan.files == Part::Hidden;
                left_panel::SpanLayout::Slots {
                    fixed: if files_hidden {
                        0.0
                    } else {
                        plan.bookmarks.size()
                    },
                    fixed_first: files_first == files_hidden,
                    divider: plan.bookmarks.is_shown() && plan.files.is_shown(),
                }
            }
        } else if shared_files && !plan.side_by_side {
            let (first, second) = if plan.local_first {
                (plan.local, plan.remote)
            } else {
                (plan.remote, plan.local)
            };
            left_panel::SpanLayout::FilesStacked {
                head,
                first,
                second,
            }
        } else if shared_files {
            left_panel::SpanLayout::Columns { rows_at: head }
        } else {
            left_panel::SpanLayout::OneList
        };
        let spans = left_panel::place_spans(
            mode.first(),
            mode.second().map(|b| (b, row_of(b))),
            row_of(mode.first()),
            full_h,
            layout,
        );
        // The columns' widths as drawn: the two places', or the two browsers' in the order of
        // their views.
        let widths = plan.columns.or_else(|| {
            (shared_files && plan.side_by_side).then(|| {
                let (l, r) = (plan.local.size(), plan.remote.size());
                if plan.local_first { (l, r) } else { (r, l) }
            })
        });
        let cols = left_panel::band_columns(&spans, widths);
        // Along the bottom the places sit side by side: no stacking quarters there.
        let cols = if side == Side::Bottom {
            left_panel::bottom_columns(cols)
        } else {
            cols
        };
        // Kept for an icon let go here from the floating toolbar (`zone_at`).
        self.zone_bands[side.index()].replace((Some(mode), cols.clone()));
        let zones = dragging.then(|| self.zone_overlay(cols, cx));

        let mut body = div()
            .relative()
            .size_full()
            .vbox()
            .overflow_hidden()
            .child(Self::measure(stack_cell.clone(), me.clone()));
        let (stack_id, stack_drag) = match side {
            Side::Left => ("left-stack", DRAG_LEFT),
            Side::Right => ("right-stack", DRAG_RIGHT),
            Side::Bottom => ("bottom-stack", DRAG_BOTTOM),
        };

        // Two places side by side (not the browser pair, whose one files area lays its two
        // browsers out itself): a column each, its tab row at its top, a divider between them.
        if let (Some((first_w, _)), [a, b]) = (plan.columns, &slots[..]) {
            let (beside_id, beside_drag) = match side {
                Side::Left => ("left-beside", DRAG_LEFT_BESIDE),
                Side::Right => ("right-beside", DRAG_RIGHT_BESIDE),
                Side::Bottom => ("bottom-beside", DRAG_BOTTOM_BESIDE),
            };
            let mut cells: Vec<gpui::AnyElement> = Vec::with_capacity(2);
            for (k, (slot, rows)) in [(*a, rows_a), (*b, rows_b)].into_iter().enumerate() {
                let content = if slot == Slot::Files {
                    // The toolbar is as wide as its column.
                    let col_w = match plan.columns {
                        Some((fw, _)) if k == 0 => fw,
                        Some((_, sw)) => sw,
                        None => self.side_drawn_width(side, window),
                    };
                    let files =
                        self.files_view(side, &plan, shown_remote.as_ref(), Vec::new(), col_w, cx);
                    div()
                        .debug_selector(|| "left-files".to_string())
                        .size_full()
                        .overflow_hidden()
                        .child(files)
                        .into_any_element()
                } else {
                    self.other_half(slot).size_full().into_any_element()
                };
                let col = div()
                    .debug_selector(move || format!("{beside_id}-{k}"))
                    .h_full()
                    .min_w(px(0.0))
                    .vbox()
                    .overflow_hidden()
                    .children(rows)
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.0))
                            .overflow_hidden()
                            .child(content),
                    );
                cells.push(if k == 0 {
                    col.w(px(first_w)).flex_none().into_any_element()
                } else {
                    col.flex_1().into_any_element()
                });
            }
            let mut cells = cells.into_iter();
            let stack = stack_cell.clone();
            let (d1, d2, d3) = (me.clone(), me.clone(), me.clone());
            let row = div()
                .flex_1()
                .min_h(px(0.0))
                .hbox()
                .children(cells.next())
                .child(self.divider(
                    beside_id,
                    beside_drag,
                    Axis::Horizontal,
                    false,
                    move |x, _w, cx| {
                        let Some((left, _, w, _)) = stack.get() else {
                            return;
                        };
                        let f =
                            left_panel::split_from_pointer(x, left, w - left_panel::metrics::GRIP);
                        d1.update(cx, |r, cx| {
                            *r.panel.beside_split_mut(side) = f;
                            cx.notify();
                        })
                    },
                    move |_w, cx| d2.update(cx, |r, cx| r.save_panel(cx)),
                    move |dx, _w, cx| {
                        d3.update(cx, |r, cx| {
                            let w = r.stack_cell(side).get().map_or(400.0, |m| m.2);
                            let s = r.panel.beside_split(side);
                            *r.panel.beside_split_mut(side) = left_panel::clamp_split(f64::from(
                                s + dx / (w - left_panel::metrics::GRIP).max(1.0),
                            ));
                            r.save_panel(cx);
                            cx.notify();
                        })
                    },
                ))
                .children(cells.next());
            return body.child(row).children(zones).into_any_element();
        }

        // Two views that are not the Files view: stacked with a divider, or one alone.
        if !mode.shows_files() {
            let (stack, last) = (stack_cell.clone(), plan_cell.clone());
            let (d1, d2, d3) = (me.clone(), me.clone(), me.clone());
            let two: Vec<Slot> = slots.clone();
            if let [a, b] = two[..] {
                let (ha, _) = left_panel::pair_sizes(h, state.split);
                body = body
                    .children(rows_a)
                    .child(self.other_half(a).h(px(ha)).flex_none())
                    .child(self.divider(
                        stack_id,
                        stack_drag,
                        Axis::Vertical,
                        false,
                        move |y, _w, cx| {
                            let (Some((_, top, _, height)), Some(_)) = (stack.get(), last.get())
                            else {
                                return;
                            };
                            // Measured without the tab rows (the plan's height).
                            let f =
                                left_panel::pair_split_at(y - first_tabs, top, height - tabs_total);
                            d1.update(cx, |r, cx| {
                                *r.panel.split_mut(side) = f;
                                cx.notify();
                            })
                        },
                        move |_w, cx| d2.update(cx, |r, cx| r.save_panel(cx)),
                        move |dy, _w, cx| {
                            d3.update(cx, |r, cx| {
                                let s = r.panel.split(side);
                                *r.panel.split_mut(side) = left_panel::clamp_split(f64::from(
                                    s + dy / (h - left_panel::metrics::GRIP).max(1.0),
                                ));
                                r.save_panel(cx);
                                cx.notify();
                            })
                        },
                    ))
                    .children(rows_b)
                    .child(self.other_half(b).flex_1().min_h(px(0.0)));
            } else if let Some(a) = two.first() {
                body = body
                    .children(rows_a)
                    .child(self.other_half(*a).flex_1().min_h(px(0.0)));
            }
            return body.children(zones).into_any_element();
        }

        // The Files view, alone or with one other view above or below it.
        let bar_text = match other_slot {
            Some(Slot::Quick) => "Quick commands",
            Some(Slot::Transfers) => "Transfer history",
            Some(Slot::Sidebar(left_panel::SidebarPart::Recent)) => "Recent",
            _ => "Bookmarks",
        };
        let other_child: Option<gpui::AnyElement> = match (plan.bookmarks, other_slot) {
            (Part::Hidden, _) | (_, None) => None,
            (Part::Bar, _) => Some(self.collapsed_bar("left-bookmarks-bar", bar_text, cx, |r| {
                r.prefer_bookmarks = true
            })),
            (Part::Shown(bh), Some(slot)) => {
                let half = self.other_half(slot);
                Some(
                    if plan.files == Part::Hidden {
                        half.flex_1().min_h(px(0.0))
                    } else {
                        half.h(px(bh)).flex_none()
                    }
                    .into_any_element(),
                )
            }
        };
        let divider_child: Option<gpui::AnyElement> = (plan.bookmarks.is_shown()
            && plan.files.is_shown())
        .then(|| {
            let (stack, last) = (stack_cell.clone(), plan_cell.clone());
            let (d1, d2, d3) = (me.clone(), me.clone(), me.clone());
            let last2 = last.clone();
            self.divider(
                stack_id,
                stack_drag,
                Axis::Vertical,
                false,
                // The other half follows the pointer between its least height and what it
                // has to show; the fraction saved is the one drawn (no dead zone past the
                // content). With the Files view on top the pointer is measured from below.
                move |y, _w, cx| {
                    let (Some((_, top, _, _)), Some((input, _))) = (stack.get(), last.get()) else {
                        return;
                    };
                    // Measured without the tab rows: `input.height` is the plan's.
                    let y = y - first_tabs;
                    let y = if files_first {
                        left_panel::mirrored_pointer(y, top, input.height)
                    } else {
                        y
                    };
                    let f = left_panel::bookmarks_split_at(y, top, &input);
                    d1.update(cx, |r, cx| {
                        *r.panel.split_mut(side) = f;
                        cx.notify();
                    })
                },
                move |_w, cx| d2.update(cx, |r, cx| r.save_panel(cx)),
                // A nudge moves from where the divider is drawn.
                move |dy, _w, cx| {
                    let Some((input, plan)) = last2.get() else {
                        return;
                    };
                    let dy = if files_first { -dy } else { dy };
                    let f = left_panel::bookmarks_split_at(plan.bookmarks.size() + dy, 0.0, &input);
                    d3.update(cx, |r, cx| {
                        *r.panel.split_mut(side) = f;
                        r.save_panel(cx);
                        cx.notify();
                    })
                },
            )
        });
        let files_name = match mode.browsers() {
            Some(left_panel::Browsers::Local) => View::LocalFiles.label(),
            Some(left_panel::Browsers::Remote) => View::Files.label(),
            _ => "Files",
        };
        let files_child: Option<gpui::AnyElement> = match plan.files {
            Part::Hidden => None,
            Part::Bar => Some(self.collapsed_bar("left-files-bar", files_name, cx, |r| {
                r.prefer_bookmarks = false
            })),
            Part::Shown(_) => {
                let files = self.files_view(
                    side,
                    &plan,
                    shown_remote.as_ref(),
                    browser_rows,
                    self.side_drawn_width(side, window),
                    cx,
                );
                Some(
                    div()
                        .debug_selector(|| "left-files".to_string())
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_hidden()
                        .child(files)
                        .into_any_element(),
                )
            }
        };
        // Each slot's tab rows at its top (`rows_a` above the first slot, `rows_b` the second).
        if files_first {
            body = body
                .children(rows_a)
                .children(files_child)
                .children(divider_child)
                .children(rows_b)
                .children(other_child);
        } else {
            body = body
                .children(rows_a)
                .children(other_child)
                .children(divider_child)
                .children(rows_b)
                .children(files_child);
        }
        body.children(zones).into_any_element()
    }

    /// The drop zones over a side while a rail icon is dragged: a column per place side by side
    /// (one column for places stacked), each its share of the width wide. In a column, the left
    /// and right quarters put the view beside a place (one band per place), and the middle half
    /// has one band per zone top to bottom, each its share of the height high. `cols` are heights
    /// in pixels (`left_panel::band_columns`); a gap (a tab row) is an empty stretch in all three
    /// that takes no drop, so the row under it does (and cancels).
    fn zone_overlay(
        &self,
        cols: Vec<left_panel::BandColumn>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mut out = div().absolute().top_0().left_0().size_full().hbox();
        let dragged = self.rail_drag;
        let q = left_panel::BESIDE_SHARE;
        let state = self.rail_state();
        let files_drag = dragged == Some(Icon::Files);
        for (width, bands) in cols {
            let total: f32 = bands.iter().map(|b| b.1).sum::<f32>().max(1.0);
            let mut column = div().flex_none().h_full().w(gpui::relative(width)).hbox();
            for (k, strip) in left_panel::column_strips(&bands).into_iter().enumerate() {
                let mut part = div()
                    .flex_none()
                    .h_full()
                    .w(gpui::relative(if k == 1 { 1.0 - 2.0 * q } else { q }))
                    .vbox();
                for (z, len) in strip {
                    let share = len / total;
                    let Some(z) = z else {
                        part = part.child(div().flex_none().w_full().h(gpui::relative(share)));
                        continue;
                    };
                    // Bookmarks and Recent are one list: beside each other they stack.
                    let one_list = |v: View| matches!(dragged, Some(Icon::One(d)) if left_panel::draws_as_one(d, v));
                    // A Files drag over a file view's quarter: the file views gather against
                    // the side's other place (`left_panel::files_place`).
                    let file_quarter =
                        |v: View| files_drag && v.family() == left_panel::Family::Files;
                    let partner = |v: View| left_panel::files_stack_partner(state, v);
                    let label = match z {
                        Zone::Above(v) | Zone::Below(v) | Zone::Left(v) | Zone::Right(v)
                            if file_quarter(v) =>
                        {
                            match (partner(v), z) {
                                (Some(o), Zone::Above(_)) => format!("Stack above {}", o.label()),
                                (Some(o), Zone::Below(_)) => format!("Stack below {}", o.label()),
                                (Some(o), Zone::Left(_)) => format!("Put left of {}", o.label()),
                                (Some(o), _) => format!("Put right of {}", o.label()),
                                (None, _) => "Gather files here".to_string(),
                            }
                        }
                        Zone::Above(v) => format!("Stack above {}", v.label()),
                        // The same family joins as a tab, another takes its place
                        // (`left_panel::place`).
                        Zone::Middle(v)
                            if dragged.is_none_or(|d| match d {
                                Icon::One(d) => left_panel::middle_joins(d, v),
                                Icon::Files => v.family() == left_panel::Family::Files,
                            }) =>
                        {
                            format!("Tab with {}", v.label())
                        }
                        Zone::Middle(v) => format!("Replace {}", v.label()),
                        Zone::Below(v) => format!("Stack below {}", v.label()),
                        Zone::Left(v) if one_list(v) => format!("Stack above {}", v.label()),
                        Zone::Right(v) if one_list(v) => format!("Stack below {}", v.label()),
                        Zone::Left(v) => format!("Put left of {}", v.label()),
                        Zone::Right(v) => format!("Put right of {}", v.label()),
                        Zone::Edge(_) | Zone::OwnWindow => continue,
                    };
                    part = part.child(
                        self.zone_band(z, label, cx)
                            .h(gpui::relative(share))
                            .w_full(),
                    );
                }
                column = column.child(part);
            }
            out = out.child(column);
        }
        out.into_any_element()
    }

    /// One drop zone: a tinted band with what a drop there does; brighter while the dragged icon
    /// is over it.
    fn zone_band(&self, z: Zone, label: String, cx: &mut Context<Self>) -> Div {
        let p = self.palette;
        let (tint, over) = (
            crate::ui::palette::hsla_a(p.accent, 0.12),
            crate::ui::palette::hsla_a(p.accent, 0.35),
        );
        div()
            .flex_none()
            .flex_center()
            .overflow_hidden()
            .border_1()
            .border_color(hsla(p.accent))
            .bg(tint)
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text))
            .child(label)
            .drag_over::<RailDrag>(move |s, _, _, _| s.bg(over))
            .on_drop(
                cx.listener(move |this, d: &RailDrag, window, cx| {
                    this.rail_drop(d.0, z, window, cx)
                }),
            )
    }

    /// The row of tabs at the top of a place that holds two or more views (`tabs`, in rail
    /// order; `active` the one drawn): one tab per view with its name, the drawn one marked. A
    /// click shows that view (`left_panel::select_tab`); a drag moves it exactly as a drag of its
    /// rail icon does (the same `RailDrag`, so every drop zone and the own-window drop take it);
    /// the x on a tab hides that view (`left_panel::close_tab`; its icon brings it back).
    fn tab_row(&self, active: View, tabs: &[View], cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let hover = p.hover;
        let me = cx.entity();
        let mut row = div()
            .debug_selector(move || format!("tab-row-{}", active.key()))
            .h(px(left_panel::metrics::TAB_ROW))
            .w_full()
            .flex_none()
            .hbox()
            .border_b_1()
            .border_color(hsla(p.border))
            .overflow_hidden()
            // A tab (or an icon) let go on a tab row: nothing happens, as on the rail. A click
            // on a tab that moved a few pixels is a drag that ends here; the drop zones leave the
            // rows out (`left_panel::side_bands`), so it never splits the place.
            .on_drop(cx.listener(|this, _d: &RailDrag, _, cx| {
                this.rail_drag = None;
                cx.notify();
            }));
        for &v in tabs {
            let on = v == active;
            let close = div()
                .id(("panel-tab-close", v.index()))
                .debug_selector(move || format!("panel-tab-close-{}", v.key()))
                .flex_none()
                .px(px(3.0))
                .rounded(px(R_CONTROL))
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(hover)))
                .tooltip(crate::ui::tooltip::chrome_tooltip(
                    format!("Hide {} (its icon brings it back)", v.label()),
                    p,
                ))
                .child("\u{00d7}")
                .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.tab_close(v, window, cx);
                }));
            let mut tab = div()
                .id(("panel-tab", v.index()))
                .debug_selector(move || format!("panel-tab-{}", v.key()))
                .relative()
                .h_full()
                .min_w(px(0.0))
                .hbox_center()
                .gap(px(4.0))
                .pl(px(8.0))
                .pr(px(4.0))
                .border_r_1()
                .border_color(hsla(p.border))
                .text_size(px(T_SMALL))
                .text_color(hsla(if on { p.text } else { p.text_dim }))
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(hover)))
                .tooltip(crate::ui::tooltip::chrome_tooltip(
                    format!(
                        "{}. Click: show it. Drag: move it as its icon does (another place, a side's edge, or its own window).",
                        v.label()
                    ),
                    p,
                ))
                .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                    if !ev.standard_click() {
                        return;
                    }
                    this.tab_pick(v, window, cx);
                }))
                .on_drag(RailDrag(Icon::One(v)), {
                    let me = me.clone();
                    move |d: &RailDrag, _at, _w, cx| {
                        me.update(cx, |r, cx| {
                            r.rail_drag = Some(d.0);
                            cx.notify();
                        });
                        crate::ui::toolbar::make_drag_ghost(d.0.label().to_string(), p, cx)
                    }
                })
                .child(div().min_w(px(0.0)).truncate().child(v.label()))
                .child(close);
            if on {
                // The drawn one: the selected background and an accent line along its foot.
                tab = tab.bg(hsla(p.selected)).child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .h(px(2.0))
                        .bg(hsla(p.accent)),
                );
            }
            row = row.child(tab);
        }
        row.into_any_element()
    }

    /// A click on the tab of `v`: it becomes the drawn view of its place.
    fn tab_pick(&mut self, v: View, window: &mut Window, cx: &mut Context<Self>) {
        // Before the first read: done again on the layout read (`panel_or_later`).
        if self.panel_or_later(move |r, w, cx| r.tab_pick(v, w, cx)) {
            return;
        }
        let s = self.rail_state();
        let next = left_panel::select_tab(s, v);
        if next != s {
            self.apply_rail(next, window, cx);
        }
    }

    /// The x on the tab of `v`: the view leaves its place, hidden.
    fn tab_close(&mut self, v: View, window: &mut Window, cx: &mut Context<Self>) {
        // Before the first read: done again on the layout read (`panel_or_later`).
        if self.panel_or_later(move |r, w, cx| r.tab_close(v, w, cx)) {
            return;
        }
        let s = self.rail_state();
        let next = left_panel::close_tab(s, v);
        if next != s {
            self.apply_rail(next, window, cx);
        }
    }

    /// The strips at the window's left and right edges while a rail icon is dragged: a drop
    /// there docks the view alone on that side. Drawn over the window's body row (the caller puts
    /// them last, so they are above the sides' own zones). The band along the bottom is
    /// [`Root::bottom_edge_zone`].
    pub(super) fn dock_edge_zones(&self, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        if self.rail_drag.is_none() || !cx.has_active_drag() {
            return Vec::new();
        }
        const STRIP: f32 = left_panel::EDGE_STRIP;
        // Drawn in the body row, which is inside a toolbar attached left or right.
        Side::BOTH
            .into_iter()
            .map(|side| {
                let band = self
                    .zone_band(Zone::Edge(side), self.edge_label(side), cx)
                    .debug_selector(move || match side {
                        Side::Right => "dock-edge-right".to_string(),
                        _ => "dock-edge-left".to_string(),
                    })
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .w(px(STRIP))
                    .occlude();
                match side {
                    Side::Right => band.right_0(),
                    _ => band.left_0(),
                }
                .into_any_element()
            })
            .collect()
    }

    /// The band along the window's bottom edge while a rail icon is dragged ("Dock along the
    /// bottom", or "Add along the bottom" when the bottom dock shows something the drop is
    /// added to): over the bottom of the body (the bottom dock when it is drawn), above a toolbar
    /// attached at the bottom, between the left and right edge strips (they keep the corners;
    /// `left_panel::bottom_band_at` is the same rule for a drop from another window).
    pub(super) fn bottom_edge_zone(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if self.rail_drag.is_none() || !cx.has_active_drag() {
            return None;
        }
        // Window x; the column it is drawn in starts inside a toolbar attached left (at 0 else).
        let (a, b) = self.bottom_band_span(window)?;
        let ins = self.rail_insets();
        Some(
            self.zone_band(Zone::Edge(Side::Bottom), self.edge_label(Side::Bottom), cx)
                .debug_selector(|| "dock-bottom-band".to_string())
                .absolute()
                .left(px(a - ins.left))
                .w(px(b - a))
                .bottom(px(ins.bottom))
                .h(px(left_panel::BOTTOM_BAND))
                .occlude()
                .into_any_element(),
        )
    }

    /// What a drop on the edge strip of `side` says it does: dock there, or add to what is
    /// there (`left_panel::edge_adds`).
    fn edge_label(&self, side: Side) -> String {
        let state = self.rail_state();
        let adds = self.rail_drag.is_some_and(|d| match d {
            Icon::One(v) => left_panel::edge_adds(state, side, v),
            Icon::Files => left_panel::files_edge_adds(state, side),
        });
        match (side, adds) {
            (Side::Left, false) => "Dock left",
            (Side::Right, false) => "Dock right",
            (Side::Bottom, false) => "Dock along the bottom",
            (Side::Left, true) => "Add to left side",
            (Side::Right, true) => "Add to right side",
            (Side::Bottom, true) => "Add along the bottom",
        }
        .to_string()
    }

    /// The one transfer strip under This computer and Server side by side (the owner's design,
    /// step 5): across both lists, one list of the rows of either, each row with its direction;
    /// the strips' own rules (leaving, failed rows, "+N more") are unchanged.
    /// Drawn only when both lists are (`left_panel::strips_for`), so This computer's strip is
    /// never also under the Server list (`local_strip_at` is `Local` then) and no transfer shows
    /// twice. Measured as This computer's strip is: its height is in the plan (`local_extra`),
    /// so both lists keep their rows above it.
    fn merged_strip_el(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        // One strip of its own (`StripList::Both`): one list of rows, one row limit, one "+N
        // more" and one expanded state; what it shows follows the Server list's terminal.
        let list = crate::transfer_strip::StripList::Both(self.server_shown(cx));
        let both = self.strips.both.clone();
        both.update(cx, |s, cx| s.set_list(list, cx));
        div()
            .debug_selector(|| "files-merged-strip".to_string())
            .relative()
            .flex_none()
            .w_full()
            .vbox()
            .child(Self::measure(self.local_strip.clone(), cx.entity()))
            .child(both)
            .into_any_element()
    }

    /// One browser of the Files view, wrapped so a click into it makes it the side the toolbar
    /// acts on. `own_strip`: its transfer strip under it (not when the pair draws one merged
    /// strip under both, `left_panel::strips_for`).
    fn side_el(
        &mut self,
        which: Which,
        own_strip: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (id, inner) = match which {
            Which::Local => ("files-local-side", self.local_body()),
            Which::Remote => ("files-remote-side", self.remote_body(cx)),
        };
        let mut el = div()
            .id(id)
            .debug_selector(move || id.to_string())
            .relative()
            .size_full()
            .capture_any_mouse_down(cx.listener(
                move |r, _e: &gpui::MouseDownEvent, window, cx| {
                    r.set_files_active(which, window, cx)
                },
            ));
        if which == Which::Remote {
            // Its height, for what it draws besides its list (`remote_extra` of the plan).
            el = el.child(Self::measure(self.remote_side.clone(), cx.entity()));
        }
        // The running transfers of this list under it (no space when there are none). This
        // computer's is measured: its height goes in the plan (`local_extra`).
        if !own_strip {
            return el
                .vbox()
                .child(div().flex_1().min_h(px(0.0)).w_full().child(inner))
                .into_any_element();
        }
        let mut strip = self.strip_el(which, cx);
        if which == Which::Local {
            strip = div()
                .relative()
                .flex_none()
                .w_full()
                .child(Self::measure(self.local_strip.clone(), cx.entity()))
                .child(strip)
                .into_any_element();
        }
        el.vbox()
            .child(div().flex_1().min_h(px(0.0)).w_full().child(inner))
            .child(strip)
            .into_any_element()
    }

    /// The files area: the one toolbar, the note when side by side does not fit, and the
    /// browsers of the shown views (Server, This computer) as the plan says.
    fn files_view(
        &mut self,
        side: Side,
        plan: &left_panel::DockPlan,
        shown_remote: Option<&(usize, Entity<crate::files::FilesView>)>,
        browser_rows: Vec<(View, gpui::AnyElement)>,
        toolbar_w: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = self.palette;
        let both = self.both_browsers();
        // The tab rows of the browsers' places when both share this area (keyed by the drawn
        // browser): each is drawn at the top of its browser's half, so it is clear which place
        // it belongs to, also side by side. A folded browser's row is not among them.
        let mut browser_rows = browser_rows;
        let mut row_for = |w: Which| -> Option<gpui::AnyElement> {
            let v = match w {
                Which::Local => View::LocalFiles,
                Which::Remote => View::Files,
            };
            let i = browser_rows.iter().position(|(a, _)| *a == v)?;
            Some(browser_rows.remove(i).1)
        };
        let tab_h = left_panel::metrics::TAB_ROW;
        let me = cx.entity();
        // Side by side chosen but the panel is too narrow: one line says why they are stacked
        // (its height is in the plan, `metrics::NOTE_BAR`).
        let note = plan.side_by_side_refused.then(|| {
            let (note, tip) = left_panel::stacked_note(side);
            div()
                .debug_selector(|| "files-sbs-refused-line".to_string())
                .h(px(left_panel::metrics::NOTE_BAR))
                .flex_none()
                .hbox_center()
                .px(px(6.0))
                .overflow_hidden()
                .border_b_1()
                .border_color(hsla(p.border))
                .child(
                    crate::ui::ellipsis::fitted("files-sbs-refused", note, tip, p)
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim)),
                )
        });
        let toolbar = self.files_toolbar(self.acting_on(side), toolbar_w, shown_remote, cx);

        // Mark the side the toolbar acts on, and tell the remote browser it is docked.
        let acting = self.acting_side();
        if let Some((l, _)) = &self.local {
            let on = both && acting == Which::Local;
            l.update(cx, |v, _| v.set_marked(on));
        }
        self.mark_docked_remote(shown_remote, both && acting == Which::Remote, cx);

        let mut area = div()
            .relative()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .overflow_hidden();
        // Measured only where both browsers are (one side at most): two measures writing one
        // cell would take turns.
        if both {
            area = area.child(Self::measure(self.files_stack.clone(), me.clone()));
        }
        area = if plan.side_by_side {
            area.flex_row()
        } else {
            area.flex_col()
        };
        // Only one fits: the small switch says which is shown and brings up the other.
        if plan.local == Part::Bar || plan.remote == Part::Bar {
            let shown_local = plan.local.is_shown();
            let sw = |w: Which| -> SegPick {
                let this = me.clone();
                Rc::new(move |_e, window, cx| {
                    this.update(cx, |r, cx| r.set_files_active(w, window, cx))
                })
            };
            // In the order of the two views, as the lists are when both fit.
            let local_item = ("This computer".into(), shown_local, sw(Which::Local));
            let server_item = ("Server".into(), !shown_local, sw(Which::Remote));
            let items = if plan.local_first {
                vec![local_item, server_item]
            } else {
                vec![server_item, local_item]
            };
            area = area.child(
                div()
                    .debug_selector(|| "files-short-switch".to_string())
                    .h(px(left_panel::metrics::BAR))
                    .flex_none()
                    .hbox_center()
                    .gap(px(6.0))
                    .px(px(6.0))
                    .overflow_hidden()
                    .border_b_1()
                    .border_color(hsla(p.border))
                    .child(crate::ui::widgets::segment_bar("files-short", &p, items))
                    .child({
                        let (note, tip) = left_panel::notes::ONE_AT_A_TIME;
                        crate::ui::ellipsis::fitted("files-short-note", note, tip, p)
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                    }),
            );
        }
        let both_shown = plan.local.is_shown() && plan.remote.is_shown();
        // The two lists side by side: one strip under the pair across both, with the rows of
        // either (`left_panel::strips_for`); neither list draws its own.
        let merged = left_panel::strips_for(plan) == left_panel::StripsAt::Merged;
        // The two browsers in the order of their views: the first one has a fixed size (the
        // split is its share), the second takes the rest.
        let (first, first_part, second, second_part) = if plan.local_first {
            (Which::Local, plan.local, Which::Remote, plan.remote)
        } else {
            (Which::Remote, plan.remote, Which::Local, plan.local)
        };
        // Each half: its place's tab row (if any) above the browser.
        let with_row = |row: Option<gpui::AnyElement>, el: gpui::AnyElement| {
            div()
                .size_full()
                .vbox()
                .children(row)
                .child(div().flex_1().min_h(px(0.0)).overflow_hidden().child(el))
        };
        // The rows in the stacked halves (the plan's sizes leave them out; the inner divider
        // is measured without them).
        let (first_row, second_row) = (
            row_for(first).filter(|_| first_part.is_shown()),
            row_for(second).filter(|_| second_part.is_shown()),
        );
        let (first_row_h, rows_h) = {
            let a = if first_row.is_some() { tab_h } else { 0.0 };
            let b = if second_row.is_some() { tab_h } else { 0.0 };
            if plan.side_by_side {
                (0.0, 0.0)
            } else {
                (a, a + b)
            }
        };
        if let Part::Shown(a) = first_part {
            let el = self.side_el(first, !merged, cx);
            let half = div().overflow_hidden().child(with_row(first_row, el));
            area = area.child(match (both_shown, plan.side_by_side) {
                (true, true) => half.w(px(a)).h_full().flex_none(),
                (true, false) => half.h(px(a + first_row_h)).w_full().flex_none(),
                _ => half.flex_1().min_h(px(0.0)).min_w(px(0.0)),
            });
        }
        if both_shown {
            let stack = self.files_stack.clone();
            let sbs = plan.side_by_side;
            let (d1, d2, d3) = (me.clone(), me.clone(), me.clone());
            area = area.child(self.divider(
                "files-stack",
                DRAG_FILES,
                if sbs {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                },
                true,
                move |pos, _w, cx| {
                    let (x, y, w, h) = stack.get().unwrap_or((0.0, 0.0, 0.0, 0.0));
                    let g = left_panel::metrics::GRIP;
                    let f = if sbs {
                        left_panel::split_from_pointer(pos, x, w - g)
                    } else {
                        left_panel::split_from_pointer(pos - first_row_h, y, h - g - rows_h)
                    };
                    d1.update(cx, |r, cx| {
                        // Each arrangement keeps its own fraction (`PanelState::sbs_split`).
                        if sbs {
                            r.panel.sbs_split = f;
                        } else {
                            r.panel.files_split = f;
                        }
                        cx.notify();
                    })
                },
                move |_w, cx| d2.update(cx, |r, cx| r.save_panel(cx)),
                move |d, _w, cx| {
                    d3.update(cx, |r, cx| {
                        let len = r
                            .files_stack
                            .get()
                            .map_or(400.0, |m| if sbs { m.2 } else { m.3 - rows_h })
                            .max(1.0);
                        let split = if sbs {
                            &mut r.panel.sbs_split
                        } else {
                            &mut r.panel.files_split
                        };
                        *split = left_panel::clamp_split(f64::from(*split + d / len));
                        r.save_panel(cx);
                        cx.notify();
                    })
                },
            ));
        }
        if second_part.is_shown() {
            let el = self.side_el(second, !merged, cx);
            area = area.child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .child(with_row(second_row, el)),
            );
        }
        div()
            .size_full()
            .vbox()
            .child(toolbar)
            .children(note)
            .child(area)
            .children(merged.then(|| self.merged_strip_el(cx)))
            .into_any_element()
    }

    /// Tell the remote browser shown for the active tab that it is docked (its path line gets the
    /// server's name and a × that closes it) and whether it is the one the toolbar acts on.
    fn mark_docked_remote(
        &mut self,
        shown_remote: Option<&(usize, Entity<crate::files::FilesView>)>,
        marked: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((i, f)) = shown_remote else {
            return;
        };
        let i = *i;
        let host = self.docks[i].host.clone();
        let mut name = crate::ui::display::title_text(&self.docks[i].state.title, "server");
        if host_is_private(&host) {
            name.push_str(" (private)");
        }
        // The × on its path line closes it whichever side the toolbar acts on.
        let this = cx.entity();
        let close: Rc<dyn Fn(&mut Window, &mut gpui::App)> = Rc::new(move |window, cx| {
            let host = host.clone();
            this.update(cx, |r, cx| r.request_close_dock(host, window, cx))
        });
        let route = self.dock_list_route(i, f);
        f.update(cx, |v, _| {
            v.set_docked(Some(name), Some(close));
            v.set_marked(marked);
            v.set_list_route(route);
        });
    }

    /// What the own window of `v` shows (`view_window`; `window` is that window): a small header
    /// with the view's name and a close button (back to the rail), then the view, drawn by the
    /// same parts as on a side: the bookmark list, the drawer, the Transfers view, or a browser
    /// with the files toolbar acting on it.
    pub(crate) fn view_window_content(
        &mut self,
        v: View,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        use crate::ui::icons;
        let p = self.palette;
        let key = self.panel.floats.window_of(v).unwrap_or(v);
        let title = crate::view_window::title_of(key);
        let hover = p.hover;
        let header = div()
            .debug_selector(|| "view-window-header".to_string())
            .h(px(28.0))
            .flex_none()
            .hbox_center()
            .gap(px(6.0))
            .pl(px(8.0))
            .pr(px(4.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child(title),
            )
            .child(
                div()
                    .id("view-window-close")
                    .debug_selector(|| "view-window-close".to_string())
                    .w(px(22.0))
                    .h(px(22.0))
                    .flex_none()
                    .flex_center()
                    .rounded(px(R_CONTROL))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(hover)))
                    .child(icons::icon(icons::CLOSE, hsla(p.text_dim)))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(
                        "Close: the view goes back to the rail".to_string(),
                        p,
                    ))
                    .on_click(move |_: &ClickEvent, _, cx| {
                        crate::view_window::close_by_user(key, cx)
                    }),
            );
        let fill = |d: Div| d.flex_1().min_h(px(0.0)).w_full();
        let width = f32::from(window.viewport_size().width);
        let body: gpui::AnyElement = match key {
            View::Bookmarks | View::Recent => {
                // The one list, with its Recent section.
                let save_refusal =
                    self.active_tab_copy_refusal(super::tab_menu::TabCopy::SaveLayout);
                let ended = self.active_ended_bookmark(cx);
                self.sidebar.update(cx, |s, _| {
                    s.set_ended_active_bookmark(ended);
                    s.set_part(left_panel::SidebarPart::Full);
                    s.set_compact(false);
                    s.set_save_layout_refusal(save_refusal);
                });
                fill(self.other_half(Slot::Sidebar(left_panel::SidebarPart::Full)))
                    .into_any_element()
            }
            View::QuickCommands => {
                self.sync_quick_drawer_bookmark(cx);
                fill(self.other_half(Slot::Quick)).into_any_element()
            }
            View::Transfers => fill(self.other_half(Slot::Transfers)).into_any_element(),
            View::LocalFiles => {
                if let Some((l, _)) = &self.local {
                    l.update(cx, |v, _| v.set_marked(false));
                }
                let toolbar = self.files_toolbar(Which::Local, width, None, cx);
                // The browser with its transfer strip, as on a side.
                let el = self.side_el(Which::Local, true, cx);
                fill(div().vbox())
                    .child(toolbar)
                    .child(fill(div()).child(el))
                    .into_any_element()
            }
            View::Files => {
                let shown_remote = self.shown_remote(cx);
                self.mark_docked_remote(shown_remote.as_ref(), false, cx);
                let toolbar = self.files_toolbar(Which::Remote, width, shown_remote.as_ref(), cx);
                let el = self.side_el(Which::Remote, true, cx);
                fill(div().vbox())
                    .child(toolbar)
                    .child(fill(div()).child(el))
                    .into_any_element()
            }
        };
        let mut el = div()
            .relative()
            .size_full()
            .vbox()
            .child(header)
            .child(body);
        // A question is open in the terminal window: the view waits for it, as the docked side
        // does behind the dialog (no more Deletes asking again). A click brings that window up.
        if !self.modals.is_empty() {
            let id = self.window_id;
            el = el.child(
                div()
                    .id("view-window-blocked")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .occlude()
                    .flex_center()
                    .bg(hsla(p.panel).opacity(0.85))
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child("Answer the question in the terminal window first.")
                    .on_mouse_down(gpui::MouseButton::Left, move |_, _, cx| {
                        if let Some(h) = crate::window_hub::handle_of(id, cx) {
                            cx.defer(move |cx| {
                                let _ = h.update(cx, |_, w, _| w.activate_window());
                            });
                        }
                    }),
            );
        }
        el.into_any_element()
    }

    fn local_body(&self) -> gpui::AnyElement {
        match &self.local {
            Some((l, _)) => div().size_full().child(l.clone()).into_any_element(),
            None => div().into_any_element(),
        }
    }

    fn remote_body(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let active = self.active_host(cx);
        let marked = self.both_browsers() && self.acting_side() == Which::Remote;
        // No browser to show: the side's own line (its colour and name) and one short note.
        let frame = |label: String| {
            let head = div()
                .h(px(left_panel::metrics::CRUMB))
                .flex_none()
                .hbox_center()
                .pl(px(4.0))
                .border_l(px(3.0))
                .text_size(px(T_SMALL))
                .text_color(hsla(p.side_remote))
                .border_color(hsla(p.side_remote))
                .child(label);
            let head = if marked {
                head.border_b(px(2.0)).font_weight(gpui::FontWeight::BOLD)
            } else {
                head.border_b_1()
            };
            div()
                .size_full()
                .vbox()
                .overflow_hidden()
                .bg(hsla(p.remote_tint))
                .child(head)
        };
        let note = |text: String| {
            div()
                .px(px(10.0))
                .pt(px(6.0))
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(text)
        };
        let buttons = || {
            div()
                .hbox()
                .flex_wrap()
                .gap(px(6.0))
                .px(px(10.0))
                .pt(px(6.0))
        };
        let row = self.browsers_row(active.as_ref().map(|a| &a.0), cx);
        let inner = match left_panel::remote_for_iter(
            active.as_ref().map(|a| &a.0),
            self.docks.iter().map(|d| &d.host),
        ) {
            Remote::NotSsh => {
                let mut b = buttons().child(self.note_button(
                    "files-connect",
                    "Quick connect",
                    cx,
                    |this, window, cx| this.run_action(Action::QuickConnect, window, cx),
                ));
                // Offered only where This computer is nowhere yet (a side or its own window).
                if !self.view_present(View::LocalFiles) {
                    b = b.child(self.note_button(
                        "files-show-local",
                        "Show local files",
                        cx,
                        |this, window, cx| this.show_local_instead(window, cx),
                    ));
                }
                frame("Server".into())
                    .child(note(
                        "The active tab is not an SSH session: no server to browse.".into(),
                    ))
                    .child(b)
                    .into_any_element()
            }
            Remote::Closed(_) => {
                let label = active
                    .as_ref()
                    .map_or_else(|| "this host".to_string(), |a| a.1.clone());
                frame(label.clone())
                    .child(note(format!("No file browser is open for {label} yet.")))
                    .child(buttons().child(self.note_button(
                        "files-open-remote",
                        "Open files for this host",
                        cx,
                        |this, window, cx| this.open_dock_for_active(window, cx),
                    )))
                    .into_any_element()
            }
            // The browser draws its own path line with the server's name (`set_docked`).
            Remote::Shown(i) => match &self.docks[i].state.view {
                Pane::Ssh(v) => div().size_full().child(v.clone()).into_any_element(),
                _ => div().into_any_element(),
            },
        };
        match row {
            Some(row) => div()
                .size_full()
                .vbox()
                .child(row)
                .child(div().flex_1().min_h(px(0.0)).child(inner))
                .into_any_element(),
            None => inner,
        }
    }

    // ------------------------------------------------------------ the pure facts, for tests

    /// Is the keyboard's current place the bookmark/Recent list, Quick Commands drawer, History
    /// panel, or the docked Files view (only counting views that are currently shown)? (For the
    /// focus rules in `root.rs`.)
    pub(super) fn left_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        (self.sidebar_view_shown() && self.sidebar.read(cx).has_focus(window, cx))
            || (self.quick_drawer_shown() && self.quick_drawer.read(cx).has_focus(window, cx))
            || (self.transfers_shown()
                && self
                    .transfers_panel
                    .as_ref()
                    .is_some_and(|p| p.read(cx).has_focus(window, cx)))
            || self.dock_has_focus(window, cx)
    }

    /// Does any handle belonging to the docked panels (bookmark/Recent list, Quick Commands
    /// drawer, History panel, local browser, or any docked remote browser, whether currently shown
    /// or hidden) hold gpui focus? Used by `focus_place` so a hidden panel handle is classified as
    /// `Place::Other` rather than `Place::Unknown`.
    pub(super) fn any_left_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.sidebar.read(cx).has_focus(window, cx)
            || self.quick_drawer.read(cx).has_focus(window, cx)
            || self
                .transfers_panel
                .as_ref()
                .is_some_and(|p| p.read(cx).has_focus(window, cx))
            || self.local.as_ref().is_some_and(|(l, _)| {
                l.read(cx)
                    .handles(cx)
                    .iter()
                    .any(|h| h.contains_focused(window, cx))
            })
            || self
                .docks
                .iter()
                .any(|d| Self::dock_entry_has_focus(d, window, cx))
    }

    /// First currently drawn, focusable docked Files browser handle (local or active remote), if any.
    pub(super) fn first_dock_browser_handle(&self, cx: &gpui::App) -> Option<FocusHandle> {
        let (show_local, show_remote) = self.dock_shown_sides();
        if show_local && let Some((l, _)) = &self.local {
            return Some(l.read(cx).focus_handle(cx));
        }
        if show_remote && let Some(i) = self.shown_remote_dock(cx) {
            return Some(self.docks[i].state.view.focus_handle(cx));
        }
        None
    }

    /// Focus handle for a specific docked `View` ONLY when that view is currently drawn and
    /// instantiated (never returns an unrendered handle).
    pub(super) fn dock_view_focus_handle(&self, v: View, cx: &gpui::App) -> Option<FocusHandle> {
        if self.panel.floats.holds(v) {
            return None;
        }
        match v {
            View::Bookmarks | View::Recent => self
                .sidebar_view_shown()
                .then(|| self.sidebar.read(cx).focus_handle(cx)),
            View::QuickCommands => self
                .quick_drawer_shown()
                .then(|| self.quick_drawer.read(cx).focus_handle(cx)),
            View::Transfers => self
                .transfers_shown()
                .then(|| {
                    self.transfers_panel
                        .as_ref()
                        .map(|p| p.read(cx).focus_handle(cx))
                })
                .flatten(),
            View::LocalFiles => {
                let (show_local, _) = self.dock_shown_sides();
                show_local
                    .then(|| {
                        self.local
                            .as_ref()
                            .map(|(l, _)| l.read(cx).focus_handle(cx))
                    })
                    .flatten()
            }
            View::Files => {
                let (_, show_remote) = self.dock_shown_sides();
                show_remote
                    .then(|| {
                        self.shown_remote_dock(cx)
                            .map(|i| self.docks[i].state.view.focus_handle(cx))
                    })
                    .flatten()
            }
        }
    }

    /// True if `h` belongs to any currently drawn view in `Layer::Sidebar` (bookmarks/Recent,
    /// Quick Commands, Transfers/History, or docked local/remote Files browser).
    pub(super) fn sidebar_layer_owns_handle(
        &self,
        h: &FocusHandle,
        window: &Window,
        cx: &gpui::App,
    ) -> bool {
        (self.sidebar_view_shown() && *h == self.sidebar.read(cx).focus_handle(cx))
            || (self.quick_drawer_shown() && self.quick_drawer.read(cx).owns_handle(h, window, cx))
            || (self.transfers_shown()
                && self
                    .transfers_panel
                    .as_ref()
                    .is_some_and(|p| p.read(cx).owns_handle(h, window)))
            || self.dock_owns_handle(h, cx)
    }

    fn dock_nav_input(&self, window: &Window, cx: &gpui::App) -> left_panel::DockNavInput {
        left_panel::DockNavInput {
            sides: self.panel.sides,
            floats: self.panel.floats,
            sidebar_visible: self.sidebar_visible,
            bottom_drawn: self.bottom_drawn_height(window) > 0.0,
            left_plan: self.side_plan(Side::Left),
            bottom_plan: self.side_plan(Side::Bottom),
            right_plan: self.side_plan(Side::Right),
            local_focusable: self.local.is_some(),
            remote_focusable: self.shown_remote_dock(cx).is_some(),
            transfers_focusable: self.transfers_panel.is_some(),
            ai_panel_visible: self.ai_panel_visible,
            widgets_panel_visible: self.widgets_panel_visible,
            fleet_diff_visible: self.fleet_diff_visible,
        }
    }

    fn current_dock_target(
        &self,
        window: &Window,
        cx: &gpui::App,
    ) -> Option<left_panel::DockTarget> {
        use left_panel::DockTarget;
        match self.focus_state(window, cx).owner() {
            Layer::Terminal | Layer::SshPrompt => Some(DockTarget::Terminal),
            Layer::AiPanel => Some(DockTarget::AiPanel),
            Layer::WidgetsPanel => Some(DockTarget::WidgetsPanel),
            Layer::FleetDiff => Some(DockTarget::FleetDiff),
            Layer::Sidebar => {
                if self.sidebar_view_shown() && self.sidebar.read(cx).has_focus(window, cx) {
                    let v = if self.other_half_shown(View::Bookmarks) {
                        View::Bookmarks
                    } else {
                        View::Recent
                    };
                    return self.panel.sides.side_of(v).map(|s| DockTarget::View(s, v));
                }
                if self.quick_drawer_shown() && self.quick_drawer.read(cx).has_focus(window, cx) {
                    return self
                        .panel
                        .sides
                        .side_of(View::QuickCommands)
                        .map(|s| DockTarget::View(s, View::QuickCommands));
                }
                if self.transfers_shown()
                    && self
                        .transfers_panel
                        .as_ref()
                        .is_some_and(|p| p.read(cx).has_focus(window, cx))
                {
                    return self
                        .panel
                        .sides
                        .side_of(View::Transfers)
                        .map(|s| DockTarget::View(s, View::Transfers));
                }
                let (show_local, show_remote) = self.dock_shown_sides();
                if show_local
                    && self.local.as_ref().is_some_and(|(l, _)| {
                        l.read(cx)
                            .handles(cx)
                            .iter()
                            .any(|h| h.contains_focused(window, cx))
                    })
                {
                    return self
                        .panel
                        .sides
                        .side_of(View::LocalFiles)
                        .map(|s| DockTarget::View(s, View::LocalFiles));
                }
                if show_remote
                    && self
                        .shown_remote_dock(cx)
                        .is_some_and(|i| Self::dock_entry_has_focus(&self.docks[i], window, cx))
                {
                    return self
                        .panel
                        .sides
                        .side_of(View::Files)
                        .map(|s| DockTarget::View(s, View::Files));
                }
                None
            }
            _ => None,
        }
    }

    fn focus_dock_target(
        &mut self,
        target: left_panel::DockTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use left_panel::DockTarget;
        match target {
            DockTarget::Terminal => {
                self.intent = Some(Intent::ActivePane);
                self.sync_focus(window, cx);
            }
            DockTarget::AiPanel if self.ai_panel_visible => {
                self.intent = Some(Intent::AiPanel);
                self.sync_focus(window, cx);
            }
            DockTarget::WidgetsPanel if self.widgets_panel_visible => {
                self.intent = Some(Intent::WidgetsPanel);
                self.sync_focus(window, cx);
            }
            DockTarget::FleetDiff if self.fleet_diff_visible => {
                self.intent = Some(Intent::FleetDiff);
                self.sync_focus(window, cx);
            }
            DockTarget::View(_, v) => {
                if let Some(h) = self.dock_view_focus_handle(v, cx) {
                    self.intent = Some(Intent::Dock(h));
                    self.sync_focus(window, cx);
                }
            }
            _ => {}
        }
    }

    fn unfold_view_on_side(&mut self, side: Side, v: View, cx: &mut Context<Self>) -> bool {
        let Some(plan) = self.side_plan(side) else {
            return false;
        };
        let mut changed = false;
        match v {
            View::Bookmarks | View::Recent | View::QuickCommands | View::Transfers => {
                if plan.bookmarks == Part::Bar {
                    self.prefer_bookmarks = true;
                    changed = true;
                }
                if v == View::Transfers && self.transfers_folded {
                    self.transfers_folded = false;
                    changed = true;
                }
            }
            View::LocalFiles => {
                if plan.files == Part::Bar {
                    self.prefer_bookmarks = false;
                    changed = true;
                }
                if plan.local == Part::Bar {
                    self.files_active = Which::Local;
                    changed = true;
                }
            }
            View::Files => {
                if plan.files == Part::Bar {
                    self.prefer_bookmarks = false;
                    changed = true;
                }
                if plan.remote == Part::Bar {
                    self.files_active = Which::Remote;
                    changed = true;
                }
            }
        }
        if changed {
            self.sync_transfers_panel(cx);
            cx.notify();
        }
        changed
    }

    fn focus_dock_side(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mode) = self.panel.sides.get(side) {
            if side == Side::Bottom && self.bottom_fit_height(window) <= 0.0 {
                return;
            }
            if !self.sidebar_visible {
                self.set_sidebar_visible(true, window, cx);
            }
            if side == Side::Bottom && self.bottom_drawn_height(window) <= 0.0 {
                return;
            }
            self.ensure_local(window, cx);
            self.sync_transfers_panel(cx);
            let mut views = left_panel::dock_views_on_side(&self.dock_nav_input(window, cx), side);
            if views.is_empty() {
                // If every focusable view on this side is currently folded to `Part::Bar`,
                // unfold the first non-floated focusable candidate and re-check.
                for v in mode.views() {
                    if self.panel.floats.holds(v) {
                        continue;
                    }
                    let can_focus = match v {
                        View::Bookmarks | View::Recent | View::QuickCommands | View::Transfers => {
                            true
                        }
                        View::LocalFiles => self.local.is_some(),
                        View::Files => self.shown_remote_dock(cx).is_some(),
                    };
                    if can_focus && self.unfold_view_on_side(side, v, cx) {
                        views =
                            left_panel::dock_views_on_side(&self.dock_nav_input(window, cx), side);
                        if !views.is_empty() {
                            break;
                        }
                    }
                }
            }
            if !views.is_empty() {
                let target_view = match self.current_dock_target(window, cx) {
                    Some(left_panel::DockTarget::View(cur_side, cur_view))
                        if cur_side == side && views.len() > 1 =>
                    {
                        let idx = views.iter().position(|&v| v == cur_view).unwrap_or(0);
                        views[(idx + 1) % views.len()]
                    }
                    _ => views[0],
                };
                self.focus_dock_target(left_panel::DockTarget::View(side, target_view), window, cx);
                return;
            }
        }
        if side == Side::Bottom && self.fleet_diff_visible {
            self.focus_dock_target(left_panel::DockTarget::FleetDiff, window, cx);
            return;
        }
        if side == Side::Right {
            if self.ai_panel_visible {
                self.focus_dock_target(left_panel::DockTarget::AiPanel, window, cx);
            } else if self.widgets_panel_visible {
                self.focus_dock_target(left_panel::DockTarget::WidgetsPanel, window, cx);
            }
        }
    }

    pub(super) fn focus_panel_action(
        &mut self,
        target: crate::actions::PanelTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).pointer_blocks_panes() {
            return;
        }
        use crate::actions::PanelTarget;
        match target {
            PanelTarget::Terminal => {
                self.intent = Some(Intent::ActivePane);
                self.sync_focus(window, cx);
            }
            PanelTarget::Next | PanelTarget::Prev => {
                let order = left_panel::dock_focus_order(&self.dock_nav_input(window, cx));
                let cur = self.current_dock_target(window, cx);
                if let Some(next) =
                    left_panel::next_dock_target(&order, cur, target == PanelTarget::Next)
                {
                    self.focus_dock_target(next, window, cx);
                }
            }
            PanelTarget::Left => self.focus_dock_side(Side::Left, window, cx),
            PanelTarget::Right => self.focus_dock_side(Side::Right, window, cx),
            PanelTarget::Bottom => self.focus_dock_side(Side::Bottom, window, cx),
        }
    }

    pub(super) fn cycle_panel_tab_action(
        &mut self,
        direction: crate::actions::TabDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).pointer_blocks_panes() {
            return;
        }
        let Some(left_panel::DockTarget::View(side, mut active_view)) =
            self.current_dock_target(window, cx)
        else {
            return;
        };
        // Bookmarks and Recent share `self.sidebar`; pick whichever tab is active in a tabbed place.
        if matches!(active_view, View::Bookmarks | View::Recent)
            && let Some(mode) = self.panel.sides.get(side)
        {
            if mode.tabs(View::Bookmarks).len() > 1 {
                active_view = View::Bookmarks;
            } else if mode.tabs(View::Recent).len() > 1 {
                active_view = View::Recent;
            }
        }
        let forward = direction == crate::actions::TabDirection::Next;
        let remote_ready = self.shown_remote_dock(cx).is_some();
        let can_focus = |v: View| match v {
            View::Bookmarks
            | View::Recent
            | View::QuickCommands
            | View::Transfers
            | View::LocalFiles => true,
            View::Files => remote_ready,
        };
        let Some((_, next_view)) = left_panel::cycle_focusable_place_tab(
            self.panel.sides,
            active_view,
            forward,
            can_focus,
        ) else {
            return;
        };
        self.tab_pick(next_view, window, cx);
        self.ensure_local(window, cx);
        self.sync_transfers_panel(cx);
        if let Some(h) = self.dock_view_focus_handle(next_view, cx) {
            self.intent = Some(Intent::Dock(h));
        } else {
            self.intent = Some(Intent::ActivePane);
        }
        self.sync_focus(window, cx);
    }
}

impl Root {
    /// A file row's right-click menu. The browser gave the entries and takes the answer. `from`:
    /// the view whose browser asked (None: a Files pane in a tab).
    pub(super) fn open_files_menu(
        &mut self,
        req: crate::files::menu::MenuRequest,
        from: Option<View>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::menu::{ContextMenu, MenuEvent};
        // A browser in a view window (it is drawn only there): the request has a point in that
        // window. The menu opens in this root's window at the same place on screen, this window
        // brought up.
        let source = if self.foreign(window) {
            Some(crate::view_window::rect_of(window.bounds()))
        } else {
            from.filter(|v| self.panel.floats.holds(*v))
                .and_then(|v| crate::view_window::view_rect(v, cx))
        };
        if let Some(src) = source {
            self.in_own_window(true, cx, move |r, window, cx| {
                let mut req = req;
                req.at = Root::point_in_own_window(req.at, Some(src), window);
                r.open_files_menu(req, None, window, cx)
            });
            return;
        }
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let choose = req.choose.clone();
        let menu = cx.new(|cx| ContextMenu::new(req.items, req.at, self.palette, cx));
        let sub = cx.subscribe_in(
            &menu,
            window,
            move |this, _m, ev: &MenuEvent, window, cx| {
                if matches!(this.active_menu, Some(ActiveMenu::Files { .. })) {
                    this.active_menu = None;
                }
                if let MenuEvent::Chosen(id) = ev {
                    choose(id, cx);
                }
                this.sync_focus(window, cx);
                cx.notify();
            },
        );
        self.active_menu = Some(ActiveMenu::Files { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// The same for the rail's icon menu.
    pub(super) fn check_rail_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !matches!(self.active_menu, Some(ActiveMenu::Rail { .. })) {
            return;
        }
        if !window.is_window_active() || self.palette_view.is_some() || !self.modals.is_empty() {
            self.active_menu = None;
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    r.sync_focus(window, cx);
                    cx.notify();
                })
            });
        }
    }

    /// Close the menu when what it was for is gone: the window lost focus, a dialog or the
    /// palette opened.
    pub(super) fn check_files_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !matches!(self.active_menu, Some(ActiveMenu::Files { .. })) {
            return;
        }
        if !window.is_window_active() || self.palette_view.is_some() || !self.modals.is_empty() {
            self.active_menu = None;
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    r.sync_focus(window, cx);
                    cx.notify();
                })
            });
        }
    }
}

/// A private quick connect is a private host (its browser is private too).
pub(super) fn host_is_private(h: &files_toggle::HostKey) -> bool {
    matches!(h, files_toggle::HostKey::Target { private: true, .. })
}

impl Root {
    /// Drop queued terminal-drop uploads (and `dock_opening` slots) whose host no longer has any
    /// SSH pane in this window.
    pub(super) fn prune_orphaned_pending_drop_uploads(&mut self, cx: &mut Context<Self>) {
        let present: Vec<files_toggle::HostKey> = self
            .ws
            .panes()
            .filter_map(|(_, p)| match &p.view {
                Pane::Ssh(v) => Some(v.read(cx).host_key()),
                _ => None,
            })
            .collect();
        let dropped = prune_orphaned_hosts(
            &mut self.pending_drop_uploads,
            &mut self.dock_opening,
            &present,
        );
        if dropped > 0 {
            self.toast(
                ToastLevel::Warning,
                "The SSH pane closed before the queued upload could start.".into(),
                cx,
            );
        }
    }

    /// After a tab or pane closed: a docked browser whose host has no pane left goes too
    /// (`left_panel::dock_fate`): at once, or after a question while transfers run. A private
    /// browser always goes with its private tab.
    pub(super) fn reap_docks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prune_pane_records(cx);
        let present: Vec<files_toggle::HostKey> = self
            .ws
            .panes()
            .filter_map(|(_, p)| match &p.view {
                Pane::Ssh(v) => Some(v.read(cx).host_key()),
                _ => None,
            })
            .collect();
        let dropped = prune_orphaned_hosts(
            &mut self.pending_drop_uploads,
            &mut self.dock_opening,
            &present,
        );
        if dropped > 0 {
            self.toast(
                ToastLevel::Warning,
                "The SSH pane closed before the queued upload could start.".into(),
                cx,
            );
        }
        let verdicts: Vec<(files_toggle::HostKey, left_panel::DockFate)> = self
            .docks
            .iter()
            .map(|d| {
                let fate = left_panel::dock_fate(
                    host_is_private(&d.host),
                    present.contains(&d.host),
                    self.transfers_note(&[d.id], cx).is_some(),
                );
                (d.host.clone(), fate)
            })
            .collect();
        for (host, fate) in verdicts {
            match fate {
                left_panel::DockFate::Keep => {}
                left_panel::DockFate::Close => self.close_dock(host, window, cx),
                left_panel::DockFate::Ask => self.request_close_dock(host, window, cx),
            }
        }
    }

    /// Is `h` a focus handle of a currently shown browser in the docked Files view (local or the
    /// active host's remote browser, a prompt or dialog field of it)? A dialog opened from there
    /// gives the keyboard back to it.
    pub(super) fn dock_owns_handle(&self, h: &FocusHandle, cx: &gpui::App) -> bool {
        let (show_local, show_remote) = self.dock_shown_sides();
        let in_local = show_local
            && self
                .local
                .as_ref()
                .is_some_and(|(l, _)| l.read(cx).handles(cx).contains(h));
        let in_remote = show_remote
            && self
                .shown_remote_dock(cx)
                .is_some_and(|i| match &self.docks[i].state.view {
                    Pane::Ssh(v) => v.read(cx).handles(cx).contains(h),
                    _ => false,
                });
        in_local || in_remote
    }

    /// Docked browsers that want a look (a prompt to answer, a failed transfer): their hosts.
    pub(super) fn docks_wanting_attention(&self, cx: &gpui::App) -> Vec<files_toggle::HostKey> {
        self.docks
            .iter()
            .filter(|d| d.state.view.has_prompt(cx) || d.state.view.files_attention(cx))
            .map(|d| d.host.clone())
            .collect()
    }
}

impl Root {
    /// The row of open browsers above the remote side: one chip per host, marked when it wants a
    /// look (a prompt, a failed transfer) and when it is private. A chip goes to a tab of that
    /// host; for a host with no tab left it asks to close the browser. None when there is
    /// nothing to say: one browser, shown, with nothing wanted.
    fn browsers_row(
        &mut self,
        shown: Option<&files_toggle::HostKey>,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let p = self.palette;
        let wanting = self.docks_wanting_attention(cx);
        let present: Vec<files_toggle::HostKey> = self
            .ws
            .panes()
            .filter_map(|(_, ps)| match &ps.view {
                Pane::Ssh(v) => Some(v.read(cx).host_key()),
                _ => None,
            })
            .collect();
        let orphan = |h: &files_toggle::HostKey| !present.contains(h);
        let any_orphan = self.docks.iter().any(|d| orphan(&d.host));
        let other_wants = wanting.iter().any(|h| Some(h) != shown);
        if self.docks.len() < 2 && !any_orphan && !other_wants {
            return None;
        }
        let mut row = div()
            .hbox()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .px(px(6.0))
            .py(px(3.0))
            .flex_none()
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("Open browsers"),
            );
        let chips: Vec<(files_toggle::HostKey, String)> = self
            .docks
            .iter()
            .map(|d| {
                let mut t = crate::ui::display::title_text(&d.state.title, "host");
                if host_is_private(&d.host) {
                    t.push_str(" (private)");
                }
                if wanting.contains(&d.host) {
                    t.push_str(" !");
                }
                if orphan(&d.host) {
                    t.push_str(" - no tab, click to close");
                }
                (d.host.clone(), t)
            })
            .collect();
        for (ix, (host, text)) in chips.into_iter().enumerate() {
            let is_shown = Some(&host) == shown;
            let gone = orphan(&host);
            let hover = p.hover;
            row = row.child(
                div()
                    .id(("dock-chip", ix))
                    .px(px(6.0))
                    .h(px(20.0))
                    .flex_items_center()
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(if is_shown { p.selected } else { p.raised }))
                    .text_color(hsla(if is_shown { p.selected_text } else { p.text }))
                    .text_size(px(T_SMALL))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(hover)))
                    .child(text)
                    .on_click(cx.listener(move |this, _e: &ClickEvent, window, cx| {
                        let host = host.clone();
                        let act =
                            move |r: &mut Root, window: &mut Window, cx: &mut Context<Root>| {
                                if gone {
                                    r.request_close_dock(host, window, cx);
                                } else {
                                    r.activate_host(&host, window, cx);
                                }
                            };
                        // In a view window: done in this root's own window (the close question
                        // is a dialog there; the tab switch is that window's).
                        if this.foreign(window) {
                            this.in_own_window(gone, cx, act);
                        } else {
                            act(this, window, cx);
                        }
                    })),
            );
        }
        Some(row.into_any_element())
    }

    /// Show a tab of `host` (the browser follows it).
    fn activate_host(
        &mut self,
        host: &files_toggle::HostKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.ws.panes().find_map(|(id, ps)| match &ps.view {
            Pane::Ssh(v) if &v.read(cx).host_key() == host => Some(id),
            _ => None,
        });
        if let Some(id) = target {
            self.focus_pane(id, window, cx);
        }
    }
}

/// The toolbar's own menu (`Root::open_rail_place_menu`): one entry per place it can go to; the
/// ids are `rail-place-<index>` into `choices`.
pub(super) fn rail_place_items(choices: &[crate::rail_place::Place]) -> Vec<MenuItem> {
    choices
        .iter()
        .enumerate()
        .map(|(i, c)| MenuItem::new(format!("rail-place-{i}"), c.menu_label()))
        .collect()
}

/// Whether the keyboard goes into the History view: it was just opened (not shown before, shown
/// now). A view that was already there, or one that just closed, keeps things as they are.
pub(super) fn history_takes_focus(shown_before: bool, shown_now: bool) -> bool {
    !shown_before && shown_now
}

#[cfg(test)]
mod drop_upload_left_tests {
    use super::*;
    use nekoterm_store::Destination;
    use std::collections::HashMap;
    use std::time::Instant;

    #[test]
    fn check_drop_target_valid_detects_closed_disconnected_and_retargeted_panes() {
        let host_a = files_toggle::HostKey::Bookmark("bm-a".into());
        let host_b = files_toggle::HostKey::Bookmark("bm-b".into());
        let dest_a = Destination::new("a.example", 22, "ops");
        let dest_b = Destination::new("b.example", 22, "ops");

        assert_eq!(
            check_drop_target_valid(true, false, Some(&host_a), &host_a, Some(&dest_a), &dest_a),
            DropTargetCheck::Ok
        );
        assert_eq!(
            check_drop_target_valid(false, false, Some(&host_a), &host_a, Some(&dest_a), &dest_a),
            DropTargetCheck::Closed
        );
        assert_eq!(
            check_drop_target_valid(true, true, Some(&host_a), &host_a, Some(&dest_a), &dest_a),
            DropTargetCheck::Disconnected
        );
        assert_eq!(
            check_drop_target_valid(true, false, Some(&host_b), &host_a, Some(&dest_a), &dest_a),
            DropTargetCheck::TargetChanged
        );
        assert_eq!(
            check_drop_target_valid(true, false, Some(&host_a), &host_a, Some(&dest_b), &dest_a),
            DropTargetCheck::TargetChanged
        );
    }

    #[test]
    fn prune_orphaned_hosts_drops_queues_when_no_ssh_pane_remains() {
        let host_a = files_toggle::HostKey::Bookmark("bm-a".into());
        let host_b = files_toggle::HostKey::Bookmark("bm-b".into());
        let mut pending: HashMap<files_toggle::HostKey, Vec<u32>> = HashMap::new();
        pending.insert(host_a.clone(), vec![1, 2]);
        pending.insert(host_b.clone(), vec![3]);
        let mut opening: HashMap<files_toggle::HostKey, Instant> = HashMap::new();
        opening.insert(host_a.clone(), Instant::now());
        opening.insert(host_b.clone(), Instant::now());

        // Host A still has a pane; Host B closed.
        let dropped =
            prune_orphaned_hosts(&mut pending, &mut opening, std::slice::from_ref(&host_a));
        assert_eq!(dropped, 1);
        assert!(pending.contains_key(&host_a));
        assert!(!pending.contains_key(&host_b));
        assert!(opening.contains_key(&host_a));
        assert!(!opening.contains_key(&host_b));

        // All panes closed/detached: Host A's queued uploads are pruned too.
        let dropped2 = prune_orphaned_hosts(&mut pending, &mut opening, &[]);
        assert_eq!(dropped2, 2);
        assert!(pending.is_empty());
        assert!(opening.is_empty());
    }

    #[test]
    fn paste_failure_warning_and_uploadable_drop_count() {
        assert_eq!(drop_paste_failure_warning(true), None);
        assert!(drop_paste_failure_warning(false).is_some());

        assert_eq!(uploadable_drop_count(&[std::path::PathBuf::from("/")]), 0);
        #[cfg(windows)]
        assert_eq!(
            uploadable_drop_count(&[std::path::PathBuf::from(r"C:\")]),
            0
        );
        assert_eq!(
            uploadable_drop_count(&[
                std::path::PathBuf::from("/"),
                std::path::PathBuf::from("/tmp/file.txt"),
            ]),
            1
        );
    }
}

#[cfg(test)]
mod history_focus_tests {
    use super::history_takes_focus;

    #[test]
    fn opening_transfer_history_takes_the_keyboard_and_closing_or_staying_does_not() {
        assert!(history_takes_focus(false, true));
        assert!(!history_takes_focus(true, true));
        assert!(!history_takes_focus(true, false));
        assert!(!history_takes_focus(false, false));
    }
}

#[cfg(all(test, not(windows)))]
mod sidebar_open_flag_tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn mirror_floats_and_panel_follow_clear_stale_sidebar_open_flags(cx: &mut TestAppContext) {
        let (root, cx) = super::super::gpui_tests::open_test_root(cx);
        cx.update(|window, app| {
            crate::view_window::on_settings(left_panel::Floats::NONE, Some(1), app);
            root.update(app, |r, _cx| {
                r.sidebar_pref = false;
                r.sidebar_forced = false;
                r.sidebar_visible = true;
                r.quick_drawer_opened_sidebar = true;
                let qc_sides = left_panel::Sides {
                    left: Some(left_panel::PanelMode::alone(View::QuickCommands)),
                    right: None,
                    bottom: None,
                };
                r.panel.sides = qc_sides;
                r.panel_saved = qc_sides;
                r.panel.floats = left_panel::Floats::NONE;
            });

            // Float QuickCommands into its own window, then mirror floats on this window.
            crate::view_window::change(
                left_panel::Floats::NONE,
                left_panel::Floats::NONE.with(View::QuickCommands),
                app,
            );
            root.update(app, |r, cx| {
                r.floats_moved(window, cx);
                assert!(
                    !r.quick_drawer_opened_sidebar,
                    "mirror_floats must clear quick_drawer_opened_sidebar when QuickCommands leaves the sides"
                );
                assert!(
                    !r.sidebar_visible,
                    "clearing quick_drawer_opened_sidebar must re-apply sidebar visibility"
                );
            });
            crate::view_window::change(
                left_panel::Floats::NONE.with(View::QuickCommands),
                left_panel::Floats::NONE,
                app,
            );

            // Next, test panel_follow clearing files_reveal_opened_sidebar when Files is hidden.
            let files_sides = left_panel::Sides {
                left: Some(left_panel::PanelMode::alone(View::Files)),
                right: None,
                bottom: None,
            };
            let files_docking = left_panel::Docking {
                sides: files_sides,
                ..left_panel::Docking::default()
            };
            crate::window_hub::panel_on_read(files_docking, None, Some(1), app);
            root.update(app, |r, cx| {
                r.panel_follow(window, cx);
                r.sidebar_pref = false;
                r.sidebar_forced = false;
                r.sidebar_visible = true;
                r.files_reveal_opened_sidebar = true;
            });

            let bookmarks_only = left_panel::Docking {
                sides: left_panel::Sides {
                    left: Some(left_panel::PanelMode::alone(View::Bookmarks)),
                    right: None,
                    bottom: None,
                },
                ..left_panel::Docking::default()
            };
            crate::window_hub::panel_on_read(bookmarks_only, None, Some(2), app);
            root.update(app, |r, cx| {
                r.panel_follow(window, cx);
                assert!(
                    !r.files_reveal_opened_sidebar,
                    "panel_follow must clear files_reveal_opened_sidebar when Files is no longer shown"
                );
                assert!(
                    !r.sidebar_visible,
                    "clearing files_reveal_opened_sidebar must re-apply sidebar visibility"
                );
            });
        });
    }
}
