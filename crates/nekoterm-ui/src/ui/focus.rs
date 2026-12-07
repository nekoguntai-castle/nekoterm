//! The window's focus model.
//!
//! # The invariant
//!
//! 1. **One owner.** Exactly one [`Layer`] owns the keyboard at any time. It is *derived* from
//!    state ([`FocusState::owner`]), never stored as a flag of its own, and that state never
//!    includes where gpui focus happens to be: which content layer the user last put the
//!    keyboard in is the stored [`Home`] (set by a press or drop in a region, a keyboard move
//!    into a panel, one function on the root); gpui focus is moved to follow it.
//! 2. **One mover.** Exactly one function moves gpui focus *between layers and panes*:
//!    `Root::apply_focus`, called only from `Root::sync_focus`. "The active pane" is always the
//!    active pane of the active tab (`Workspace::active_pane`, ui/panes.rs): a tab may hold
//!    several panes, and a pane that is not that one (in another tab, or a sibling in the
//!    active tab) never owns the keyboard. The root runs `sync_focus`
//!    after every state change and, as a safety net, one frame after any frame in which the
//!    focus is not where the owner says it should be ([`needs_move`]). Nothing else in
//!    the application calls `window.focus` for another layer's handle: a background view
//!    (a pane that is not the active one, a finished background connect, a timer) *asks* by
//!    emitting an event carrying its pane id, and the root grants it only when that pane is the
//!    active pane and the derived owner allows it.
//!    Widgets still move focus *inside their own layer* in direct response to the user's
//!    mouse or keys (Tab between fields, clicking a field, arrow keys in a list); that is
//!    the only other place `window.focus` appears.
//! 3. **No key reaches a terminal unless the terminal is the owner.** This is enforced
//!    structurally and does not depend on rule 2 having run yet: every terminal checks
//!    [`terminal_accepts_input`] before it handles a key, a mouse press that would focus it, or
//!    committed (IME) text, and the root refreshes the [`KeyboardGate`] on every key before
//!    the terminal sees it. A key that arrives while the real focus sits on a layer that is
//!    not the owner is dropped by the root instead of replayed (replaying a key from inside the
//!    root's own key handler re-enters the root and panics).
//! 4. **A prompt in another pane does not take the keyboard.** The `SshPrompt` layer exists
//!    only for the *active pane of the active tab*; a background tab (any of its panes) shows an
//!    attention marker instead.
//! 5. **True modals are modal; an in-tab prompt is not.** The menu, the palette and dialogs
//!    own the keyboard whatever the user clicks. A prompt inside the active tab (password,
//!    passphrase, host key) is part of that tab's content, not of the window: when the user
//!    explicitly moves the keyboard to another layer (a click on the sidebar or its search
//!    field, the focus-sidebar shortcut) that layer owns it and **no key is redirected into
//!    the prompt**; the prompt owns it again when the user clicks it or goes back to the tab's
//!    content (Esc in the sidebar, a click on the tab, selecting the tab). A prompt that
//!    *arrives* does not take the keyboard from the sidebar or the quick-connect bar either (the
//!    user is typing there); the tab shows its marker. Only the tab's own content (terminal or
//!    prompt) is handed over by the root, and only when the owner was not one of those layers.
//!
//! The model below is plain data so every rule above is unit tested without a window.

use super::panes::PaneId;
use gpui::{App, FocusHandle, Window};

/// Who gets typed keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// A context menu is open (it is above everything).
    Menu,
    /// The command palette.
    Palette,
    /// The topmost modal dialog (settings, editor, confirmation, secrets, ...).
    Modal(u64),
    /// The active pane's question shown in the window because the pane is too small for it
    /// (`pane_question`): a dialog like the others, below them and above everything else.
    PaneQuestion,
    /// Interactive toolbar customize mode (panel + top bar; blocks terminal shortcuts & clicks).
    ToolbarEditor,
    /// The quick-connect bar.
    QuickConnect,
    /// The bookmark sidebar (keyboard navigation), while the user has the keyboard there.
    Sidebar,
    /// The right-side AI assistant drawer, while the user has focus there.
    AiPanel,
    /// The right-side widgets drawer, while the user has focus there.
    WidgetsPanel,
    /// The bottom broadcast Fleet Diff drawer, while the user has focus there.
    FleetDiff,
    /// A password / host-key prompt inside the active pane of the active tab.
    SshPrompt,
    /// The active terminal.
    Terminal,
}

/// Everything the owner is derived from. Plain data: the root builds one per evaluation.
#[derive(Clone, Debug, Default)]
pub struct FocusState {
    pub menu_open: bool,
    pub palette_open: bool,
    /// Open modals, bottom to top.
    pub modals: Vec<u64>,
    /// The active pane's question is shown in the window (`pane_question::Place::Window`).
    pub pane_question: bool,
    /// Interactive toolbar customize mode is open.
    pub toolbar_editor_open: bool,
    /// A prompt in the active pane of the *active* tab (a prompt in any other pane never counts).
    pub ssh_prompt_in_active_tab: bool,
    pub quick_connect_open: bool,
    /// The user moved focus into the sidebar (click or shortcut) and has not left it.
    pub sidebar_active: bool,
    pub sidebar_visible: bool,
    /// The user moved focus into the AI assistant drawer and has not left it.
    pub ai_panel_active: bool,
    pub ai_panel_visible: bool,
    /// The user moved focus into the widgets drawer and has not left it.
    pub widgets_panel_active: bool,
    pub widgets_panel_visible: bool,
    /// The user moved focus into the Fleet Diff drawer and has not left it.
    pub fleet_diff_active: bool,
    pub fleet_diff_visible: bool,
}

impl FocusState {
    /// Put the stored home in the "the user has the keyboard in this panel" flags.
    pub fn set_home(&mut self, home: Home) {
        self.sidebar_active = home == Home::Sidebar;
        self.ai_panel_active = home == Home::AiPanel;
        self.widgets_panel_active = home == Home::WidgetsPanel;
        self.fleet_diff_active = home == Home::FleetDiff;
    }
    pub fn owner(&self) -> Layer {
        if self.menu_open {
            Layer::Menu
        } else if self.palette_open {
            Layer::Palette
        } else if let Some(m) = self.modals.last() {
            Layer::Modal(*m)
        } else if self.toolbar_editor_open {
            Layer::ToolbarEditor
        } else if self.quick_connect_open {
            Layer::QuickConnect
        } else if self.sidebar_active && self.sidebar_visible {
            Layer::Sidebar
        } else if self.ai_panel_active && self.ai_panel_visible {
            Layer::AiPanel
        } else if self.widgets_panel_active && self.widgets_panel_visible {
            Layer::WidgetsPanel
        } else if self.fleet_diff_active && self.fleet_diff_visible {
            Layer::FleetDiff
        } else if self.pane_question {
            // Never above the quick-connect bar or the sidebar: a question does not take typing
            // from them (the root does not even show the dialog then, `pane_question::place_with`).
            Layer::PaneQuestion
        } else if self.ssh_prompt_in_active_tab {
            Layer::SshPrompt
        } else {
            Layer::Terminal
        }
    }

    /// Is the keyboard in the panes (the terminal or a prompt in it), not in the sidebar, the
    /// quick-connect bar or a layer above? The pane border shows the focus colour only then.
    pub fn keyboard_in_panes(&self) -> bool {
        matches!(self.owner(), Layer::Terminal | Layer::SshPrompt)
    }

    /// Layers above the content: while one of these is the owner, terminal and sidebar
    /// shortcuts must not fire.
    pub fn blocks_content(&self) -> bool {
        matches!(
            self.owner(),
            Layer::Menu
                | Layer::Palette
                | Layer::Modal(_)
                | Layer::PaneQuestion
                | Layer::ToolbarEditor
        )
    }

    /// Does a press in the panes leave the keyboard where it is? Yes while a layer over the
    /// content owns it, and also while the quick-connect bar does: a click in the panes closes
    /// or ignores the bar, it must not take the earlier home away.
    pub fn pointer_blocks_panes(&self) -> bool {
        self.blocks_content() || self.quick_connect_open
    }
}

