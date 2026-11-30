//! The left panel's window side: the Bookmarks / Files switch, the docked Files view (a remote
//! browser for the host of the active SSH tab and a local browser for this computer), and the
//! keyboard rules around them. The decisions are plain data in `left_panel.rs`.
//!
//! The remote browser is the Files pane's own view: a Files-mode `SshView` made through the
//! ordinary connect flow (`Placement::Dock`), so trust questions, the unlock queue, passwords,
//! reconnect, the transfer queue and its conflict dialog are the ones the pane has. It simply
//! lives here instead of in a tab's split tree. One exists per host and stays (with its listing
//! and transfers) while the user looks at other tabs.

use super::*;
use crate::files::local::{LocalEvent, LocalView};
use crate::left_panel::{self, FilesKey, FilesSide, PanelMode, PanelState, Remote};
use gpui::{ClickEvent, relative};

/// A remote browser docked in the left panel.
pub(super) struct Dock {
    pub id: PaneId,
    pub host: files_toggle::HostKey,
    pub state: PaneState,
}

const DRAG_LEFT: u64 = 7001;
const DRAG_FILES: u64 = 7002;
/// Least height a half of a stack keeps while it is dragged or resized.
const MIN_HALF: f32 = 90.0;

impl Root {
    // ------------------------------------------------------------ facts

    fn dock_at(&self, host: &files_toggle::HostKey) -> Option<usize> {
        self.docks.iter().position(|d| &d.host == host)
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

    /// Is the docked Files view on screen?
    pub(super) fn dock_visible(&self) -> bool {
        self.sidebar_visible && self.panel.mode.shows_files()
    }

    /// The keyboard is inside the docked Files view (either browser, a prompt in it, a dialog
    /// field of it).
    pub(super) fn dock_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        if !self.dock_visible() {
            return false;
        }
        let in_local = self.local.as_ref().is_some_and(|(l, _)| {
            l.read(cx)
                .handles(cx)
                .iter()
                .any(|h| h.contains_focused(window, cx))
        });
        in_local
            || self.docks.iter().any(|d| match &d.state.view {
                Pane::Ssh(v) => v
                    .read(cx)
                    .handles(cx)
                    .iter()
                    .any(|h| h.contains_focused(window, cx)),
                _ => false,
            })
    }

    // ------------------------------------------------------------ state

    pub(super) fn load_panel(
        &mut self,
        settings: &AppSettings,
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
        self.panel = PanelState::from_settings(s, f);
        self.panel_saved_mode = self.panel.mode;
        self.ensure_local(window, cx);
    }

    /// Write the panel state. The view mode is the one the user chose (`panel_saved_mode`): a
    /// shortcut that shows the bookmark list for now never becomes the saved choice.
    fn save_panel(&self, cx: &mut Context<Self>) {
        let mut kept = self.panel;
        kept.mode = self.panel_saved_mode;
        for (k, v) in kept.to_settings() {
            self.save_extra(k, v, cx);
        }
    }

