//! Dragging a tab in the strip to reorder it.
//!
//! The mechanism is gpui's drag and drop. Every tab starts a drag with [`TabDrag`] as the drag
//! value (gpui starts it once the pointer has moved a couple of pixels with the button down; a
//! click that does not move is still an ordinary click). While the drag is active each tab (and
//! the empty space after the last one) reports which insertion slot the pointer is over, and the
//! window shows an insertion line there. Releasing over the strip drops; releasing anywhere else
//! ends the drag without effect, and so does Escape ([`TabGhost`] watches for it).
//!
//! What is dropped where is the caller's: [`TabDrag`] carries only the tab's id, a
//! [`DropTarget`] says where the pointer is, and [`TabHooks`] hands both to the window. A later
//! drop zone (docking the tab beside a pane) adds a variant to [`DropTarget`] and a drop handler
//! of its own on the pane area; the drag value, the ghost and the Escape handling stay as they are.
//!
//! The geometry is pure functions ([`slot_in_tab`], [`drop_move`]) and unit tested; the gpui part
//! is a thin layer that cannot be driven headlessly.

use crate::ui::dock::{self, PaneDropZone};
use crate::ui::floating::{FloatRect, ResizeEdge};
use crate::ui::palette::{Palette, hsla, hsla_a};
use crate::ui::panes::PaneId;
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL, srem};
use crate::ui::tiles::{Dir, Rect};
use crate::ui::titlebar::TitlebarLayout;
use gpui::{
    App, AppContext, Context, Div, DragMoveEvent, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Point, Render, Stateful, StatefulInteractiveElement, Styled,
    Subscription, Window, WindowId, div, px,
};
use std::cell::Cell;
use std::rc::Rc;

/// The drag value: which window and tab is being dragged (by id, never by index) and its title
/// for the ghost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabDrag {
    pub source_window: WindowId,
    pub tab_id: u64,
    pub title: String,
}

/// Drag value for rearranging a pane by its header (split/swap/move-to-tab/new-tab).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneDrag {
    pub pane_id: PaneId,
    pub title: String,
}

/// Drag value for moving a floating pane freely inside the tab area (and snapping to edges).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatMoveDrag {
    pub pane_id: PaneId,
    pub start_rect: FloatRect,
}

/// Drag value for resizing a floating pane from one of its 8 edge/corner handles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatResizeDrag {
    pub pane_id: PaneId,
    pub edge: ResizeEdge,
    pub start_rect: FloatRect,
}

/// What the window says about docking the dragged tab on one side of a pane: the zone is drawn
/// with the tab's name when allowed, and with the reason when not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockCue {
    Allowed,
    /// The panes would not all keep their minimum size.
    NoRoom,
    /// A rule refuses the dock; the few words say which.
    Refused(&'static str),
}

impl DockCue {
    pub fn allowed(self) -> bool {
        self == DockCue::Allowed
    }

    /// The words drawn in the zone: the dragged tab's name when allowed, else why not.
    pub fn text(self, dragged: Option<String>) -> Option<String> {
        match self {
            DockCue::Allowed => dragged,
            DockCue::NoRoom => Some("Not enough room".to_string()),
            DockCue::Refused(why) => Some(format!("Not allowed: {why}")),
        }
    }
}

/// Where a dragged tab would land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropTarget {
    /// Between tabs: slot `i` is the gap before tab `i`; slot `len` is after the last tab.
    Slot(usize),
    /// Onto the terminal area: on the `dir` side of the pane `pane` of the shown tab (a dock as
    /// a split, `ui/dock.rs`).
    Dock { pane: PaneId, dir: Dir },
}

/// Where a dragged pane header would land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneDropTarget {
    /// Into another tab on the strip.
    Tab(u64),
    /// Detached into a new tab (dropped on `+`).
    NewTab,
    /// Onto one of the 5 drop zones of a target pane in the active tab.
    Pane { pane: PaneId, zone: PaneDropZone },
}

type HoverFn = Rc<dyn Fn(&TabDrag, Option<DropTarget>, &mut Window, &mut App)>;
type DropFn = Rc<dyn Fn(&TabDrag, &mut Window, &mut App)>;
type TabIdFn = Rc<dyn Fn(u64, &mut Window, &mut App)>;
type MenuFn = Rc<dyn Fn(u64, Point<Pixels>, &mut Window, &mut App)>;
/// The "+" button's bounds as last painted (empty before the first paint), then the click.
type NewMenuFn = Rc<dyn Fn(gpui::Bounds<Pixels>, Point<Pixels>, &mut Window, &mut App)>;
type PickerFn = Rc<dyn Fn(Point<Pixels>, &mut Window, &mut App)>;
type PaneHoverFn = Rc<dyn Fn(PaneId, Option<PaneDropTarget>, &mut Window, &mut App)>;
type PaneTabDropFn = Rc<dyn Fn(PaneId, u64, &mut Window, &mut App)>;
type PaneDropFn = Rc<dyn Fn(PaneId, &mut Window, &mut App)>;