/// Where gpui's current focus is, relative to the layer that should own it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// Nothing is focused.
    Nothing,
    /// Inside the owner (or on a handle that is acceptable while the owner is active).
    Owner,
    /// On a handle that belongs to another layer or to a tab that is not the owner:
    /// a background terminal, the sidebar under a dialog, a lower dialog, ...
    Other,
    /// On a pane of the shown tab that is not the tab's active pane (a sibling in a split). The
    /// keyboard must not stay there: a click on a pane makes it the active one first
    /// (`Root::pane_clicked`), so a sibling that holds focus without that is stray, and a key that
    /// arrives meanwhile is dropped like one that reaches any other non-owner.
    Pane(PaneId),
    /// A handle that is not in any known layer and is not in the rendered tree yet (a
    /// dialog focuses its first field in its constructor, before the field has been drawn)
    /// or is no longer in it (the focused button was removed).
    Unknown,
}

/// How a pane's border is drawn (rule: exactly one area shows the focus colour at a time).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneMark {
    /// No border (a tab with one pane, or a pane that is neither active nor waiting).
    None,
    /// The active pane while the keyboard is in the panes: the accent colour.
    Active,
    /// The active pane while the keyboard is elsewhere (the sidebar, a dialog, the palette, the
    /// quick-connect bar): the same border, quieter, so no second area looks focused.
    ActiveQuiet,
    /// A pane that is not the active one and waits for an answer: the attention colour.
    Waiting,
}

/// The border of a pane. `several`: the tab has more than one pane; `active`: this is the tab's
/// active pane; `keyboard_in_panes`: the keyboard owner is the panes' layer (terminal or prompt),
/// not the sidebar or a layer above; `waiting`: the pane waits for an answer.
pub fn pane_mark(several: bool, active: bool, keyboard_in_panes: bool, waiting: bool) -> PaneMark {
    if several && active {
        if keyboard_in_panes {
            PaneMark::Active
        } else {
            PaneMark::ActiveQuiet
        }
    } else if several && waiting {
        PaneMark::Waiting
    } else {
        PaneMark::None
    }
}

/// Does the active pane's border show the focus colour? The keyboard is in the panes, or the pane's
/// own right-click menu is open (the menu belongs to that pane, so its border stays full).
pub fn border_has_focus(term_menu_open: bool, keyboard_in_panes: bool) -> bool {
    term_menu_open || keyboard_in_panes
}

/// After a context menu was dismissed: should the keyboard go back to the active pane? Only when
/// nothing has focus or the menu itself still does; a click that moved focus to the sidebar or
/// anything else is never undone.
pub fn restore_after_dismiss<T: PartialEq>(current: Option<T>, menu: T) -> bool {
    current.is_none_or(|c| c == menu)
}

/// Is a bookmark-sidebar context menu stale (must be dismissed so `Layer::Menu` does not lock the
/// keyboard)? Stale when the bookmark list is not shown (sidebar hidden, switched to Files, or
/// folded to a bar), or the palette or a dialog opened above it. Window deactivation is handled by
/// `observe_window_activation` so opening a menu in an unfocused window does not dismiss it on
/// its first frame.
pub fn sidebar_menu_is_stale(bookmarks_shown: bool, palette_open: bool, modals_open: bool) -> bool {
    !bookmarks_shown || palette_open || modals_open
}

/// Does focus have to move? `settled` is false right after a state change (a freshly built
/// dialog's own first field is still `Unknown` and must be left alone) and true one frame
/// later, when everything that exists has been drawn.
pub fn needs_move(place: Place, settled: bool) -> bool {
    match place {
        Place::Nothing | Place::Other | Place::Pane(_) => true,
        Place::Unknown => settled,
        Place::Owner => false,
    }
}

/// Where the keyboard was when an overlay (dialog, palette) opened: the stored home and, when
/// gpui focus was on a handle of that very layer, the handle. A handle of another layer (the
/// Files row a drag started from, while the drop had already put the keyboard in the panes) is
/// not part of the place: restoring it would take the keyboard back to where the user had left.
#[derive(Clone, Debug)]
pub struct SavedPlace<H> {
    pub home: Home,
    pub handle: Option<H>,
}

/// Where a focused handle lives, for deciding what to save when a dialog opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandleSite {
    /// In a content layer (panes, sidebar, drawers).
    Layer(Home),
    /// Inside the overlay that is on top right now (a dialog, the palette, the toolbar editor, the
    /// quick-connect bar, a pane question): a dialog opened over it must hand the keyboard back
    /// into it, field included.
    TopOverlay,
    /// In no layer drawn now: a view that is gone, or a button its view does not draw this frame
    /// (a dialog's Install while it shows its download progress). Kept: the restore checks it
    /// again against what is drawn then, and a handle that is still nowhere is not used.
    Nowhere,
}

/// The place to save: `home`, with `focused` kept unless it is in another content layer (`site_of`
/// says where a handle is). What is kept is checked again when the place is restored.
pub fn saved_place<H>(
    home: Home,
    focused: Option<H>,
    site_of: impl Fn(&H) -> HandleSite,
) -> SavedPlace<H> {
    SavedPlace {
        home,
        handle: focused.filter(|h| match site_of(h) {
            HandleSite::Layer(l) => l == home,
            HandleSite::TopOverlay => true,
            HandleSite::Nowhere => true,
        }),
    }
}

/// One-shot requests that the root turns into a focus move in `sync_focus` (never a direct
/// `window.focus`).
#[derive(Clone, Debug)]
pub enum Intent {
    /// Focus the active tab's current handle (terminal, or the field of its prompt).
    ActivePane,
    /// Focus the sidebar list.
    Sidebar,
    /// Focus the right-side AI assistant drawer input.
    AiPanel,
    /// Focus the right-side widgets drawer.
    WidgetsPanel,
    /// Focus the bottom broadcast Fleet Diff drawer.
    FleetDiff,
    /// Focus a currently shown browser in the docked Files view.
    Dock(FocusHandle),
    /// Give the keyboard back to the place saved when an overlay opened: the layer that had it
    /// (the stored home, not where gpui focus happened to be) and, when it belongs to that layer,
    /// the handle in it. Used only when the layer is still there.
    Restore(SavedPlace<FocusHandle>),
}

/// The content layer the user last put the keyboard in. Stored on the root, set by the user's own
/// acts (a press or a drop in a region, a keyboard move into a panel) through one function, and
/// never read back from gpui focus: gpui focus is *made to follow* it (`Root::sync_focus`). An
/// act that focuses nothing (a divider drag, a wheel, a float move, a drop) used to leave the
/// owner where gpui focus happened to be; now the press itself says where the keyboard is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Home {
    /// The tab's content: terminal or its in-tab prompt.
    #[default]
    Panes,
    /// The docked views, on the left side or the right one: bookmark list, Quick Commands drawer,
    /// the Files views. One layer drawn in up to two places: each view is docked on one side at
    /// most, so the handle that has gpui focus says which side the keyboard is on.
    Sidebar,
    AiPanel,
    WidgetsPanel,
    FleetDiff,
}

/// Where a pointer act happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    Panes,
    Sidebar,
    AiPanel,
    WidgetsPanel,
    FleetDiff,
}

impl Region {
    pub fn home(self) -> Home {
        match self {
            Region::Panes => Home::Panes,
            Region::Sidebar => Home::Sidebar,
            Region::AiPanel => Home::AiPanel,
            Region::WidgetsPanel => Home::WidgetsPanel,
            Region::FleetDiff => Home::FleetDiff,
        }
    }
}

/// Where the keyboard lives after a press or a drop in `region`. A press in a side panel always
/// moves it there (a click that focuses nothing included: a label, a divider, a scroll bar). A
/// press in the panes is refused while an overlay (menu, palette, dialog, toolbar editor, a
/// question in the window) is up, like a click on a terminal (`terminal_may_take_click`): the
/// overlay keeps the keyboard and the first click only dismisses it.
pub fn home_after_pointer(current: Home, region: Region, overlay_blocks_content: bool) -> Home {
    match region {
        Region::Panes if overlay_blocks_content => current,
        r => r.home(),
    }
}

/// The content layers: no overlay (menu, palette, dialog, toolbar editor, quick-connect bar, a
/// question in the window) is above them, so a keyboard command may move the keyboard between
/// them.
pub fn is_content_layer(owner: Layer) -> bool {
    matches!(
        owner,
        Layer::Terminal
            | Layer::SshPrompt
            | Layer::Sidebar
            | Layer::AiPanel
            | Layer::WidgetsPanel
            | Layer::FleetDiff
    )
}