    pub(super) fn ensure_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.local.is_some() || !(self.panel.mode.shows_files() && self.panel.side.shows_local())
        {
            return;
        }
        let view = cx.new(LocalView::new);
        let sub = cx.subscribe_in(&view, window, |this, _v, ev, window, cx| match ev {
            LocalEvent::App(r) => this.handle_request(r.clone(), None, window, cx),
            LocalEvent::Leave => this.leave_dock(window, cx),
            LocalEvent::Menu(m) => this.open_files_menu(m.clone(), window, cx),
        });
        self.local = Some((view, sub));
    }

    /// The switch at the top of the panel.
    pub(super) fn set_panel_mode(
        &mut self,
        mode: PanelMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self.panel_saved_mode != mode;
        self.panel.mode = mode;
        self.panel_saved_mode = mode;
        if changed {
            self.save_panel(cx);
        }
        if !self.sidebar_visible {
            self.set_sidebar_visible(true, window, cx);
        }
        self.ensure_local(window, cx);
        // Choosing Files for an SSH tab is a request for its files: connect now (the one place
        // that opens a connection by itself; following tab switches never does).
        if mode.shows_files() && self.panel.side.shows_remote() {
            self.open_dock_for_active(window, cx);
        }
        // The keyboard cannot stay in a view that is no longer drawn.
        if !mode.shows_files() || !mode.shows_bookmarks() {
            self.intent = Some(Intent::ActivePane);
        }
        self.sync_focus(window, cx);
        cx.notify();
    }

    pub(super) fn set_files_side(
        &mut self,
        side: FilesSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.panel.side != side {
            self.panel.side = side;
            self.save_panel(cx);
        }
        self.ensure_local(window, cx);
        if side.shows_remote() {
            self.open_dock_for_active(window, cx);
        }
        cx.notify();
    }

    /// Bookmark shortcuts need the list on screen: add it to the panel when it is hidden.
    pub(super) fn ensure_bookmarks_visible(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.panel.mode.shows_bookmarks() {
            // For now only: the user's saved choice (`panel_saved_mode`) is not touched.
            self.panel.mode = PanelMode::Both;
            if !self.sidebar_visible {
                self.set_sidebar_visible(true, window, cx);
            }
            self.ensure_local(window, cx);
            cx.notify();
        }
    }

    // ------------------------------------------------------------ the remote browser

    /// Open the docked browser for the active SSH pane's host, unless there is one already.
    pub(super) fn open_dock_for_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, ps)) = self.ws.active_pane() else {
            return;
        };
        let Pane::Ssh(v) = &ps.view else {
            return;
        };
        let host = v.read(cx).host_key();
        let opening_for = self.dock_opening.get(&host).map(|t| t.elapsed());
        if !left_panel::may_open_dock(self.dock_at(&host).is_some(), opening_for) {
            return;
        }
        self.dock_opening
            .insert(host.clone(), std::time::Instant::now());
        let (bookmark, overrides, view) = (ps.bookmark_id.clone(), ps.layers.clone(), v.clone());
        match bookmark {
            Some(b) => self.connect_bookmark(b, Dest::Files(Placement::Dock), window, cx),
            None => {
                // A quick-connect pane has no bookmark: its own options (no saved secrets) again.
                let start = view.read(cx).start_for_files();
                self.open_ssh_at(
                    start,
                    SavedSecrets::default(),
                    overrides,
                    None,
                    Placement::Dock,
                    window,
                    cx,
                );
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
        bookmark_id: Option<String>,
        layers: Layers,
        log: LogMeta,
        sub: Subscription,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Pane::Ssh(v) = &view else {
            return false;
        };
        let host = v.read(cx).host_key();
        self.dock_opening.remove(&host);
        // A second opening that finished after the first one is dropped, not put in its place:
        // the first may be showing a prompt the user is answering.
        if self.dock_at(&host).is_some() {
            return false;
        }
        let private = host_is_private(&host);
        let state = PaneState {
            view,
            title: title.clone(),
            osc: String::new(),
            bookmark_id,
            fingerprint: None,
            layers,
            log,
            private,
            quick_text: None,
            open_label: title,
            _sub: sub,
        };
        self.docks.push(Dock { id, host, state });
        cx.notify();
        true
    }

    /// A browser leaves the panel: its transfers are cancelled and the clean-up of partial files
    /// is waited for when the app quits.
    fn retire_dock(&mut self, old: Dock, window: &mut Window, cx: &mut Context<Self>) {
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
        let Some(i) = self.dock_at(&host) else {
            return;
        };
        let (id, title) = (self.docks[i].id, self.docks[i].state.title.clone());
        match self.transfers_note(&[id], cx) {
            Some(note) => {
                let this = cx.entity();
                let spec = app::ConfirmSpec {
                    title: "Close these files?".into(),
                    message: format!("\"{title}\": {note}"),
                    confirm_label: "Close files".into(),
                    danger: true,
                    unattended: false,
                    quiet_period: false,
                    alt: None,
                    details: Vec::new(),
                    then: std::rc::Rc::new(move |window, cx| {
                        this.update(cx, |r, cx| r.close_dock(host.clone(), window, cx))
                    }),
                };
                self.open_dialog(DialogKind::Confirm(spec), window, cx);
            }
            None => self.close_dock(host, window, cx),
        }
    }

    fn close_dock(
        &mut self,
        host: files_toggle::HostKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(i) = self.dock_at(&host) {
            let d = self.docks.remove(i);
            let had_focus = self.dock_has_focus(window, cx);
            self.retire_dock(d, window, cx);
            if had_focus {
                self.intent = Some(Intent::ActivePane);
            }
            self.sync_focus(window, cx);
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
            SshEvent::App(r) => self.handle_request(r.clone(), None, window, cx),
            SshEvent::Notice(n) => self.toast(ToastLevel::Warning, n.clone(), cx),
            SshEvent::ReconnectRequested => self.reconnect_dock(id, window, cx),
            SshEvent::OfferGone => {
                self.pending.drop_offer(id);
                self.sync_unlock_dialog(window, cx);
            }
            SshEvent::LeaveFiles => self.leave_dock(window, cx),
            SshEvent::FilesMenu(m) => self.open_files_menu(m.clone(), window, cx),
            // A prompt or a failed transfer in a browser nobody is looking at: the switch says so.
            SshEvent::TitleChanged | SshEvent::WantsFocus | SshEvent::Established => cx.notify(),
            _ => {}
        }
    }

    pub(super) fn reconnect_dock(
        &mut self,
        id: PaneId,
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
        let bookmark = self.docks[i].state.bookmark_id.clone();
        // Only a request made now may restart this view if it is still alive when the answer comes.
        v.update(cx, |v, _| v.mark_reconnect());
        match bookmark {
            Some(b) => self.connect_bookmark(b, Dest::Pane(id), window, cx),
            None => v.update(cx, |v, cx| {
                v.restart_same(SavedSecrets::default(), window, cx)
            }),
        }
    }

    // ------------------------------------------------------------ keyboard

    /// Put the keyboard in the docked Files view: the remote browser when it is shown, else the
    /// local one.
    pub(super) fn focus_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dock_visible() {
            return;
        }
        let open: Vec<_> = self.docks.iter().map(|d| d.host.clone()).collect();
        let active = self.active_host(cx).map(|a| a.0);
        let remote = match left_panel::remote_for(active.as_ref(), &open) {
            Remote::Shown(i) if self.panel.side.shows_remote() => match &self.docks[i].state.view {
                Pane::Ssh(v) => v.read(cx).files_view().map(|f| f.focus_handle(cx)),
                _ => None,
            },
            _ => None,
        };
        let local = self
            .local
            .as_ref()
            .filter(|_| self.panel.side.shows_local())
            .map(|(l, _)| l.focus_handle(cx));
        if let Some(h) = remote.or(local) {
            window.focus(&h);
            self.sync_focus(window, cx);
        }
        cx.notify();
    }

    /// Give the keyboard back to the active tab.
    pub(super) fn leave_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock_has_focus(window, cx) {
            self.intent = Some(Intent::ActivePane);
            self.sync_focus(window, cx);
        }
    }

    /// The action "Open files for this host" when the panel decides it (see
    /// [`left_panel::files_key`]). True when it was handled here.
    pub(super) fn files_key_in_panel(
        &mut self,
        pane_for_host: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let active_is_ssh = self.active_host(cx).is_some();
        let in_dock = self.dock_has_focus(window, cx);
        match left_panel::files_key(in_dock, pane_for_host, self.dock_visible(), active_is_ssh) {
            FilesKey::Pane => false,
            FilesKey::LeaveDock => {
                self.leave_dock(window, cx);
                true
            }
            FilesKey::FocusDock => {
                // With Browse set to Local the key only moves the keyboard to the local browser: it
                // never opens a connection by itself.
                if self.panel.side.shows_remote() {
                    self.open_dock_for_active(window, cx);
                }
                self.focus_dock(window, cx);
                true
            }
        }
    }

    // ------------------------------------------------------------ drawing

    fn segment_bar<T: Copy + PartialEq + 'static>(
        &self,
        id: &'static str,
        items: &[(T, &'static str)],
        current: T,
        on: impl Fn(&mut Root, T, &mut Window, &mut Context<Root>) + Clone + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let p = self.palette;
        let mut bar = div().flex().flex_row().items_center();
        let last = items.len().saturating_sub(1);
        for (ix, (value, label)) in items.iter().copied().enumerate() {
            let on = on.clone();
            let active = value == current;
            // The active segment is marked by a check, weight and fill: never colour alone.
            let text = if active {
                format!("\u{2713} {label}")
            } else {
                label.to_string()
            };
            let mut seg = div()
                .id((id, ix))
                .px(px(8.0))
                .h(px(22.0))
                .flex()
                .items_center()
                .border_1()
                .border_color(hsla(p.border))
                .text_size(px(12.0))
                .cursor_pointer()
                .child(text)
                .on_click(cx.listener(move |this, _e: &ClickEvent, window, cx| {
                    on(this, value, window, cx)
                }));
            seg = if ix == 0 { seg.rounded_l(px(4.0)) } else { seg };
            seg = if ix == last {
                seg.rounded_r(px(4.0))
            } else {
                seg
            };
            seg = if active {
                seg.bg(hsla(p.accent))
                    .text_color(hsla(p.accent_text))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
            } else {
                let hover = p.hover;
                seg.bg(hsla(p.raised))
                    .text_color(hsla(p.text))
                    .hover(move |s| s.bg(hsla(hover)))
            };
            bar = bar.child(seg);
        }
        bar
    }

    fn note_button(
        &self,
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        on: impl Fn(&mut Root, &mut Window, &mut Context<Root>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        let p = self.palette;
        let hover = p.hover;
        div()
            .id(id)
            .px(px(8.0))
            .h(px(24.0))
            .flex()
            .items_center()
            .rounded(px(3.0))
            .border_1()
            .border_color(hsla(p.border))
            .bg(hsla(p.raised))
            .text_size(px(12.0))
            .text_color(hsla(p.text))
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(hover)))
            .child(label)
            .on_click(cx.listener(move |this, _e: &ClickEvent, window, cx| on(this, window, cx)))
    }

    /// The whole content of the left panel: the switch, then what it selects.
    pub(super) fn left_column(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = self.palette;
        let displayed = if self.dock_visible() && self.panel.side.shows_remote() {
            self.active_host(cx).map(|a| a.0)
        } else {
            None
        };
        let attention = self
            .docks_wanting_attention(cx)
            .iter()
            .any(|h| Some(h) != displayed.as_ref());
        let items = [
            (PanelMode::Bookmarks, PanelMode::Bookmarks.label()),
            (
                PanelMode::Files,
                if attention {
                    "Files !"
                } else {
                    PanelMode::Files.label()
                },
            ),
            (PanelMode::Both, PanelMode::Both.label()),
        ];
        let switch = self
            .segment_bar(
                "left-switch",
                &items,
                self.panel.mode,
                |this, m, window, cx| this.set_panel_mode(m, window, cx),
                cx,
            )
            .gap(px(0.0));
        let bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(6.0))
            .h(px(32.0))
            .flex_none()
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child("Show"),
            )
            .child(switch);

        let bookmarks = div()
            .size_full()
            .child(self.sidebar.clone())
            .into_any_element();
        let body = match self.panel.mode {
            PanelMode::Bookmarks => bookmarks,
            PanelMode::Files => self.files_view(window, cx),
            PanelMode::Both => {
                let files = self.files_view(window, cx);
                self.stack(
                    "left-stack",
                    DRAG_LEFT,
                    self.panel.split,
                    self.left_stack.clone(),
                    bookmarks,
                    files,
                    |r, f| r.panel.split = f,
                    cx,
                )
            }
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .child(div().flex_1().min_h(px(0.0)).child(body))
            .into_any_element()
    }

    /// Two views stacked with a draggable divider: `first` gets `fraction` of the height. The
    /// stack measures itself while it paints, so a drag turns the pointer into a fraction.
    #[allow(clippy::too_many_arguments)]
    fn stack(
        &self,
        id: &'static str,
        drag_id: u64,
        fraction: f32,
        measured: Rc<Cell<Option<(f32, f32)>>>,
        first: gpui::AnyElement,
        second: gpui::AnyElement,
        set: fn(&mut Root, f32),
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = self.palette;
        let (d1, d2, d3) = (cx.entity(), cx.entity(), cx.entity());
        let (m1, m2) = (measured.clone(), measured.clone());
        let measure = gpui::canvas(
            move |b, _w, _cx| {
                m1.set(Some((f32::from(b.origin.y), f32::from(b.size.height))));
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        // The first half's height: from the measured stack when there is one (each half keeps a
        // minimum), else the fraction of the parent until the first paint has measured it.
        let first_h: gpui::DefiniteLength = match measured.get() {
            Some((_, h)) => {
                px(PanelState::halves(h, crate::ui::split::GRIP_WIDTH, fraction, MIN_HALF).0).into()
            }
            None => relative(left_panel::clamp_split(f64::from(fraction))),
        };
        let handle = crate::ui::split::splitter_handle(
            id,
            Axis::Vertical,
            drag_id,
            &p,
            None,
            move |y, _w, cx| {
                let (top, h) = m2.get().unwrap_or((0.0, 0.0));
                let f = left_panel::split_from_pointer(y, top, h);
                d1.update(cx, |r, cx| {
                    set(r, f);
                    cx.notify();
                })
            },
            move |_w, cx| d2.update(cx, |r, cx| r.save_panel(cx)),
            move |dy, _w, cx| {
                d3.update(cx, |r, cx| {
                    let h = measured.get().map_or(400.0, |m| m.1).max(1.0);
                    let f = left_panel::clamp_split(f64::from(fraction + dy / h));
                    set(r, f);
                    r.save_panel(cx);
                    cx.notify();
                })
            },
        );
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(measure)
            .child(
                div()
                    .h(first_h)
                    .min_h(px(MIN_HALF.min(60.0)))
                    .flex_none()
                    .overflow_hidden()
                    .child(first),
            )
            .child(handle)
            .child(
                div()
                    .flex_1()
                    .min_h(px(MIN_HALF.min(60.0)))
                    .overflow_hidden()
                    .child(second),
            )
            .into_any_element()
    }

    /// The Files view: Local | Remote | Both, and the browsers.
    fn files_view(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let items = [
            (FilesSide::Local, FilesSide::Local.label()),
            (FilesSide::Remote, FilesSide::Remote.label()),
            (FilesSide::Both, FilesSide::Both.label()),
        ];
        let switch = self.segment_bar(
            "files-side",
            &items,
            self.panel.side,
            |this, s, window, cx| this.set_files_side(s, window, cx),
            cx,
        );
        let bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(6.0))
            .h(px(30.0))
            .flex_none()
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child("Browse"),
            )
            .child(switch);
        let local = self.local_body();
        let side = self.panel.side;
        let content = match side {
            FilesSide::Local => local,
            FilesSide::Remote => self.remote_body(cx),
            FilesSide::Both => {
                let remote = self.remote_body(cx);
                self.stack(
                    "files-stack",
                    DRAG_FILES,
                    self.panel.files_split,
                    self.files_stack.clone(),
                    local,
                    remote,
                    |r, f| r.panel.files_split = f,
                    cx,
                )
            }
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .child(div().flex_1().min_h(px(0.0)).child(content))
            .into_any_element()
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
        let open: Vec<_> = self.docks.iter().map(|d| d.host.clone()).collect();
        let note = |text: &str| {
            div()
                .text_size(px(13.0))
                .text_color(hsla(p.text_dim))
                .child(text.to_string())
        };
        let frame = || div().size_full().flex().flex_col().gap(px(8.0)).p(px(12.0));
        let row = self.browsers_row(active.as_ref().map(|a| &a.0), cx);
        let inner = match left_panel::remote_for(active.as_ref().map(|a| &a.0), &open) {
            Remote::NotSsh => frame()
                .child(note(
                    "The active tab is not an SSH session, so there is no server to browse here.",
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.0))
                        .child(self.note_button(
                            "files-connect",
                            "Connect...",
                            cx,
                            |this, window, cx| this.run_action(Action::QuickConnect, window, cx),
                        ))
                        .child(self.note_button(
                            "files-show-local",
                            "Show local files",
                            cx,
                            |this, window, cx| this.set_files_side(FilesSide::Local, window, cx),
                        )),
                )
                .into_any_element(),
            Remote::Closed(_) => {
                let label = active
                    .as_ref()
                    .map_or_else(|| "this host".to_string(), |a| a.1.clone());
                frame()
                    .child(note(&format!("No file browser is open for {label} yet.")))
                    .child(self.note_button(
                        "files-open-remote",
                        "Open files for this host",
                        cx,
                        |this, window, cx| this.open_dock_for_active(window, cx),
                    ))
                    .into_any_element()
            }
            Remote::Shown(i) => {
                let Pane::Ssh(v) = &self.docks[i].state.view else {
                    return div().into_any_element();
                };
                let host = self.docks[i].host.clone();
                let title = crate::ui::display::title_text(&self.docks[i].state.title, "this host");
                let head = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(6.0))
                    .h(px(26.0))
                    .flex_none()
                    .border_b_1()
                    .border_color(hsla(p.border))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child(if host_is_private(&host) {
                                format!("Server: {title} (private)")
                            } else {
                                format!("Server: {title}")
                            }),
                    )
                    .child(self.note_button(
                        "files-close-remote",
                        "Close",
                        cx,
                        move |this, window, cx| this.request_close_dock(host.clone(), window, cx),
                    ));
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(head)
                    .child(div().flex_1().min_h(px(0.0)).child(v.clone()))
                    .into_any_element()
            }
        };
        match row {
            Some(row) => div()
                .size_full()
                .flex()
                .flex_col()
                .child(row)
                .child(div().flex_1().min_h(px(0.0)).child(inner))
                .into_any_element(),
            None => inner,
        }
    }

    // ------------------------------------------------------------ the pure facts, for tests

    /// Is the keyboard's current place the docked view? (For the focus rules in `root.rs`.)
    pub(super) fn left_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.sidebar.read(cx).has_focus(window, cx) || self.dock_has_focus(window, cx)
    }
}