/// What the strip needs from the window, bundled so the strip's own code stays small.
#[derive(Clone)]
pub struct TabHooks {
    /// The window rendering this strip (placed on each `TabDrag` started from it).
    pub window_id: WindowId,
    /// Where the insertion line is drawn (the window sets it only for a drop that would move the
    /// tab), or None.
    pub indicator: Option<usize>,
    /// The side of a pane the tab would dock on and what the window says about it (a refused
    /// side is shown as not allowed, with the reason), or None.
    pub dock: Option<(PaneId, Dir, DockCue)>,
    /// Tab highlighted as a drop target for a dragged pane header.
    pub pane_tab_highlight: Option<u64>,
    /// `+` button highlighted as a drop target to detach a pane into a new tab.
    pub pane_new_highlight: bool,
    /// Target pane and 5-zone drop overlay for a dragged pane header, plus whether allowed.
    pub pane_drop: Option<(PaneId, PaneDropZone, bool)>,
    /// The tiled area in window coordinates (as last painted): a pointer inside it is not "left the
    /// strip" for the strip's row, whatever the order the listeners run in.
    pub content: Option<Rect>,
    /// Show the number at the start of each tab (`ui/tab_number.rs`).
    pub numbers: bool,
    /// Title bar chrome layout (whether trailing empty space drags the window).
    pub titlebar: TitlebarLayout,
    /// Live tear-off badge shown on `TabGhost` when the pointer is in tear-off territory.
    pub tear_off_hint: Rc<Cell<bool>>,
    /// The pointer is over a place a drag could land, or None when it is over none (also called
    /// with None when a drag starts, to forget the last drag's place).
    pub on_hover: HoverFn,
    /// The tab was dropped on the tab strip.
    pub on_strip_drop: DropFn,
    /// The tab was dropped on the tiled terminal area to dock as a split.
    pub on_dock_drop: DropFn,
    /// A dragged pane header hovered a strip tab, `+`, or pane drop zone.
    pub on_pane_hover: PaneHoverFn,
    /// A dragged pane header was dropped onto strip tab `tab_id`.
    pub on_pane_tab_drop: PaneTabDropFn,
    /// A dragged pane header was dropped onto `+` (new tab).
    pub on_pane_new_drop: PaneDropFn,
    /// A dragged pane header was dropped onto a pane's 5-zone overlay.
    pub on_pane_dock_drop: PaneDropFn,
    /// Right click on the tab with this id, at this window position.
    pub on_menu: MenuFn,
    /// Open the new-tab menu for a click on `+` (left or right): the button's bounds and the click.
    pub on_new_menu: NewMenuFn,
    /// Double click on the tab with this id: rename it.
    pub on_rename: TabIdFn,
    /// Click on the active zoomed tab's unzoom pill: end its zoom.
    pub on_unzoom: TabIdFn,
    /// Click on a tab group's header pill: toggle its collapsed state.
    pub on_toggle_group: TabIdFn,
    /// Open the overflowing tab-picker dropdown at this window position.
    pub on_picker: PickerFn,
    /// Tooltip of the new-tab button, a tab's close button, and the active zoomed tab's unzoom pill
    /// (with their shortcuts).
    pub new_tip: String,
    pub close_tip: String,
    pub unzoom_tip: String,
}

/// The insertion slot for a pointer at `x` over tab `index` that spans `left..left + width`:
/// before it in its left half, after it in its right half.
pub fn slot_in_tab(index: usize, x: f32, left: f32, width: f32) -> usize {
    if x < left + width / 2.0 {
        index
    } else {
        index + 1
    }
}

/// The slot of a pointer over a tab: before it in its left half, else the slot of the next tab
/// shown (`next_slot`: `index + 1` unless tabs the strip leaves out follow, such as a tmux
/// session's windows), so the insertion line is drawn on that next tab.
pub fn hover_slot(index: usize, next_slot: usize, x: f32, left: f32, width: f32) -> usize {
    if slot_in_tab(index, x, left, width) == index {
        index
    } else {
        next_slot
    }
}

/// The insertion slot for a pointer at `y` over vertical tab `index` spanning `top..top + height`:
/// before it in its top half, after it in its bottom half.
pub fn slot_in_vertical_tab(index: usize, y: f32, top: f32, height: f32) -> usize {
    if y < top + height / 2.0 {
        index
    } else {
        index + 1
    }
}

/// The slot of a pointer over a vertical tab: before it in its top half, else `next_slot` (the
/// next visible tab's slot).
pub fn hover_slot_vertical(index: usize, next_slot: usize, y: f32, top: f32, height: f32) -> usize {
    if slot_in_vertical_tab(index, y, top, height) == index {
        index
    } else {
        next_slot
    }
}

/// Where the dragged tab at `from` ends up when dropped in `slot` of a strip of `len` tabs: the
/// index it has after the move, or None when the drop changes nothing (the gap before or after the
/// tab itself, or a slot that does not exist).
pub fn drop_move(from: usize, slot: usize, len: usize) -> Option<usize> {
    if from >= len || slot > len {
        return None;
    }
    let to = if slot > from { slot - 1 } else { slot };
    (to != from).then_some(to)
}

/// Like [`drop_move`], but None too when the move would only pass hidden tabs (`shown` are the
/// workspace places of the tabs the strip draws): dragging a tmux session's entry over its own
/// right half drops it after its hidden windows, which changes nothing anyone can see.
pub fn visible_drop_move(from: usize, slot: usize, len: usize, shown: &[usize]) -> Option<usize> {
    let to = drop_move(from, slot, len)?;
    let passes_a_shown_tab = if to > from {
        shown.iter().any(|&s| s > from && s <= to)
    } else {
        shown.iter().any(|&s| s >= to && s < from)
    };
    passes_a_shown_tab.then_some(to)
}