/// Where the keyboard lives after a shortcut that moves it into `to` (Search bookmarks puts it in
/// the sidebar's search field). Such a command stores the home itself: gpui focus alone does not
/// decide the owner, so a shortcut that only focused a field left the owner at the terminal; the
/// next key then found focus off its owner, was dropped, and focus went back to the pane. Refused
/// while an overlay owns the keyboard (it keeps it).
pub fn home_after_shortcut(current: Home, to: Home, owner: Layer) -> Home {
    if is_content_layer(owner) { to } else { current }
}

/// Does a release over a region move the keyboard home there? Only the release of a drag of
/// Files rows or OS files does (what the regions accept); a tab, float or splitter drag that
/// ends over a panel does not.
pub fn drop_accepted(files_drag: bool, drag_active: bool) -> bool {
    files_drag && drag_active
}

/// The home a side panel can keep: one that is not shown has nothing to hold the keyboard, so it
/// falls back to the panes (instead of waking up with the keyboard when the panel comes back).
pub fn home_when_shown(
    home: Home,
    docked_shown: bool,
    ai_shown: bool,
    widgets_shown: bool,
    fleet_diff_shown: bool,
) -> Home {
    match home {
        Home::Sidebar if !docked_shown => Home::Panes,
        Home::AiPanel if !ai_shown => Home::Panes,
        Home::WidgetsPanel if !widgets_shown => Home::Panes,
        Home::FleetDiff if !fleet_diff_shown => Home::Panes,
        h => h,
    }
}

/// What one window publishes for the views inside it: who owns its keyboard, whether a layer is
/// open over its content, and the container Tab stays in. Written by that window's root only.
#[derive(Clone, Debug)]
pub struct Gate<C> {
    /// `None` until the root has derived an owner (start-up): terminals accept input then.
    pub owner: Option<Layer>,
    /// A menu, the palette or a dialog is open over this window's content (tooltips hide).
    pub dialog_open: bool,
    /// A dialog (not a menu) is open in this window; a Files conflict question waits for it.
    pub modals_open: bool,
    /// The handle of the layer that traps Tab.
    pub container: Option<C>,
}

impl<C> Default for Gate<C> {
    fn default() -> Self {
        Gate {
            owner: None,
            dialog_open: false,
            modals_open: false,
            container: None,
        }
    }
}

/// One [`Gate`] per window. Plain data over any key so the rule "a window's gate is its own"
/// is tested without gpui. (They used to be app-wide globals written by whichever window counted
/// as active, so a dialog in window A shut the terminals of window B.)
#[derive(Debug)]
pub struct Gates<K: std::hash::Hash + Eq, C> {
    map: std::collections::HashMap<K, Gate<C>>,
}

impl<K: std::hash::Hash + Eq, C> Default for Gates<K, C> {
    fn default() -> Self {
        Gates {
            map: std::collections::HashMap::new(),
        }
    }
}

impl<K: std::hash::Hash + Eq, C> Gates<K, C> {
    /// Change one window's gate (created on first use). No other window's gate is touched.
    pub fn update(&mut self, window: K, f: impl FnOnce(&mut Gate<C>)) {
        f(self.map.entry(window).or_default());
    }

    pub fn get(&self, window: &K) -> Option<&Gate<C>> {
        self.map.get(window)
    }

    pub fn owner(&self, window: &K) -> Option<Layer> {
        self.map.get(window).and_then(|g| g.owner)
    }

    /// The window is gone.
    pub fn forget(&mut self, window: &K) {
        self.map.remove(window);
    }

    /// Must a question of a view hosted by `host` wait? It waits while that window has a dialog
    /// open, and also while the host is not known yet (not adopted or drawn) or its window is
    /// gone: asking over a dialog, or reading a closed window as "no dialogs", is worse than
    /// waiting for the next retry.
    pub fn question_must_wait(&self, host: Option<&K>) -> bool {
        host.is_none_or(|h| self.map.get(h).is_none_or(|g| g.modals_open))
    }
}

/// The window whose gate decides about a question whose view says it is hosted in `host`: that
/// window, or, for a view window (it has no gate), the terminal window it is drawn for
/// (`terminal`, asked only then; None when there is none: the question waits).
pub fn gate_host<K: Copy>(
    host: Option<K>,
    is_view_window: impl Fn(&K) -> bool,
    terminal: impl FnOnce() -> Option<K>,
) -> Option<K> {
    match host {
        Some(h) if is_view_window(&h) => terminal(),
        other => other,
    }
}

/// Host callbacks connecting [`WindowGates`] and `gate_owner` to the application's
/// view-window and active-root registry without depending on the `nekoterm` binary crate.
#[derive(Clone, Copy)]
pub struct FocusHost {
    pub is_view_window: fn(gpui::WindowId, &App) -> bool,
    pub active_root: fn(&App) -> Option<gpui::WindowId>,
}

impl gpui::Global for FocusHost {}

impl FocusHost {
    pub fn register(
        cx: &mut App,
        is_view_window: fn(gpui::WindowId, &App) -> bool,
        active_root: fn(&App) -> Option<gpui::WindowId>,
    ) {
        cx.set_global(Self {
            is_view_window,
            active_root,
        });
    }
}

/// The gates of every window of the app.
#[derive(Default)]
pub struct WindowGates(Gates<gpui::WindowId, FocusHandle>);

impl gpui::Global for WindowGates {}

impl WindowGates {
    /// Change the gate of `window` (the window that is being updated).
    pub fn update(window: &Window, cx: &mut App, f: impl FnOnce(&mut Gate<FocusHandle>)) {
        Self::update_id(window.window_handle().window_id(), cx, f);
    }

    pub fn update_id(id: gpui::WindowId, cx: &mut App, f: impl FnOnce(&mut Gate<FocusHandle>)) {
        if !cx.has_global::<WindowGates>() {
            cx.set_global(WindowGates::default());
        }
        cx.global_mut::<WindowGates>().0.update(id, f);
    }

    pub fn forget(id: gpui::WindowId, cx: &mut App) {
        if cx.has_global::<WindowGates>() {
            cx.global_mut::<WindowGates>().0.forget(&id);
        }
    }

    /// See [`Gates::question_must_wait`]. Without any gate table (no root at all, as in the
    /// Files unit tests) nothing is held back.
    pub fn question_must_wait(host: Option<gpui::WindowId>, cx: &App) -> bool {
        // A view in its own window draws itself there and records that window as its host (it has
        // no gate): what holds it back is the terminal window it is drawn for.
        let focus_host = cx.try_global::<FocusHost>().copied();
        let host = gate_host(
            host,
            |h| focus_host.is_some_and(|fh| (fh.is_view_window)(*h, cx)),
            || focus_host.and_then(|fh| (fh.active_root)(cx)),
        );
        cx.try_global::<WindowGates>()
            .is_some_and(|g| g.0.question_must_wait(host.as_ref()))
    }

    /// Read the gate of the window `id`.
    pub fn read_id<R>(
        id: gpui::WindowId,
        cx: &App,
        f: impl FnOnce(Option<&Gate<FocusHandle>>) -> R,
    ) -> R {
        f(cx.try_global::<WindowGates>().and_then(|g| g.0.get(&id)))
    }

    /// Read the gate of `window`.
    pub fn read<R>(
        window: &Window,
        cx: &App,
        f: impl FnOnce(Option<&Gate<FocusHandle>>) -> R,
    ) -> R {
        Self::read_id(window.window_handle().window_id(), cx, f)
    }
}

/// What the terminals consult before they accept a key: their own window's keyboard owner.
pub struct KeyboardGate;

impl KeyboardGate {
    pub fn set(window: &Window, cx: &mut App, owner: Layer) {
        WindowGates::update(window, cx, |g| g.owner = Some(owner));
    }
}

/// The keyboard owner a window's own views consult. A view window (a view in its own OS window) is
/// never synced, so it has no gate: it follows the terminal window it is drawn for.
fn gate_owner(window: &Window, cx: &App) -> Option<Layer> {
    let own = WindowGates::read(window, cx, |g| g.and_then(|g| g.owner));
    let focus_host = cx.try_global::<FocusHost>().copied();
    if own.is_some()
        || !focus_host.is_some_and(|fh| (fh.is_view_window)(window.window_handle().window_id(), cx))
    {
        return own;
    }
    let root = focus_host
        .and_then(|fh| (fh.active_root)(cx))
        .and_then(|id| WindowGates::read_id(id, cx, |g| g.and_then(|g| g.owner)));
    view_window_owner(root)
}