impl Root {
    /// Is the Files button of the tab bar drawn (see `files_toggle::chrome_button`)?
    pub(super) fn files_button_in_chrome(&self, cx: &gpui::App) -> bool {
        let Some((pane, ps)) = self.ws.active_pane() else {
            return false;
        };
        let Pane::Ssh(v) = &ps.view else {
            return false;
        };
        let v = v.read(cx);
        let host = v.host_key();
        let in_tab = self
            .ws
            .tab_index_of(pane)
            .map(|tab| {
                self.ws
                    .panes_of(tab)
                    .into_iter()
                    .any(|(_, p)| match &p.view {
                        Pane::Ssh(f) => {
                            let f = f.read(cx);
                            f.is_files() && !f.is_failed_or_ended() && f.host_key() == host
                        }
                        _ => false,
                    })
            })
            .unwrap_or(false);
        let docked = self.dock_visible()
            && self.panel.side.shows_remote()
            && self
                .dock_at(&host)
                .is_some_and(|i| match &self.docks[i].state.view {
                    Pane::Ssh(d) => !d.read(cx).is_failed_or_ended(),
                    _ => false,
                });
        files_toggle::chrome_button(v.files_available(), in_tab || docked)
    }
}

impl Root {
    /// A file row's right-click menu. The browser gave the entries and takes the answer.
    pub(super) fn open_files_menu(
        &mut self,
        req: crate::files::menu::MenuRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::menu::{ContextMenu, MenuEvent};
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let choose = req.choose.clone();
        let menu = cx.new(|cx| ContextMenu::new(req.items, req.at, self.palette, cx));
        let sub = cx.subscribe_in(
            &menu,
            window,
            move |this, _m, ev: &MenuEvent, window, cx| {
                this.files_menu = None;
                if let MenuEvent::Chosen(id) = ev {
                    choose(id, cx);
                }
                this.sync_focus(window, cx);
                cx.notify();
            },
        );
        self.files_menu = Some((menu, sub));
        cx.notify();
    }