/// The tab one place left or right of `from` in a strip of `len` tabs; None at the ends.
pub fn step(from: usize, right: bool, len: usize) -> Option<usize> {
    if from >= len {
        return None;
    }
    if right {
        (from + 1 < len).then_some(from + 1)
    } else {
        from.checked_sub(1)
    }
}

/// Is (`x`, `y`) inside a window of size (`width`, `height`)?
pub fn in_window_bounds(x: f32, y: f32, width: f32, height: f32) -> bool {
    x >= 0.0 && y >= 0.0 && x < width && y < height
}

/// Should releasing a dragged tab at (`x`, `y`) in a window of size (`win_w`, `win_h`) tear the
/// tab off into a new OS window? Only once the pointer has left the window: inside it, the strip
/// reorders and the terminal area splits, and a place that does neither drops nothing (so the
/// "New window" badge never stands where a split was expected). Never for the only tab of a
/// window, or while a strip or dock drop target is active.
pub fn should_tear_off(
    x: f32,
    y: f32,
    win_w: f32,
    win_h: f32,
    has_hover_target: bool,
    tab_count: usize,
) -> bool {
    tab_count > 1 && !has_hover_target && !in_window_bounds(x, y, win_w, win_h)
}

/// What follows the pointer while dragging, and the owner of the Escape handler (the handler goes
/// when the drag ends, because gpui drops this view then).
pub struct TabGhost {
    title: String,
    palette: Palette,
    tear_off: Rc<Cell<bool>>,
    _esc: Subscription,
}

impl Render for TabGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette;
        let tear = self.tear_off.get();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.accent))
            .bg(hsla(p.raised))
            .text_color(hsla(p.text))
            .text_size(srem(T_BODY))
            .max_w(px(280.0))
            .child(div().min_w_0().truncate().child(self.title.clone()))
            .children(tear.then(|| {
                div()
                    .flex_none()
                    .px(px(5.0))
                    .rounded(px(R_CONTROL))
                    .bg(hsla(p.accent))
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.accent_fg))
                    .child("New window")
            }))
    }
}

/// Ghost view shown while dragging a pane header (`PaneDrag`), and Escape canceller.
pub struct PaneGhost {
    pub title: String,
    pub palette: Palette,
    pub _esc: Subscription,
}

impl Render for PaneGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette;
        div()
            .px_3()
            .py_1()
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(p.accent))
            .bg(hsla(p.raised))
            .text_color(hsla(p.text))
            .text_size(srem(T_SMALL))
            .max_w(px(220.0))
            .truncate()
            .child(self.title.clone())
    }
}

/// Invisible ghost for live floating-pane move/resize drags; cancels cleanly on Escape.
pub struct FloatDragGhost {
    pub _esc: Subscription,
}