/// The owner a view window has, given the owner of the terminal window it is drawn for: an overlay
/// there (a dialog, a menu, the palette, the toolbar editor) holds the view's keys back too, with
/// no wait for the view window to be drawn again; anything else leaves the view the keyboard
/// (it is the content layer the user is in). No terminal window yet: nothing is held back.
pub fn view_window_owner(root: Option<Layer>) -> Option<Layer> {
    match root {
        Some(o @ (Layer::Modal(_) | Layer::Menu | Layer::Palette | Layer::ToolbarEditor)) => {
            Some(o)
        }
        Some(_) => Some(Layer::Sidebar),
        None => None,
    }
}

/// The pure rule behind [`terminal_accepts_input`].
pub fn terminal_may_have_keys(owner: Option<Layer>) -> bool {
    owner.is_none_or(|o| o == Layer::Terminal)
}

/// May a terminal handle keys right now? True only when the derived owner is the terminal
/// (or nothing has been derived yet, at start-up).
pub fn terminal_accepts_input(window: &Window, cx: &App) -> bool {
    terminal_may_have_keys(gate_owner(window, cx))
}

/// May a Files-mode `SshView` (which can live either in a tab pane under `Layer::Terminal` or
/// docked in the left panel under `Layer::Sidebar`) handle reconnect/cancel keys right now?
/// False whenever a modal, menu, palette, quick-connect bar, or in-tab prompt owns the keyboard.
pub fn files_view_accepts_input(window: &Window, cx: &App) -> bool {
    gate_owner(window, cx).is_none_or(|o| matches!(o, Layer::Terminal | Layer::Sidebar))
}

/// Does an in-tab prompt hold the keyboard right now? False while the user has put it elsewhere
/// (the sidebar, the quick-connect bar): the prompt then says so, because a missing caret is the
/// only other sign (rule 5).
pub fn prompt_has_keyboard(window: &Window, cx: &App) -> bool {
    prompt_may_have_keys(gate_owner(window, cx))
}

/// The pure rule behind [`prompt_has_keyboard`].
pub fn prompt_may_have_keys(owner: Option<Layer>) -> bool {
    owner.is_none_or(|o| o == Layer::SshPrompt)
}

/// The pure rule behind [`terminal_accepts_click`]: a click on the terminal is the user's own
/// move *to the tab's content*, so it is honoured while the keyboard sits on another content
/// layer (the sidebar, the quick-connect bar, a prompt) and refused only under a true overlay.
/// This does not depend on the gate having been refreshed after keyboard use of the sidebar.
pub fn terminal_may_take_click(owner: Option<Layer>) -> bool {
    owner.is_none_or(|o| {
        !matches!(
            o,
            Layer::Menu
                | Layer::Palette
                | Layer::Modal(_)
                | Layer::PaneQuestion
                | Layer::ToolbarEditor
        )
    })
}

/// May a mouse press on a terminal focus it right now?
pub fn terminal_accepts_click(window: &Window, cx: &App) -> bool {
    terminal_may_take_click(gate_owner(window, cx))
}

/// Move focus to the next / previous tab stop, staying inside the active container
/// (so Tab inside a dialog never reaches the terminal behind it). This is a within-layer
/// move made in response to the user's Tab key.
pub fn move_focus(window: &mut Window, cx: &mut App, forward: bool) {
    let container = WindowGates::read(window, cx, |g| g.and_then(|g| g.container.clone()));
    let step = |window: &mut Window| {
        if forward {
            window.focus_next()
        } else {
            window.focus_prev()
        }
    };
    step(window);
    if let Some(c) = container {
        // Tab stops outside the container are skipped; bounded so a container without any
        // tab stop cannot loop forever.
        for _ in 0..256 {
            if c.contains_focused(window, cx) {
                return;
            }
            step(window);
        }
        window.focus(&c);
    }
}

/// What each open dialog saved when it opened: who had the keyboard (`prev`) and which dialog
/// was on top then (`over`). Closing a dialog hands the keyboard back by *id*, whatever order
/// the dialogs close in: closing the top one restores what it saved; closing one below the top
/// passes what it saved on to the dialog that was opened over it, so that dialog's later close
/// does not restore into a handle that is gone (which sent the keyboard to the terminal).
#[derive(Debug)]
pub struct SavedFocus<H> {
    entries: Vec<SavedEntry<H>>,
}

#[derive(Debug)]
struct SavedEntry<H> {
    id: u64,
    over: Option<u64>,
    prev: Option<H>,
}

impl<H> Default for SavedFocus<H> {
    fn default() -> Self {
        SavedFocus {
            entries: Vec::new(),
        }
    }
}

impl<H: Clone> SavedFocus<H> {
    /// Dialog `id` opened (now on top); `prev` had the keyboard before.
    pub fn push(&mut self, id: u64, prev: Option<H>) {
        let over = self.entries.last().map(|e| e.id);
        self.entries.push(SavedEntry { id, over, prev });
    }