    /// Close the menu when what it was for is gone: the window lost focus, a dialog or the
    /// palette opened.
    pub(super) fn check_files_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.files_menu.is_none() {
            return;
        }
        if !window.is_window_active() || self.palette_view.is_some() || !self.modals.is_empty() {
            self.files_menu = None;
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
    /// After a tab or pane closed: a docked browser whose host has no pane left goes too
    /// (`left_panel::dock_fate`): at once, or after a question while transfers run. A private
    /// browser always goes with its private tab.
    pub(super) fn reap_docks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let present: Vec<files_toggle::HostKey> = self
            .ws
            .panes()
            .filter_map(|(_, p)| match &p.view {
                Pane::Ssh(v) => Some(v.read(cx).host_key()),
                _ => None,
            })
            .collect();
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

    /// Is `h` a focus handle of the docked Files view (either browser, a prompt or dialog field
    /// of it)? A dialog opened from there gives the keyboard back to it.
    pub(super) fn dock_owns_handle(&self, h: &FocusHandle, cx: &gpui::App) -> bool {
        if !self.dock_visible() {
            return false;
        }
        self.local
            .as_ref()
            .is_some_and(|(l, _)| l.read(cx).handles(cx).contains(h))
            || self.docks.iter().any(|d| match &d.state.view {
                Pane::Ssh(v) => v.read(cx).handles(cx).contains(h),
                _ => false,
            })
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
            .flex()
            .flex_row()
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
                    .text_size(px(12.0))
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
                    .flex()
                    .items_center()
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(if is_shown { p.selected } else { p.raised }))
                    .text_color(hsla(if is_shown { p.selected_text } else { p.text }))
                    .text_size(px(12.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(hover)))
                    .child(text)
                    .on_click(cx.listener(move |this, _e: &ClickEvent, window, cx| {
                        if gone {
                            this.request_close_dock(host.clone(), window, cx);
                        } else {
                            this.activate_host(&host, window, cx);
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
        if let Some(id) = target
            && self.ws.activate_pane(id).is_some()
        {
            self.intent = Some(Intent::ActivePane);
            self.refresh_titles(window, cx);
        }
        cx.notify();
    }
}