impl Render for FloatDragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Make a tab draggable and a drop target, and show the insertion line. `index` is its place
/// among `len` tabs (the insertion line is positioned inside the tab).
pub fn attach_tab(
    tab: Stateful<Div>,
    index: usize,
    next_slot: usize,
    len: usize,
    drag: TabDrag,
    hooks: &TabHooks,
    p: &Palette,
) -> Stateful<Div> {
    let p = *p;
    let id = drag.tab_id;
    let tear_off = hooks.tear_off_hint.clone();
    let (hover, hover_start, dropped, menu) = (
        hooks.on_hover.clone(),
        hooks.on_hover.clone(),
        hooks.on_strip_drop.clone(),
        hooks.on_menu.clone(),
    );
    let (p_hover, p_drop) = (hooks.on_pane_hover.clone(), hooks.on_pane_tab_drop.clone());
    let (f_hover, f_drop) = (hooks.on_pane_hover.clone(), hooks.on_pane_tab_drop.clone());
    let mut tab = tab
        .relative()
        .on_drag(drag, move |d, _at, window, cx| {
            tear_off.set(false);
            hover_start(d, None, window, cx);
            let title = d.title.clone();
            let tear_off = tear_off.clone();
            cx.new(|cx| TabGhost {
                title,
                palette: p,
                tear_off,
                // Escape ends the drag (and is not typed into the terminal behind it).
                _esc: cx.intercept_keystrokes(|ev, window, cx| {
                    if ev.keystroke.key == "escape" && cx.has_active_drag() {
                        cx.stop_active_drag(window);
                        cx.stop_propagation();
                    }
                }),
            })
        })
        .on_drag_move::<TabDrag>(move |ev: &DragMoveEvent<TabDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                let slot = hover_slot(
                    index,
                    next_slot,
                    f32::from(ev.event.position.x),
                    f32::from(ev.bounds.left()),
                    f32::from(ev.bounds.size.width),
                );
                let drag = ev.drag(cx).clone();
                hover(&drag, Some(DropTarget::Slot(slot)), window, cx);
            }
        })
        .on_drop::<TabDrag>(move |d, window, cx| dropped(d, window, cx))
        .on_drag_move::<PaneDrag>(move |ev: &DragMoveEvent<PaneDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                p_hover(
                    ev.drag(cx).pane_id,
                    Some(PaneDropTarget::Tab(id)),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<PaneDrag>(move |d, window, cx| p_drop(d.pane_id, id, window, cx))
        .on_drag_move::<FloatMoveDrag>(move |ev: &DragMoveEvent<FloatMoveDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                f_hover(
                    ev.drag(cx).pane_id,
                    Some(PaneDropTarget::Tab(id)),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<FloatMoveDrag>(move |d, window, cx| f_drop(d.pane_id, id, window, cx))
        .on_mouse_down(MouseButton::Right, move |ev, window, cx| {
            menu(id, ev.position, window, cx);
            cx.stop_propagation();
        });
    if hooks.pane_tab_highlight == Some(id) {
        tab = tab.child(
            div()
                .absolute()
                .inset_0()
                .border_2()
                .border_color(hsla(p.accent))
                .bg(hsla_a(p.accent, 0.16)),
        );
    }
    if hooks.indicator == Some(index) {
        tab = tab.child(indicator_line(&p, true));
    } else if hooks.indicator == Some(index + 1) && index + 1 == len {
        tab = tab.child(indicator_line(&p, false));
    }
    tab
}

/// Like [`attach_tab`], for a vertical tab strip: splits hit-testing along the Y axis and draws a
/// horizontal insertion bar at the top or bottom edge of the tab row.
pub fn attach_vertical_tab(
    tab: Stateful<Div>,
    index: usize,
    next_slot: usize,
    len: usize,
    drag: TabDrag,
    hooks: &TabHooks,
    p: &Palette,
) -> Stateful<Div> {
    let p = *p;
    let id = drag.tab_id;
    let tear_off = hooks.tear_off_hint.clone();
    let (hover, hover_start, dropped, menu) = (
        hooks.on_hover.clone(),
        hooks.on_hover.clone(),
        hooks.on_strip_drop.clone(),
        hooks.on_menu.clone(),
    );
    let (p_hover, p_drop) = (hooks.on_pane_hover.clone(), hooks.on_pane_tab_drop.clone());
    let (f_hover, f_drop) = (hooks.on_pane_hover.clone(), hooks.on_pane_tab_drop.clone());
    let mut tab = tab
        .relative()
        .on_drag(drag, move |d, _at, window, cx| {
            tear_off.set(false);
            hover_start(d, None, window, cx);
            let title = d.title.clone();
            let tear_off = tear_off.clone();
            cx.new(|cx| TabGhost {
                title,
                palette: p,
                tear_off,
                _esc: cx.intercept_keystrokes(|ev, window, cx| {
                    if ev.keystroke.key == "escape" && cx.has_active_drag() {
                        cx.stop_active_drag(window);
                        cx.stop_propagation();
                    }
                }),
            })
        })
        .on_drag_move::<TabDrag>(move |ev: &DragMoveEvent<TabDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                let slot = hover_slot_vertical(
                    index,
                    next_slot,
                    f32::from(ev.event.position.y),
                    f32::from(ev.bounds.top()),
                    f32::from(ev.bounds.size.height),
                );
                let drag = ev.drag(cx).clone();
                hover(&drag, Some(DropTarget::Slot(slot)), window, cx);
            }
        })
        .on_drop::<TabDrag>(move |d, window, cx| dropped(d, window, cx))
        .on_drag_move::<PaneDrag>(move |ev: &DragMoveEvent<PaneDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                p_hover(
                    ev.drag(cx).pane_id,
                    Some(PaneDropTarget::Tab(id)),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<PaneDrag>(move |d, window, cx| p_drop(d.pane_id, id, window, cx))
        .on_drag_move::<FloatMoveDrag>(move |ev: &DragMoveEvent<FloatMoveDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                f_hover(
                    ev.drag(cx).pane_id,
                    Some(PaneDropTarget::Tab(id)),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<FloatMoveDrag>(move |d, window, cx| f_drop(d.pane_id, id, window, cx))
        .on_mouse_down(MouseButton::Right, move |ev, window, cx| {
            menu(id, ev.position, window, cx);
            cx.stop_propagation();
        });
    if hooks.pane_tab_highlight == Some(id) {
        tab = tab.child(
            div()
                .absolute()
                .inset_0()
                .border_2()
                .border_color(hsla(p.accent))
                .bg(hsla_a(p.accent, 0.16)),
        );
    }
    if hooks.indicator == Some(index) {
        tab = tab.child(vertical_indicator_line(&p, true));
    } else if hooks.indicator == Some(index + 1) && index + 1 == len {
        tab = tab.child(vertical_indicator_line(&p, false));
    }
    tab
}

/// Empty trailing drop space below the last tab in the vertical strip.
pub fn vertical_trailing_space(len: usize, hooks: &TabHooks, p: &Palette) -> Stateful<Div> {
    let (hover, dropped) = (hooks.on_hover.clone(), hooks.on_strip_drop.clone());
    let (p_hover, f_hover) = (hooks.on_pane_hover.clone(), hooks.on_pane_hover.clone());
    let (p_drop, f_drop) = (
        hooks.on_pane_new_drop.clone(),
        hooks.on_pane_new_drop.clone(),
    );
    let p = *p;
    let lit = hooks.pane_new_highlight;
    div()
        .id("vtab-drop-end")
        .relative()
        .flex_1()
        .w_full()
        .min_h(px(24.0))
        .on_drag_move::<TabDrag>(move |ev: &DragMoveEvent<TabDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                let drag = ev.drag(cx).clone();
                hover(&drag, Some(DropTarget::Slot(len)), window, cx);
            }
        })
        .on_drop::<TabDrag>(move |d, window, cx| dropped(d, window, cx))
        .on_drag_move::<PaneDrag>(move |ev: &DragMoveEvent<PaneDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                p_hover(
                    ev.drag(cx).pane_id,
                    Some(PaneDropTarget::NewTab),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<PaneDrag>(move |d, window, cx| p_drop(d.pane_id, window, cx))
        .on_drag_move::<FloatMoveDrag>(move |ev: &DragMoveEvent<FloatMoveDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                f_hover(
                    ev.drag(cx).pane_id,
                    Some(PaneDropTarget::NewTab),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<FloatMoveDrag>(move |d, window, cx| f_drop(d.pane_id, window, cx))
        .children(lit.then(|| {
            div()
                .absolute()
                .inset_0()
                .m(px(3.0))
                .flex()
                .items_center()
                .px_2()
                .overflow_hidden()
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.accent))
                .bg(hsla_a(p.accent, 0.18))
                .text_size(srem(T_SMALL))
                .text_color(hsla(p.text))
                .child("New tab")
        }))
}

/// The empty space after the last tab: a drop there lands after it (for `TabDrag`), and a pane
/// header (`PaneDrag` / `FloatMoveDrag`) dropped there becomes a tab of its own, as on `+`.
pub fn trailing_space(len: usize, hooks: &TabHooks, p: &Palette) -> Stateful<Div> {
    let (hover, dropped) = (hooks.on_hover.clone(), hooks.on_strip_drop.clone());
    let (p_hover, f_hover) = (hooks.on_pane_hover.clone(), hooks.on_pane_hover.clone());
    let (p_drop, f_drop) = (
        hooks.on_pane_new_drop.clone(),
        hooks.on_pane_new_drop.clone(),
    );
    let p = *p;
    let lit = hooks.pane_new_highlight;
    div()
        .id("tab-drop-end")
        .relative()
        .flex_1()
        .h_full()
        .min_w(px(24.0))
        .on_drag_move::<TabDrag>(move |ev: &DragMoveEvent<TabDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                let drag = ev.drag(cx).clone();
                hover(&drag, Some(DropTarget::Slot(len)), window, cx);
            }
        })
        // The insertion line for this slot is drawn by the last tab, at its right edge.
        .on_drop::<TabDrag>(move |d, window, cx| dropped(d, window, cx))
        .on_drag_move::<PaneDrag>(move |ev: &DragMoveEvent<PaneDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                p_hover(
                    ev.drag(cx).pane_id,
                    Some(PaneDropTarget::NewTab),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<PaneDrag>(move |d, window, cx| p_drop(d.pane_id, window, cx))
        .on_drag_move::<FloatMoveDrag>(move |ev: &DragMoveEvent<FloatMoveDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                f_hover(
                    ev.drag(cx).pane_id,
                    Some(PaneDropTarget::NewTab),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<FloatMoveDrag>(move |d, window, cx| f_drop(d.pane_id, window, cx))
        .children(lit.then(|| {
            div()
                .absolute()
                .inset_0()
                .m(px(3.0))
                .flex()
                .items_center()
                .px_2()
                .overflow_hidden()
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.accent))
                .bg(hsla_a(p.accent, 0.18))
                .text_size(srem(T_SMALL))
                .text_color(hsla(p.text))
                .child("New tab")
        }))
}

/// Is (`x`, `y`) inside `r` (its near edges in, its far edges out)?
pub fn in_rect(r: Rect, x: f32, y: f32) -> bool {
    x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}

/// The pointer left the strip altogether: no place to land for `TabDrag` (set on the strip's row).
pub fn attach_row(row: Stateful<Div>, hooks: &TabHooks) -> Stateful<Div> {
    let hover = hooks.on_hover.clone();
    let content = hooks.content;
    row.on_drag_move::<TabDrag>(move |ev: &DragMoveEvent<TabDrag>, window, cx| {
        let at = ev.event.position;
        let over_content = content.is_some_and(|r| in_rect(r, f32::from(at.x), f32::from(at.y)));
        if !ev.bounds.contains(&at) && !over_content {
            let drag = ev.drag(cx).clone();
            hover(&drag, None, window, cx);
        }
    })
}

/// The pointer left the whole tab bar (tabs + `+` button) and is not over the content area:
/// clear strip/button drop highlights for `PaneDrag` and `FloatMoveDrag` without racing `+`.
pub fn attach_pane_bar(bar: Stateful<Div>, hooks: &TabHooks) -> Stateful<Div> {
    let p_hover = hooks.on_pane_hover.clone();
    let f_hover = hooks.on_pane_hover.clone();
    let content = hooks.content;
    bar.on_drag_move::<PaneDrag>(move |ev: &DragMoveEvent<PaneDrag>, window, cx| {
        let at = ev.event.position;
        let over_content = content.is_some_and(|r| in_rect(r, f32::from(at.x), f32::from(at.y)));
        if !ev.bounds.contains(&at) && !over_content {
            p_hover(ev.drag(cx).pane_id, None, window, cx);
        }
    })
    .on_drag_move::<FloatMoveDrag>(move |ev: &DragMoveEvent<FloatMoveDrag>, window, cx| {
        let at = ev.event.position;
        let over_content = content.is_some_and(|r| in_rect(r, f32::from(at.x), f32::from(at.y)));
        if !ev.bounds.contains(&at) && !over_content {
            f_hover(ev.drag(cx).pane_id, None, window, cx);
        }
    })
}

/// The tab a drag of the shown tab docks into: dragging the tab one is looking at over its own
/// terminal area means "put it beside the other tab" (the owner's gesture: take the tab, drag it
/// into the right part of the window). The area then stands for `title`'s tab, laid out as
/// `panes` in the same box.
#[derive(Clone, Debug, PartialEq)]
pub struct DockPartner {
    pub title: String,
    pub panes: Vec<(PaneId, Rect)>,
}

/// Where a tab dragged over the terminal area at (`x`, `y`) (area coordinates) would dock: on a
/// side of one of `panes` (the shown tab's), or, when the dragged tab is the shown one, on a side
/// of one of the partner's panes (None without a partner: the only tab has nothing to go beside).
pub fn dock_target_at(
    same_tab: bool,
    panes: &[(PaneId, Rect)],
    partner: Option<&DockPartner>,
    x: f32,
    y: f32,
) -> Option<(PaneId, Dir)> {
    if same_tab {
        dock::pane_zone_at(&partner?.panes, x, y)
    } else {
        dock::pane_zone_at(panes, x, y)
    }
}

/// The tiled area of the shown tab (`tab_id`) while a tab or pane is dragged: handles both
/// `TabDrag` (4-edge tab docking, including cross-window) and `PaneDrag` (5-zone split/swap pane rearrangement).
/// `partner` is the tab a drag of the shown tab itself docks into (see [`DockPartner`]), and
/// `dragged` the dragged tab's title, written in the zone it would take.
pub fn attach_dock_area(
    area: Stateful<Div>,
    tab_id: u64,
    panes: Vec<(PaneId, Rect)>,
    partner: Option<DockPartner>,
    dragged: Option<String>,
    hooks: &TabHooks,
    p: &Palette,
) -> Stateful<Div> {
    let hover = hooks.on_hover.clone();
    let dropped = hooks.on_dock_drop.clone();
    let pane_hover = hooks.on_pane_hover.clone();
    let pane_dropped = hooks.on_pane_dock_drop.clone();
    let win_id = hooks.window_id;
    // A zone on the partner's panes: the area stands for the partner's tab (drawn over the shown
    // tab's own content, which is the one leaving).
    let stand_in = partner.as_ref().filter(|pt| {
        hooks
            .dock
            .is_some_and(|(pane, _, _)| pt.panes.iter().any(|(id, _)| *id == pane))
    });
    let shown = hooks.dock.and_then(|(pane, dir, dock_cue)| {
        let r = panes
            .iter()
            .chain(stand_in.iter().flat_map(|pt| pt.panes.iter()))
            .find(|(id, _)| *id == pane)?
            .1;
        Some((dock::zone_rect(r, dir), dock_cue))
    });
    let stand_in = stand_in.cloned();
    let pane_shown = hooks.pane_drop.and_then(|(pane, zone, ok)| {
        let r = panes.iter().find(|(id, _)| *id == pane)?.1;
        Some((dock::pane_drop_zone_rect(r, zone), zone, ok))
    });
    let panes_for_tab = panes.clone();
    let panes_for_pane = panes;
    let mut area = area
        .on_drag_move::<TabDrag>(move |ev: &DragMoveEvent<TabDrag>, window, cx| {
            let at = ev.event.position;
            let d = ev.drag(cx).clone();
            let same_tab = d.source_window == win_id && d.tab_id == tab_id;
            if ev.bounds.contains(&at) {
                let target = dock_target_at(
                    same_tab,
                    &panes_for_tab,
                    partner.as_ref(),
                    f32::from(at.x - ev.bounds.left()),
                    f32::from(at.y - ev.bounds.top()),
                )
                .map(|(pane, dir)| DropTarget::Dock { pane, dir });
                hover(&d, target, window, cx);
            } else if at.y >= ev.bounds.top() {
                // Left the area sideways or downwards; above it is the strip, which reports itself.
                hover(&d, None, window, cx);
            }
        })
        .on_drag_move::<PaneDrag>(move |ev: &DragMoveEvent<PaneDrag>, window, cx| {
            let at = ev.event.position;
            let id = ev.drag(cx).pane_id;
            if ev.bounds.contains(&at) {
                let target = dock::pane_target_at(
                    &panes_for_pane,
                    f32::from(at.x - ev.bounds.left()),
                    f32::from(at.y - ev.bounds.top()),
                )
                .filter(|(pane, _)| *pane != id)
                .map(|(pane, zone)| PaneDropTarget::Pane { pane, zone });
                pane_hover(id, target, window, cx);
            } else if at.y >= ev.bounds.top() {
                pane_hover(id, None, window, cx);
            }
        });
    if let Some(pt) = &stand_in {
        // The shown tab is the one being dragged away: veil it and draw the partner's panes, so
        // the zone reads as "this tab goes here, beside that one".
        let mut veil = div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(hsla_a(p.bg, 0.92));
        for (_, r) in &pt.panes {
            veil = veil.child(
                div()
                    .absolute()
                    .left(px(r.x + 4.0))
                    .top(px(r.y + 4.0))
                    .w(px((r.w - 8.0).max(0.0)))
                    .h(px((r.h - 8.0).max(0.0)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.text_dim))
                    .text_size(srem(T_BODY))
                    .text_color(hsla(p.text_dim))
                    .child(div().max_w_full().px_2().truncate().child(pt.title.clone())),
            );
        }
        area = area.child(veil);
    }
    if let Some((z, dock_cue)) = shown {
        let tone = if dock_cue.allowed() { p.accent } else { p.warn };
        let cue = dock_cue.text(dragged.clone());
        area = area.child(
            div()
                .id("dock-catcher")
                .occlude()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_drop::<TabDrag>(move |d, window, cx| dropped(d, window, cx))
                .child(
                    div()
                        .absolute()
                        .left(px(z.x))
                        .top(px(z.y))
                        .w(px(z.w))
                        .h(px(z.h))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(hsla_a(tone, 0.25))
                        .border_2()
                        .border_color(hsla(tone))
                        .text_size(srem(T_BODY))
                        .text_color(hsla(p.text))
                        .children(cue.map(|c| div().max_w_full().px_2().truncate().child(c))),
                ),
        );
    }
    if let Some((z, zone, allowed)) = pane_shown {
        let tone = if allowed { p.accent } else { p.warn };
        let cue = if !allowed {
            Some("Not enough room")
        } else if zone == PaneDropZone::Center {
            Some("Swap")
        } else {
            None
        };
        area = area.child(
            div()
                .id("pane-drop-catcher")
                .occlude()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_drop::<PaneDrag>(move |d, window, cx| pane_dropped(d.pane_id, window, cx))
                .child(
                    div()
                        .absolute()
                        .left(px(z.x))
                        .top(px(z.y))
                        .w(px(z.w))
                        .h(px(z.h))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(hsla_a(tone, 0.25))
                        .border_2()
                        .border_color(hsla(tone))
                        .text_size(srem(T_BODY))
                        .text_color(hsla(p.text))
                        .children(cue),
                ),
        );
    }
    area
}

fn indicator_line(p: &Palette, left: bool) -> impl IntoElement {
    let l = div()
        .absolute()
        .top_0()
        .bottom_0()
        .w(px(2.0))
        .bg(hsla(p.accent));
    if left { l.left_0() } else { l.right_0() }
}

fn vertical_indicator_line(p: &Palette, top: bool) -> Div {
    let l = div()
        .absolute()
        .left_0()
        .right_0()
        .h(px(2.0))
        .bg(hsla(p.accent));
    if top { l.top_0() } else { l.bottom_0() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pointer_over_the_tile_area_is_not_outside_the_strips_reach() {
        let r = Rect::new(100.0, 50.0, 400.0, 200.0);
        assert!(in_rect(r, 100.0, 50.0));
        assert!(in_rect(r, 499.0, 249.0));
        assert!(!in_rect(r, 500.0, 100.0));
        assert!(!in_rect(r, 300.0, 49.0));
        assert!(!in_rect(r, 99.0, 100.0));
    }

    #[test]
    fn the_dock_cue_says_why_a_side_is_refused() {
        // Audit 4 D4: every refusal was drawn as "Not enough room".
        assert_eq!(
            DockCue::Allowed.text(Some("Web".into())).as_deref(),
            Some("Web")
        );
        assert_eq!(
            DockCue::NoRoom.text(Some("Web".into())).as_deref(),
            Some("Not enough room")
        );
        let tmux = DockCue::Refused("tmux window").text(Some("Web".into()));
        assert_eq!(tmux.as_deref(), Some("Not allowed: tmux window"));
        assert!(!DockCue::Refused("x").allowed() && !DockCue::NoRoom.allowed());
        assert!(DockCue::Allowed.allowed());
    }

    #[test]
    fn the_shown_tab_dragged_over_its_own_area_targets_the_partner_tab() {
        let own = PaneId::alloc();
        let other = PaneId::alloc();
        let panes = vec![(own, Rect::new(0.0, 0.0, 800.0, 600.0))];
        let partner = DockPartner {
            title: "Other".into(),
            panes: vec![(other, Rect::new(0.0, 0.0, 800.0, 600.0))],
        };
        // A tab that is not shown docks beside the shown tab's pane.
        assert_eq!(
            dock_target_at(false, &panes, Some(&partner), 700.0, 300.0),
            Some((own, Dir::Right))
        );
        // The shown tab itself docks beside the partner's pane: the right part of the window is
        // "to the right of the other tab".
        assert_eq!(
            dock_target_at(true, &panes, Some(&partner), 700.0, 300.0),
            Some((other, Dir::Right))
        );
        assert_eq!(
            dock_target_at(true, &panes, Some(&partner), 100.0, 300.0),
            Some((other, Dir::Left))
        );
        // The only tab has nothing to go beside.
        assert_eq!(dock_target_at(true, &panes, None, 700.0, 300.0), None);
    }

    #[test]
    fn the_slot_is_before_a_tab_in_its_left_half_and_after_it_in_its_right_half() {
        // A tab at index 2 spanning 100..200.
        assert_eq!(slot_in_tab(2, 100.0, 100.0, 100.0), 2, "its left edge");
        assert_eq!(slot_in_tab(2, 149.9, 100.0, 100.0), 2);
        assert_eq!(
            slot_in_tab(2, 150.0, 100.0, 100.0),
            3,
            "the middle goes right"
        );
        assert_eq!(slot_in_tab(2, 199.9, 100.0, 100.0), 3);
        // Neighbouring tabs agree on the gap between them (slot 3 is the right of tab 2 and
        // the left of tab 3).
        assert_eq!(slot_in_tab(3, 200.0, 200.0, 90.0), 3);
        // A zero-width tab (not laid out yet) falls on the right.
        assert_eq!(slot_in_tab(0, 5.0, 5.0, 0.0), 1);
    }

    #[test]
    fn the_right_half_of_a_tab_means_the_next_tab_shown_not_a_hidden_one() {
        // Tab 1 spans 100..200; its hidden windows are tabs 2 and 3, the next shown tab is 4.
        assert_eq!(hover_slot(1, 4, 120.0, 100.0, 100.0), 1);
        assert_eq!(hover_slot(1, 4, 180.0, 100.0, 100.0), 4);
        assert_eq!(
            hover_slot(1, 2, 180.0, 100.0, 100.0),
            2,
            "nothing hidden: index + 1"
        );
    }

    #[test]
    fn vertical_tab_slots_split_on_y_axis_and_skip_hidden_tabs() {
        // Tab at index 2 spanning y = 60..90 (height 30).
        assert_eq!(slot_in_vertical_tab(2, 60.0, 60.0, 30.0), 2);
        assert_eq!(slot_in_vertical_tab(2, 74.9, 60.0, 30.0), 2);
        assert_eq!(slot_in_vertical_tab(2, 75.0, 60.0, 30.0), 3);
        assert_eq!(slot_in_vertical_tab(2, 89.9, 60.0, 30.0), 3);
        // Collapsed group hides slots 2 & 3 -> next_slot = 4.
        assert_eq!(hover_slot_vertical(1, 4, 65.0, 60.0, 30.0), 1);
        assert_eq!(hover_slot_vertical(1, 4, 80.0, 60.0, 30.0), 4);
    }

    #[test]
    fn a_drop_moves_the_tab_to_the_index_it_has_afterwards() {
        // Four tabs, dragging tab 1.
        assert_eq!(drop_move(1, 0, 4), Some(0), "before the first");
        assert_eq!(drop_move(1, 1, 4), None, "the gap before itself");
        assert_eq!(drop_move(1, 2, 4), None, "the gap after itself");
        assert_eq!(drop_move(1, 3, 4), Some(2));
        assert_eq!(drop_move(1, 4, 4), Some(3), "after the last");
        // Dragging the last and the first.
        assert_eq!(drop_move(3, 0, 4), Some(0));
        assert_eq!(drop_move(3, 4, 4), None);
        assert_eq!(drop_move(0, 4, 4), Some(3));
        assert_eq!(drop_move(0, 1, 4), None);
        // Nothing that is not a tab or a slot.
        assert_eq!(drop_move(4, 0, 4), None);
        assert_eq!(drop_move(0, 5, 4), None);
        assert_eq!(drop_move(0, 0, 0), None);
    }

    #[test]
    fn a_drop_that_only_passes_hidden_tabs_is_no_move() {
        // Tabs: 0 plain, 1 a session's entry, 2 and 3 its hidden windows, 4 plain.
        let shown = [0, 1, 4];
        // Over the entry's own right half (the slot of the next tab shown): nothing to see.
        assert_eq!(visible_drop_move(1, 4, 5, &shown), None);
        // Past the next shown tab, and to the left: real moves.
        assert_eq!(visible_drop_move(1, 5, 5, &shown), Some(4));
        assert_eq!(visible_drop_move(1, 0, 5, &shown), Some(0));
        // A plain tab moved over the hidden ones lands after them.
        assert_eq!(visible_drop_move(0, 4, 5, &shown), Some(3));
        // Leftwards over hidden tabs only.
        assert_eq!(visible_drop_move(4, 2, 5, &shown), None);
        assert_eq!(visible_drop_move(4, 1, 5, &shown), Some(1));
    }

    #[test]
    fn every_drop_slot_gives_the_order_a_person_would_expect() {
        // Apply the move to a list and compare with "take it out, put it in the gap".
        for len in 1..6usize {
            for from in 0..len {
                for slot in 0..=len {
                    let mut v: Vec<usize> = (0..len).collect();
                    let want = {
                        let mut w = v.clone();
                        // Put the tab in the gap, then remove its old copy.
                        w.insert(slot, from);
                        let old = if slot <= from { from + 1 } else { from };
                        w.remove(old);
                        w
                    };
                    if let Some(to) = drop_move(from, slot, len) {
                        let t = v.remove(from);
                        v.insert(to, t);
                    }
                    assert_eq!(v, want, "len {len} from {from} slot {slot}");
                }
            }
        }
    }

    #[test]
    fn stepping_stops_at_the_ends() {
        assert_eq!(step(1, false, 3), Some(0));
        assert_eq!(step(1, true, 3), Some(2));
        assert_eq!(step(0, false, 3), None);
        assert_eq!(step(2, true, 3), None);
        assert_eq!(step(0, true, 1), None);
        assert_eq!(step(5, true, 3), None);
        assert_eq!(step(0, false, 0), None);
    }

    #[test]
    fn tear_off_only_outside_the_window_with_several_tabs_and_no_target() {
        // Single tab never tears off.
        assert!(!should_tear_off(-20.0, 10.0, 1000.0, 640.0, false, 1));
        // Active strip or dock hover suppresses tear-off.
        assert!(!should_tear_off(-20.0, 10.0, 1000.0, 640.0, true, 2));
        // Anywhere inside the window: near the strip, over the terminal area (the owner's case:
        // the right part of the window), over the sidebar.
        assert!(!should_tear_off(200.0, 50.0, 1000.0, 640.0, false, 2));
        assert!(!should_tear_off(850.0, 320.0, 1000.0, 640.0, false, 2));
        assert!(!should_tear_off(20.0, 600.0, 1000.0, 640.0, false, 2));
        // Dragged outside window bounds on any side: tear-off.
        assert!(should_tear_off(-5.0, 10.0, 1000.0, 640.0, false, 2));
        assert!(should_tear_off(1005.0, 10.0, 1000.0, 640.0, false, 2));
        assert!(should_tear_off(200.0, 650.0, 1000.0, 640.0, false, 2));
        assert!(should_tear_off(200.0, -10.0, 1000.0, 640.0, false, 2));
    }
}