    /// Dialog `id` closed. Returns what to hand the keyboard back to: `Some` only when `id` was
    /// the top dialog and had saved something. An id that is not open changes nothing.
    pub fn close(&mut self, id: u64) -> Option<H> {
        let pos = self.entries.iter().position(|e| e.id == id)?;
        let was_top = pos + 1 == self.entries.len();
        let gone = self.entries.remove(pos);
        if was_top {
            return gone.prev;
        }
        // The dialog opened directly over the closed one now sits over what the closed one sat
        // over, and saved (as its own `prev`) a place inside the closed one: use the closed one's.
        if let Some(above) = self.entries.iter_mut().find(|e| e.over == Some(id)) {
            above.over = gone.over;
            above.prev = gone.prev;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> FocusState {
        FocusState {
            sidebar_visible: true,
            ..FocusState::default()
        }
    }

    #[test]
    fn the_active_pane_is_quiet_while_the_keyboard_is_elsewhere() {
        use PaneMark::*;
        // (several, active, keyboard_in_panes, waiting) -> mark
        assert_eq!(pane_mark(true, true, true, false), Active);
        assert_eq!(pane_mark(true, true, false, false), ActiveQuiet);
        // A pane that is not active never shows the focus colour, wherever the keyboard is.
        assert_eq!(pane_mark(true, false, true, false), None);
        assert_eq!(pane_mark(true, false, false, false), None);
        // Waiting panes keep the attention colour; the active one is not "waiting" to itself.
        assert_eq!(pane_mark(true, false, true, true), Waiting);
        assert_eq!(pane_mark(true, false, false, true), Waiting);
        assert_eq!(pane_mark(true, true, false, true), ActiveQuiet);
        // One pane: no border at all.
        for kb in [true, false] {
            assert_eq!(pane_mark(false, true, kb, false), None);
            assert_eq!(pane_mark(false, true, kb, true), None);
        }
    }

    #[test]
    fn the_panes_show_the_focus_colour_only_when_they_own_the_keyboard() {
        // The derived owner decides: only the panes' layers (terminal, prompt) count.
        let in_panes = |s: &FocusState| s.keyboard_in_panes();
        let mut s = base();
        assert!(in_panes(&s));
        s.sidebar_active = true;
        assert!(!in_panes(&s));
        let mut s = base();
        s.palette_open = true;
        assert!(!in_panes(&s));
        let mut s = base();
        s.modals = vec![1];
        assert!(!in_panes(&s));
        let mut s = base();
        s.ssh_prompt_in_active_tab = true;
        assert!(in_panes(&s));
    }

    #[test]
    fn the_border_stays_full_while_the_panes_own_menu_is_open() {
        // The term menu is the owner `Layer::Menu` (not "in the panes"), but it is the pane's.
        let mut s = base();
        s.menu_open = true;
        assert!(!s.keyboard_in_panes());
        assert!(border_has_focus(true, s.keyboard_in_panes()));
        // Without it, the border follows the keyboard.
        assert!(!border_has_focus(false, s.keyboard_in_panes()));
        assert!(border_has_focus(false, base().keyboard_in_panes()));
        // A sidebar menu is not the pane's: the sidebar has the keyboard, the border is quiet.
        let mut s = base();
        s.menu_open = true;
        s.sidebar_active = true;
        assert!(!border_has_focus(false, s.keyboard_in_panes()));
    }

    #[test]
    fn a_dismissed_menu_never_steals_focus_back_from_where_a_click_put_it() {
        assert!(restore_after_dismiss::<u32>(None, 1), "nothing focused");
        assert!(restore_after_dismiss(Some(1), 1), "the menu itself");
        assert!(!restore_after_dismiss(Some(2), 1), "the sidebar or a field");
    }
    #[test]
    fn default_owner_is_the_terminal() {
        assert_eq!(base().owner(), Layer::Terminal);
    }

    #[test]
    fn priority_order_is_menu_palette_modal_quick_sidebar_prompt_terminal() {
        let mut s = base();
        s.ssh_prompt_in_active_tab = true;
        assert_eq!(s.owner(), Layer::SshPrompt);
        s.sidebar_active = true;
        assert_eq!(
            s.owner(),
            Layer::Sidebar,
            "the user clicked the sidebar: an in-tab prompt does not hold the keyboard"
        );
        s.quick_connect_open = true;
        assert_eq!(s.owner(), Layer::QuickConnect);
        s.modals = vec![1, 2];
        assert_eq!(s.owner(), Layer::Modal(2), "the topmost modal");
        s.palette_open = true;
        assert_eq!(s.owner(), Layer::Palette);
        s.menu_open = true;
        assert_eq!(s.owner(), Layer::Menu);
    }

    #[test]
    fn a_click_elsewhere_takes_the_keyboard_from_an_in_tab_prompt_and_a_click_on_it_gets_it_back() {
        let mut s = base();
        s.ssh_prompt_in_active_tab = true;
        assert_eq!(s.owner(), Layer::SshPrompt);
        // The user clicks the sidebar search: gpui focus is in the sidebar.
        s.sidebar_active = true;
        assert_eq!(s.owner(), Layer::Sidebar);
        assert!(!terminal_may_have_keys(Some(s.owner())));
        // Clicking the prompt (or Esc / selecting the tab) moves focus back into the tab.
        s.sidebar_active = false;
        assert_eq!(s.owner(), Layer::SshPrompt);
    }

    #[test]
    fn true_modals_still_outrank_everything_a_prompt_could_lose_to() {
        // Whatever the user clicked, a dialog, the palette and a menu keep the keyboard.
        let mut s = base();
        s.ssh_prompt_in_active_tab = true;
        s.sidebar_active = true;
        s.quick_connect_open = true;
        s.modals = vec![5];
        assert_eq!(s.owner(), Layer::Modal(5));
        s.modals.clear();
        s.palette_open = true;
        assert_eq!(s.owner(), Layer::Palette);
        s.menu_open = true;
        assert_eq!(s.owner(), Layer::Menu);
        assert!(s.blocks_content());
        s.menu_open = false;
        s.palette_open = false;
        assert!(
            !s.blocks_content(),
            "the prompt, the sidebar and quick connect are content, not overlays"
        );
    }

    /// A click on a layer must never be answered by "the prompt takes it back": for every
    /// combination without a true modal, if the user's focus is in the sidebar the sidebar owns it.
    #[test]
    fn exhaustively_the_sidebar_beats_the_prompt_unless_a_true_modal_or_the_quick_bar_is_up() {
        for bits in 0u32..(1 << 5) {
            let s = FocusState {
                menu_open: bits & 1 != 0,
                palette_open: bits & 2 != 0,
                modals: if bits & 4 != 0 { vec![1] } else { vec![] },
                pane_question: false,
                toolbar_editor_open: false,
                ssh_prompt_in_active_tab: true,
                quick_connect_open: bits & 8 != 0,
                sidebar_active: true,
                sidebar_visible: bits & 16 == 0,
                ..FocusState::default()
            };
            let expected = if s.menu_open {
                Layer::Menu
            } else if s.palette_open {
                Layer::Palette
            } else if !s.modals.is_empty() {
                Layer::Modal(1)
            } else if s.quick_connect_open {
                Layer::QuickConnect
            } else if s.sidebar_visible {
                Layer::Sidebar
            } else {
                Layer::SshPrompt
            };
            assert_eq!(s.owner(), expected, "{s:?}");
        }
    }

    #[test]
    fn closing_the_top_layer_hands_focus_to_the_one_below() {
        let mut s = base();
        s.modals = vec![7, 9];
        assert_eq!(s.owner(), Layer::Modal(9));
        s.modals.pop();
        assert_eq!(s.owner(), Layer::Modal(7));
        s.modals.pop();
        assert_eq!(s.owner(), Layer::Terminal);
    }

    #[test]
    fn a_hidden_sidebar_cannot_own_focus() {
        let mut s = base();
        s.sidebar_active = true;
        s.sidebar_visible = false;
        assert_eq!(s.owner(), Layer::Terminal);
    }

    #[test]
    fn content_shortcuts_are_blocked_only_by_overlays() {
        let mut s = base();
        assert!(!s.blocks_content());
        s.quick_connect_open = true;
        assert!(!s.blocks_content());
        s.modals = vec![1];
        assert!(s.blocks_content());
    }

    #[test]
    fn owner_is_a_pure_function_of_state() {
        let mut s = base();
        s.modals = vec![3];
        let a = s.owner();
        let b = s.clone().owner();
        assert_eq!(a, b);
        s.modals.clear();
        assert_ne!(s.owner(), a);
    }

    #[test]
    fn focus_moves_when_it_is_nowhere_or_on_another_layer() {
        assert!(needs_move(Place::Nothing, false));
        assert!(
            needs_move(Place::Other, false),
            "a terminal under a dialog must lose focus at once"
        );
        assert!(!needs_move(Place::Owner, true));
    }

    #[test]
    fn a_sibling_pane_holding_focus_is_stray_at_once() {
        // Focus on a pane of the shown tab that is not the active one (a split's sibling): the
        // keyboard has to come back to the active pane, with or without a settled frame, the same
        // as for any other non-owner. A click makes the sibling active first (Root::pane_clicked),
        // so what reaches this rule is only focus that nobody asked for.
        let sibling = Place::Pane(PaneId::alloc());
        assert!(needs_move(sibling, false));
        assert!(needs_move(sibling, true));
        assert_ne!(
            sibling,
            Place::Other,
            "a sibling is told apart from other tabs and layers"
        );
    }

    #[test]
    fn an_unknown_handle_is_left_alone_until_the_frame_has_settled() {
        assert!(
            !needs_move(Place::Unknown, false),
            "a dialog's first field is not drawn yet"
        );
        assert!(
            needs_move(Place::Unknown, true),
            "still unknown one frame later: pull focus back"
        );
    }

    #[test]
    fn terminals_accept_keys_only_for_the_terminal_owner() {
        for (layer, ok) in [
            (Layer::Terminal, true),
            (Layer::Menu, false),
            (Layer::Palette, false),
            (Layer::Modal(1), false),
            (Layer::SshPrompt, false),
            (Layer::QuickConnect, false),
            (Layer::Sidebar, false),
        ] {
            assert_eq!(terminal_may_have_keys(Some(layer)), ok, "{layer:?}");
        }
        assert!(
            terminal_may_have_keys(None),
            "before the root has derived anything"
        );
    }

    #[test]
    fn a_click_on_the_terminal_is_honoured_after_keyboard_use_of_the_sidebar_but_not_under_an_overlay()
     {
        for (layer, ok) in [
            (Layer::Terminal, true),
            (Layer::Sidebar, true),
            (Layer::SshPrompt, true),
            (Layer::QuickConnect, true),
            (Layer::Menu, false),
            (Layer::Palette, false),
            (Layer::Modal(3), false),
        ] {
            assert_eq!(terminal_may_take_click(Some(layer)), ok, "{layer:?}");
        }
        assert!(terminal_may_take_click(None));
    }

    #[test]
    fn every_overlay_state_closes_the_gate_whatever_else_is_true() {
        // Exhaustive over the booleans: if any overlay or prompt is up, the terminal is not the owner.
        for bits in 0u32..(1 << 5) {
            let s = FocusState {
                menu_open: bits & 1 != 0,
                palette_open: bits & 2 != 0,
                modals: if bits & 4 != 0 { vec![1] } else { vec![] },
                pane_question: false,
                toolbar_editor_open: false,
                ssh_prompt_in_active_tab: bits & 8 != 0,
                quick_connect_open: bits & 16 != 0,
                sidebar_active: bits & 4 != 0,
                sidebar_visible: true,
                ..FocusState::default()
            };
            let overlay = s.menu_open
                || s.palette_open
                || !s.modals.is_empty()
                || s.ssh_prompt_in_active_tab
                || s.quick_connect_open;
            if overlay {
                assert!(!terminal_may_have_keys(Some(s.owner())), "{s:?}");
            }
        }
    }

    #[test]
    fn a_prompt_in_a_background_tab_does_not_change_the_owner() {
        // The root only sets `ssh_prompt_in_active_tab` for the active tab.
        let mut s = base();
        assert_eq!(s.owner(), Layer::Terminal);
        s.modals = vec![1];
        assert_eq!(
            s.owner(),
            Layer::Modal(1),
            "and never takes a dialog's keyboard"
        );
        s.ssh_prompt_in_active_tab = true;
        assert_eq!(s.owner(), Layer::Modal(1));
    }

    #[test]
    fn a_prompt_says_it_is_waiting_exactly_when_another_layer_has_the_keyboard() {
        assert!(prompt_may_have_keys(None), "nothing derived yet");
        assert!(prompt_may_have_keys(Some(Layer::SshPrompt)));
        for other in [
            Layer::Sidebar,
            Layer::QuickConnect,
            Layer::Terminal,
            Layer::Palette,
            Layer::Menu,
            Layer::Modal(1),
        ] {
            assert!(!prompt_may_have_keys(Some(other)), "{other:?}");
        }
        // With the quick-connect bar open over the prompt the prompt waits and the bar is not disabled.
        let s = FocusState {
            quick_connect_open: true,
            ssh_prompt_in_active_tab: true,
            sidebar_visible: true,
            ..FocusState::default()
        };
        assert_eq!(s.owner(), Layer::QuickConnect);
        assert!(!prompt_may_have_keys(Some(s.owner())));
    }

    #[test]
    fn a_question_moved_to_the_window_takes_the_keyboard_like_a_dialog() {
        // rc.5 #2: the focused pane's question in the window outranks the pane's own layers and
        // blocks content shortcuts.
        let mut s = base();
        s.ssh_prompt_in_active_tab = true;
        s.pane_question = true;
        assert_eq!(s.owner(), Layer::PaneQuestion);
        assert!(s.blocks_content());
        assert!(
            !s.keyboard_in_panes(),
            "the pane's border is not the focus colour"
        );
        assert!(!terminal_may_have_keys(Some(s.owner())));
        assert!(!terminal_may_take_click(Some(s.owner())));
        // The app's own dialogs, the palette and a menu stay above it.
        s.modals = vec![4];
        assert_eq!(s.owner(), Layer::Modal(4));
        s.modals.clear();
        s.palette_open = true;
        assert_eq!(s.owner(), Layer::Palette);
        s.palette_open = false;
        s.menu_open = true;
        assert_eq!(s.owner(), Layer::Menu);
        // Moved back into the pane (it grew), it is the in-tab prompt again.
        let mut s = base();
        s.ssh_prompt_in_active_tab = true;
        s.pane_question = true;
        assert_eq!(s.owner(), Layer::PaneQuestion);
        s.pane_question = false;
        assert_eq!(s.owner(), Layer::SshPrompt);
        assert!(!s.blocks_content());
    }

    #[test]
    fn a_question_never_takes_the_keyboard_from_the_sidebar_or_the_quick_connect_bar() {
        // Review F1: a question arriving while the user types in the quick-connect bar or the
        // sidebar must not take the rest of the typing (Enter would send the bar's text as a
        // password, an "n" would refuse a host key). Those layers keep the keyboard; the question
        // waits as a mark until the user goes to the pane.
        let mut s = base();
        s.pane_question = true;
        s.quick_connect_open = true;
        assert_eq!(s.owner(), Layer::QuickConnect);
        let mut s = base();
        s.pane_question = true;
        s.sidebar_active = true;
        assert_eq!(s.owner(), Layer::Sidebar);
        // In the panes, the dialog has it.
        s.sidebar_active = false;
        assert_eq!(s.owner(), Layer::PaneQuestion);
    }

    #[test]
    fn sidebar_menu_becomes_stale_when_bookmarks_hide_or_overlay_opens() {
        assert!(!sidebar_menu_is_stale(true, false, false));
        assert!(sidebar_menu_is_stale(false, false, false));
        assert!(sidebar_menu_is_stale(true, true, false));
        assert!(sidebar_menu_is_stale(true, false, true));
    }

    #[test]
    fn toolbar_editor_blocks_terminal_but_yields_to_modals_and_menus() {
        let mut s = base();
        s.quick_connect_open = true;
        s.sidebar_active = true;
        s.toolbar_editor_open = true;
        assert_eq!(s.owner(), Layer::ToolbarEditor);
        assert!(s.blocks_content());
        assert!(!terminal_may_have_keys(Some(s.owner())));
        assert!(!terminal_may_take_click(Some(s.owner())));
        assert!(!s.keyboard_in_panes());
        s.modals = vec![1];
        assert_eq!(s.owner(), Layer::Modal(1));
        s.modals.clear();
        s.menu_open = true;
        assert_eq!(s.owner(), Layer::Menu);
    }

    #[test]
    fn ai_and_widgets_drawers_take_keyboard_only_when_visible_and_active() {
        let mut s = base();
        s.ai_panel_active = true;
        s.ai_panel_visible = false;
        assert_eq!(s.owner(), Layer::Terminal);
        s.ai_panel_visible = true;
        assert_eq!(s.owner(), Layer::AiPanel);
        assert!(!s.keyboard_in_panes());
        assert!(!terminal_may_have_keys(Some(s.owner())));
        assert!(terminal_may_take_click(Some(s.owner())));

        s.modals.push(10);
        assert_eq!(s.owner(), Layer::Modal(10));
        s.modals.clear();

        s.ai_panel_active = false;
        s.widgets_panel_visible = true;
        s.widgets_panel_active = true;
        assert_eq!(s.owner(), Layer::WidgetsPanel);
        assert!(!terminal_may_have_keys(Some(s.owner())));
        assert!(terminal_may_take_click(Some(s.owner())));
    }

    // ---------------------------------------------------------------- one gate per window

    type TestGates = Gates<&'static str, u32>;

    fn publish(g: &mut TestGates, window: &'static str, owner: Layer, modals_open: bool) {
        g.update(window, |gate| {
            gate.owner = Some(owner);
            gate.dialog_open = modals_open;
            gate.modals_open = modals_open;
        });
    }

    #[test]
    fn a_dialog_in_one_window_does_not_close_the_terminals_of_another() {
        let mut g = TestGates::default();
        publish(&mut g, "a", Layer::Modal(1), true);
        publish(&mut g, "b", Layer::Terminal, false);
        // Window A's terminals are shut, B's are not: a drop or a key in B still reaches its pane.
        assert!(!terminal_may_have_keys(g.owner(&"a")));
        assert!(!terminal_may_take_click(g.owner(&"a")));
        assert!(terminal_may_have_keys(g.owner(&"b")));
        assert!(terminal_may_take_click(g.owner(&"b")));
        assert!(
            !g.get(&"b").unwrap().modals_open,
            "a Files question in B need not wait for A"
        );
        assert!(!g.get(&"b").unwrap().dialog_open, "B's tooltips stay");
        assert!(g.get(&"a").unwrap().modals_open);
    }

    #[test]
    fn both_windows_counting_as_active_cannot_overwrite_each_other() {
        // The old globals were last-writer-wins: A publishing after B (a focus switch where both
        // count as active) put A's owner in front of B's terminals. Each window owns its entry.
        let mut g = TestGates::default();
        publish(&mut g, "b", Layer::Sidebar, false);
        publish(&mut g, "a", Layer::Terminal, false);
        publish(&mut g, "b", Layer::Modal(7), true);
        publish(&mut g, "a", Layer::Terminal, false);
        assert_eq!(g.owner(&"a"), Some(Layer::Terminal));
        assert_eq!(g.owner(&"b"), Some(Layer::Modal(7)));
    }

    #[test]
    fn a_window_that_has_published_nothing_accepts_input_and_a_closed_one_is_forgotten() {
        let mut g = TestGates::default();
        assert!(terminal_may_have_keys(g.owner(&"new")), "start-up");
        publish(&mut g, "a", Layer::Palette, false);
        assert!(!terminal_may_have_keys(g.owner(&"a")));
        g.forget(&"a");
        assert!(g.get(&"a").is_none());
        assert!(terminal_may_have_keys(g.owner(&"a")));
    }

    #[test]
    fn the_tab_container_is_per_window() {
        let mut g = TestGates::default();
        g.update("a", |gate| gate.container = Some(1));
        g.update("b", |gate| gate.container = None);
        assert_eq!(g.get(&"a").unwrap().container, Some(1));
        assert_eq!(g.get(&"b").unwrap().container, None);
    }

    // ------------------------------------------------- dialogs hand the keyboard back by id

    #[test]
    fn the_top_dialog_gives_the_keyboard_back_to_what_it_saved() {
        let mut s = SavedFocus::<&str>::default();
        s.push(1, Some("sidebar"));
        assert_eq!(s.close(1), Some("sidebar"));
        s.push(2, None);
        assert_eq!(s.close(2), None, "nothing was saved: the terminal gets it");
    }

    #[test]
    fn closing_the_lower_dialog_first_still_restores_the_original_keyboard_place() {
        // Dialog 1 opened from the sidebar; dialog 2 opened over it (saved a field of dialog 1).
        let mut s = SavedFocus::<&str>::default();
        s.push(1, Some("sidebar"));
        s.push(2, Some("field-in-dialog-1"));
        // The lower one goes first: nothing to restore yet, the top one keeps the keyboard.
        assert_eq!(s.close(1), None);
        // When the top one closes, the keyboard goes where dialog 1 found it, not to a field of a
        // dialog that no longer exists (which the root refused, leaving it with the terminal).
        assert_eq!(s.close(2), Some("sidebar"));
    }

    #[test]
    fn a_dialog_closed_in_the_middle_of_three_passes_its_place_up_the_chain() {
        let mut s = SavedFocus::<&str>::default();
        s.push(1, Some("terminal"));
        s.push(2, Some("in-1"));
        s.push(3, Some("in-2"));
        assert_eq!(s.close(2), None);
        // 3 now sits over 1 and restores what 2 had saved (a place inside 1).
        assert_eq!(s.close(3), Some("in-1"));
        assert_eq!(s.close(1), Some("terminal"));
    }

    #[test]
    fn every_closing_order_of_three_dialogs_ends_at_the_original_place() {
        let orders = [
            [1, 2, 3],
            [1, 3, 2],
            [2, 1, 3],
            [2, 3, 1],
            [3, 1, 2],
            [3, 2, 1],
        ];
        for order in orders {
            let mut s = SavedFocus::<&str>::default();
            s.push(1, Some("origin"));
            s.push(2, Some("in-1"));
            s.push(3, Some("in-2"));
            let mut last = None;
            for id in order {
                last = s.close(id).or(last);
            }
            // Whichever closed last was the top of what remained; the final restore is the
            // origin whenever the bottom dialog is the last to go or its place was handed up.
            assert!(last.is_some(), "{order:?}");
            if order[2] == 1 {
                assert_eq!(last, Some("origin"), "{order:?}");
            }
        }
    }

    #[test]
    fn closing_a_dialog_that_is_not_open_changes_nothing() {
        let mut s = SavedFocus::<&str>::default();
        s.push(1, Some("origin"));
        assert_eq!(s.close(9), None);
        assert_eq!(s.close(1), Some("origin"));
        assert_eq!(s.close(1), None, "closing twice does not restore twice");
    }

    // ------------------------------------------- the keyboard home is set by the user's acts

    fn owner_with_home(home: Home) -> Layer {
        let mut s = FocusState {
            sidebar_visible: true,
            ai_panel_visible: true,
            widgets_panel_visible: true,
            ..FocusState::default()
        };
        s.set_home(home);
        s.owner()
    }

    #[test]
    fn each_home_is_the_owner_when_its_panel_is_shown() {
        assert_eq!(owner_with_home(Home::Panes), Layer::Terminal);
        assert_eq!(owner_with_home(Home::Sidebar), Layer::Sidebar);
        assert_eq!(owner_with_home(Home::AiPanel), Layer::AiPanel);
        assert_eq!(owner_with_home(Home::WidgetsPanel), Layer::WidgetsPanel);
    }

    #[test]
    fn a_press_that_focuses_nothing_still_moves_the_keyboard_to_its_region() {
        // The keyboard was in the sidebar; the user presses a pane divider (or the scroll bar, or
        // starts a float move). Nothing takes gpui focus, so the old owner (read back from gpui
        // focus) stayed the sidebar and the next keys went there. The press itself decides now.
        let home = home_after_pointer(Home::Sidebar, Region::Panes, false);
        assert_eq!(home, Home::Panes);
        assert_eq!(owner_with_home(home), Layer::Terminal);
        // The same for a press on a label in the AI drawer: it holds the keyboard from then on.
        let home = home_after_pointer(Home::Panes, Region::AiPanel, false);
        assert_eq!(owner_with_home(home), Layer::AiPanel);
        let home = home_after_pointer(home, Region::WidgetsPanel, false);
        assert_eq!(owner_with_home(home), Layer::WidgetsPanel);
        let home = home_after_pointer(home, Region::Sidebar, false);
        assert_eq!(owner_with_home(home), Layer::Sidebar);
    }

    #[test]
    fn the_search_bookmarks_shortcut_puts_the_keyboard_in_the_sidebar() {
        // Ctrl+Shift+L from the terminal: the typed name, Down and Return go to the search (the
        // e2e `pick` helper). It used to leave the home in the panes, so the owner stayed the
        // terminal and the keys went back to the shell.
        let mut s = FocusState {
            sidebar_visible: true,
            ..FocusState::default()
        };
        s.set_home(home_after_shortcut(Home::Panes, Home::Sidebar, s.owner()));
        assert_eq!(s.owner(), Layer::Sidebar, "from the terminal");
        // The same while a prompt waits in the tab (e2e-focus 10): the prompt does not have the
        // keyboard until Esc in the search brings it back.
        let mut s = FocusState {
            sidebar_visible: true,
            ssh_prompt_in_active_tab: true,
            ..FocusState::default()
        };
        s.set_home(home_after_shortcut(Home::Panes, Home::Sidebar, s.owner()));
        assert_eq!(s.owner(), Layer::Sidebar, "from a prompt");
        // From another panel too.
        assert_eq!(
            home_after_shortcut(Home::AiPanel, Home::Sidebar, Layer::AiPanel),
            Home::Sidebar
        );
    }

    #[test]
    fn a_shortcut_under_an_overlay_leaves_the_keyboard_where_it_is() {
        for owner in [
            Layer::Menu,
            Layer::Palette,
            Layer::Modal(1),
            Layer::ToolbarEditor,
            Layer::QuickConnect,
            Layer::PaneQuestion,
        ] {
            assert_eq!(
                home_after_shortcut(Home::Panes, Home::Sidebar, owner),
                Home::Panes,
                "{owner:?}"
            );
        }
    }

    #[test]
    fn a_press_in_the_panes_under_an_overlay_leaves_the_keyboard_where_it_is() {
        for home in [
            Home::Panes,
            Home::Sidebar,
            Home::AiPanel,
            Home::WidgetsPanel,
        ] {
            assert_eq!(home_after_pointer(home, Region::Panes, true), home);
        }
        // A press in a side panel is not refused by an overlay: it only reaches the panel when no
        // dialog covers it, and a menu closes on that same press.
        assert_eq!(
            home_after_pointer(Home::Panes, Region::Sidebar, true),
            Home::Sidebar
        );
    }

    #[test]
    fn exhaustively_the_owner_after_a_press_is_the_pressed_region_unless_an_overlay_is_up() {
        let regions = [
            Region::Panes,
            Region::Sidebar,
            Region::AiPanel,
            Region::WidgetsPanel,
            Region::FleetDiff,
        ];
        let homes = [
            Home::Panes,
            Home::Sidebar,
            Home::AiPanel,
            Home::WidgetsPanel,
            Home::FleetDiff,
        ];
        for from in homes {
            for r in regions {
                let mut s = FocusState {
                    sidebar_visible: true,
                    ai_panel_visible: true,
                    widgets_panel_visible: true,
                    fleet_diff_visible: true,
                    ..FocusState::default()
                };
                s.set_home(home_after_pointer(from, r, false));
                let expect = match r {
                    Region::Panes => Layer::Terminal,
                    Region::Sidebar => Layer::Sidebar,
                    Region::AiPanel => Layer::AiPanel,
                    Region::WidgetsPanel => Layer::WidgetsPanel,
                    Region::FleetDiff => Layer::FleetDiff,
                };
                assert_eq!(s.owner(), expect, "{from:?} then a press in {r:?}");
            }
        }
    }

    #[test]
    fn a_panel_that_is_not_shown_cannot_keep_the_keyboard() {
        assert_eq!(
            home_when_shown(Home::Sidebar, false, true, true, true),
            Home::Panes
        );
        assert_eq!(
            home_when_shown(Home::AiPanel, true, false, true, true),
            Home::Panes
        );
        assert_eq!(
            home_when_shown(Home::WidgetsPanel, true, true, false, true),
            Home::Panes
        );
        assert_eq!(
            home_when_shown(Home::FleetDiff, true, true, true, false),
            Home::Panes
        );
        assert_eq!(
            home_when_shown(Home::FleetDiff, false, false, false, true),
            Home::FleetDiff
        );
        assert_eq!(
            home_when_shown(Home::Sidebar, true, false, false, false),
            Home::Sidebar
        );
        assert_eq!(
            home_when_shown(Home::Panes, false, false, false, false),
            Home::Panes
        );
    }

    #[test]
    fn an_overlay_still_outranks_the_home_and_the_home_survives_it() {
        let mut s = FocusState {
            sidebar_visible: true,
            ..FocusState::default()
        };
        s.set_home(Home::Sidebar);
        s.modals = vec![1];
        assert_eq!(s.owner(), Layer::Modal(1));
        s.modals.clear();
        assert_eq!(
            s.owner(),
            Layer::Sidebar,
            "closing the dialog gives it back"
        );
    }

    #[test]
    fn a_view_window_is_held_back_by_an_overlay_in_its_terminal_window() {
        // The Files keys of a view in its own window: a dialog (or menu, palette, toolbar editor)
        // in the terminal window holds them back at once; any content owner leaves them alone.
        for o in [
            Layer::Modal(3),
            Layer::Menu,
            Layer::Palette,
            Layer::ToolbarEditor,
        ] {
            assert_eq!(view_window_owner(Some(o)), Some(o));
            assert!(!matches!(
                view_window_owner(Some(o)),
                Some(Layer::Terminal | Layer::Sidebar)
            ));
        }
        for o in [
            Layer::Terminal,
            Layer::Sidebar,
            Layer::QuickConnect,
            Layer::SshPrompt,
            Layer::PaneQuestion,
            Layer::AiPanel,
        ] {
            assert_eq!(view_window_owner(Some(o)), Some(Layer::Sidebar), "{o:?}");
        }
        assert_eq!(view_window_owner(None), None);
    }

    #[test]
    fn a_question_in_a_view_window_waits_for_its_terminal_windows_dialogs_only() {
        let mut g = TestGates::default();
        publish(&mut g, "t", Layer::Terminal, false);
        publish(&mut g, "u", Layer::Modal(1), true);
        let view = |h: &&str| h.starts_with('v');
        let waits = |host: Option<&'static str>, term: Option<&'static str>| {
            g.question_must_wait(gate_host(host, view, || term).as_ref())
        };
        // Hosted in a view window whose terminal window has no dialog: asks (the view window has
        // no gate of its own, which used to read as "gone").
        assert!(!waits(Some("v1"), Some("t")));
        assert!(
            waits(Some("v1"), Some("u")),
            "its terminal window has a dialog"
        );
        assert!(waits(Some("v1"), None), "no terminal window: hold back");
        // Other hosts are decided as before.
        assert!(!waits(Some("t"), None));
        assert!(waits(None, Some("t")));
    }

    #[test]
    fn a_question_waits_while_its_host_window_is_unknown_gone_or_has_a_dialog() {
        let mut g = TestGates::default();
        publish(&mut g, "a", Layer::Modal(1), true);
        publish(&mut g, "b", Layer::Terminal, false);
        assert!(
            g.question_must_wait(None),
            "not adopted or drawn yet: hold back"
        );
        assert!(
            g.question_must_wait(Some(&"gone")),
            "closed window: hold back"
        );
        assert!(g.question_must_wait(Some(&"a")), "own dialog: hold back");
        assert!(
            !g.question_must_wait(Some(&"b")),
            "another window's dialog does not"
        );
    }

    #[test]
    fn a_saved_place_keeps_the_handle_only_inside_its_home_layer() {
        // Rows dragged onto a terminal: home Panes, but the focused handle is a Files row of the
        // sidebar. Closing the dialog must go back to the panes, not to the sidebar.
        let p = saved_place(Home::Panes, Some("row"), |_| {
            HandleSite::Layer(Home::Sidebar)
        });
        assert_eq!(p.home, Home::Panes);
        assert_eq!(p.handle, None);
        let p = saved_place(Home::Sidebar, Some("row"), |_| {
            HandleSite::Layer(Home::Sidebar)
        });
        assert_eq!((p.home, p.handle), (Home::Sidebar, Some("row")));
    }

    #[test]
    fn a_saved_place_keeps_a_handle_that_no_layer_draws_now() {
        // e2e-update F: Install starts a download, the dialog draws Cancel in its place, and the
        // quit question opens in the same update that ends the download. The focused Install
        // button is in no drawn layer at that moment; dropping it sent the keyboard to the
        // dialog's frame on Escape, and the next Return did nothing. It is kept: the restore
        // checks it again against the layer as drawn then (`Root::apply_intent`).
        let p = saved_place(Home::Panes, Some("install"), |_| HandleSite::Nowhere);
        assert_eq!(p.handle, Some("install"));
        // A handle of another content layer is still not kept.
        let p = saved_place(Home::Panes, Some("row"), |_| {
            HandleSite::Layer(Home::AiPanel)
        });
        assert_eq!(p.handle, None);
    }

    #[test]
    fn a_press_in_the_panes_leaves_the_home_while_the_quick_connect_bar_owns_the_keyboard() {
        let mut s = FocusState {
            sidebar_visible: true,
            quick_connect_open: true,
            ..FocusState::default()
        };
        s.set_home(Home::Sidebar);
        assert!(
            !s.blocks_content(),
            "quick_connect_open alone is not a modal"
        );
        assert!(
            s.pointer_blocks_panes(),
            "dock navigation and pane clicks must both yield while Quick Connect is open"
        );
        assert_eq!(
            home_after_pointer(Home::Sidebar, Region::Panes, s.pointer_blocks_panes()),
            Home::Sidebar
        );
        s.quick_connect_open = false;
        assert!(!s.pointer_blocks_panes());
    }

    #[test]
    fn only_a_files_drag_released_over_a_region_moves_the_home() {
        assert!(drop_accepted(true, true));
        assert!(!drop_accepted(false, true), "a tab or float drag");
        assert!(!drop_accepted(true, false), "no drag in flight");
    }

    #[test]
    fn a_hidden_sidebar_cannot_own_the_keyboard_through_a_stale_home() {
        let shown = home_when_shown(Home::Sidebar, false, true, true, true);
        let mut s = FocusState {
            sidebar_visible: false,
            ..FocusState::default()
        };
        s.set_home(shown);
        assert_eq!(s.owner(), Layer::Terminal);
    }

    #[test]
    fn a_dialog_over_a_dialog_saves_the_field_focused_in_the_one_below() {
        // Dialog A has a field focused (a handle of no content layer). B opens over A: B saves
        // that field, so closing B lands in the field and not on A's default target.
        let p = saved_place(Home::Panes, Some("a-field"), |_| HandleSite::TopOverlay);
        assert_eq!(p.handle, Some("a-field"));
        // And the hand-up when A closes first keeps what A saved, not B's.
        let mut s = SavedFocus::<SavedPlace<&str>>::default();
        s.push(
            1,
            Some(saved_place(Home::Panes, Some("term"), |_| {
                HandleSite::Layer(Home::Panes)
            })),
        );
        s.push(
            2,
            Some(saved_place(Home::Panes, Some("a-field"), |_| {
                HandleSite::TopOverlay
            })),
        );
        assert_eq!(s.close(1).map(|p| p.handle), None);
        let back = s.close(2).unwrap();
        assert_eq!(back.handle, Some("term"));
    }
}
