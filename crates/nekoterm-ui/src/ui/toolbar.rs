//! Global customizable toolbar bar: normal mode rendering, live status widgets, dropdown menu
//! helpers, and edit-mode drag-and-drop hooks.

use crate::actions::{self, Action, Keymap};
use crate::ui::broadcast::Scope as BroadcastScope;
use crate::ui::display::display_text;
use crate::ui::icons::{self, Seg};
use crate::ui::menu::MenuItem;
use crate::ui::palette::{Palette, hsla, hsla_a};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL, scaled_px, srem};
use crate::ui::tooltip::chrome_tooltip;
use gpui::{
    App, AppContext, Context, Div, DragMoveEvent, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Point, Render, Stateful, StatefulInteractiveElement, Styled,
    Subscription, Window, div, px,
};
use nekoterm_store::toolbar::{
    ToolbarConfig, ToolbarItem, ToolbarItemKind, ToolbarLabelMode, ToolbarWidgetKind,
};
use std::collections::HashSet;
use std::rc::Rc;

/// Height of the global toolbar when visible.
pub const TOOLBAR_HEIGHT: f32 = 34.0;

/// Tooltip and toolbar text when session logging was explicitly stopped for the active tab.
pub const LOG_STOPPED_HINT: &str =
    "Logging was stopped for this tab, so nothing is recorded. Click to start logging it again.";

/// Logging status of the active pane as reflected by the toolbar's `LoggingToggle` widget.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolbarLogState {
    #[default]
    Off,
    Logging,
    Failed(String),
}

/// Live runtime state reflected by toolbar widgets and bookmark/quick-command buttons.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolbarLiveState {
    pub broadcast_scope: Option<BroadcastScope>,
    pub broadcast_panes: usize,
    pub session_label: Option<String>,
    pub session_connected: bool,
    pub log_status: ToolbarLogState,
    /// The active pane was kept out of logging that would otherwise run (`LogMeta::excluded`).
    pub log_stopped: bool,
    pub has_active_terminal: bool,
    pub known_bookmarks: HashSet<String>,
    pub known_quick_commands: HashSet<String>,
}

/// Resolved presentation of one `ToolbarItemKind::Button`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedButton {
    pub action: Option<Action>,
    pub available: bool,
    pub icon_id: &'static str,
    pub label: String,
    pub tooltip: String,
}

/// Resolve a button's stored action/icon/label/tooltip against `actions::parse`, live store IDs,
/// and the active keymap. Unknown actions or deleted bookmark/quick-command references degrade to
/// `available: false` with `"Unavailable"` instead of being silently dropped.
pub fn resolve_button(
    action_raw: &str,
    icon: Option<&str>,
    label: Option<&str>,
    tooltip: Option<&str>,
    live: &ToolbarLiveState,
    keymap: &Keymap,
) -> ResolvedButton {
    let custom_label = label.map(|l| display_text(l, 40)).filter(|l| !l.is_empty());
    let custom_tip = tooltip
        .map(|t| display_text(t, 120))
        .filter(|t| !t.is_empty());

    let parsed = actions::parse(action_raw).ok();
    let Some(act) = parsed else {
        let shown_label = custom_label.unwrap_or_else(|| "Unavailable".into());
        let tip = custom_tip
            .unwrap_or_else(|| format!("Unavailable action ({})", display_text(action_raw, 48)));
        return ResolvedButton {
            action: None,
            available: false,
            icon_id: valid_icon_id(icon).unwrap_or("terminal"),
            label: shown_label,
            tooltip: tip,
        };
    };

    let missing_target = match &act {
        Action::OpenBookmark { id } => !live.known_bookmarks.contains(id),
        Action::RunQuickCommand { id } => !live.known_quick_commands.contains(id),
        _ => false,
    };

    let default_title = display_text(&act.title(), 40);
    let shown_label = custom_label
        .clone()
        .unwrap_or_else(|| default_title.clone());
    let icon_id = valid_icon_id(icon).unwrap_or_else(|| icons::default_icon_for_action(&act));

    if missing_target {
        return ResolvedButton {
            action: Some(act),
            available: false,
            icon_id,
            label: shown_label,
            tooltip: "Unavailable: this saved item no longer exists".into(),
        };
    }

    let tip_base = custom_tip
        .or(custom_label)
        .unwrap_or_else(|| display_text(&act.title(), 80));
    let tip = actions::action_tip(keymap, &tip_base, &act);

    ResolvedButton {
        action: Some(act),
        available: true,
        icon_id,
        label: shown_label,
        tooltip: tip,
    }
}

fn valid_icon_id(id: Option<&str>) -> Option<&'static str> {
    let id = id?;
    icons::ICON_CHOICES
        .iter()
        .find(|(k, _, _)| *k == id)
        .map(|(k, _, _)| *k)
}

/// Build `MenuItem`s and `(menu_item_id -> Action)` pairs for a dropdown `ToolbarItemKind::Menu`.
pub fn build_dropdown_menu(
    children: &[ToolbarItem],
    live: &ToolbarLiveState,
    keymap: &Keymap,
) -> (Vec<MenuItem>, Vec<(String, Action)>) {
    let mut items = Vec::new();
    let mut actions = Vec::new();
    let mut pending_sep = false;

    for child in children {
        match &child.kind {
            ToolbarItemKind::Separator => {
                if !items.is_empty() {
                    pending_sep = true;
                }
            }
            ToolbarItemKind::Button {
                action,
                icon,
                label,
                tooltip,
            } => {
                let res = resolve_button(
                    action,
                    icon.as_deref(),
                    label.as_deref(),
                    tooltip.as_deref(),
                    live,
                    keymap,
                );
                let text = if res.available {
                    res.label.clone()
                } else {
                    format!("{} (Unavailable)", res.label)
                };
                let mut mi = MenuItem::new(child.id.clone(), text).enabled(res.available);
                if let Some(act) = &res.action
                    && let Some(sc) = keymap.label(act)
                {
                    mi = mi.shortcut(sc);
                }
                if pending_sep {
                    mi = mi.separator();
                    pending_sep = false;
                }
                items.push(mi);
                if res.available
                    && let Some(act) = res.action
                {
                    actions.push((child.id.clone(), act));
                }
            }
            _ => {}
        }
    }
    if items.is_empty() {
        items.push(MenuItem::new("empty", "No menu items").disabled());
    }
    (items, actions)
}

/// What is being dragged onto or along the toolbar in Customize Mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolbarDragSource {
    Catalog(ToolbarItem),
    BarItem(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolbarDrag {
    pub source: ToolbarDragSource,
    pub label: String,
}

/// Ghost floating beside the pointer during a toolbar drag; also handles Escape to cancel.
pub struct ToolbarGhost {
    pub label: String,
    pub palette: Palette,
    pub _esc: Subscription,
}

impl Render for ToolbarGhost {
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
            .child(self.label.clone())
    }
}

pub fn make_drag_ghost(label: String, p: Palette, cx: &mut App) -> gpui::Entity<ToolbarGhost> {
    cx.new(|cx| ToolbarGhost {
        label,
        palette: p,
        _esc: cx.intercept_keystrokes(|ev, window, cx| {
            if ev.keystroke.key == "escape" && cx.has_active_drag() {
                cx.stop_active_drag(window);
                cx.stop_propagation();
            }
        }),
    })
}

pub type IdFn = Rc<dyn Fn(String, &mut Window, &mut App)>;
pub type HoverSlotFn = Rc<dyn Fn(Option<usize>, &mut Window, &mut App)>;
pub type DropSlotFn = Rc<dyn Fn(ToolbarDrag, usize, &mut Window, &mut App)>;
pub type ActionFn = Rc<dyn Fn(String, Action, &mut Window, &mut App)>;
pub type WidgetClickFn = Rc<dyn Fn(ToolbarWidgetKind, &mut Window, &mut App)>;
pub type PointIdFn = Rc<dyn Fn(String, Point<Pixels>, &mut Window, &mut App)>;
pub type PointFn = Rc<dyn Fn(Point<Pixels>, &mut Window, &mut App)>;

#[derive(Clone)]
pub struct ToolbarEditHooks {
    pub selected_id: Option<String>,
    pub drag_slot: Option<usize>,
    pub on_select: IdFn,
    pub on_remove: IdFn,
    pub on_drag_hover: HoverSlotFn,
    pub on_drop_slot: DropSlotFn,
}

#[derive(Clone)]
pub struct ToolbarHooks {
    pub on_action: ActionFn,
    pub on_widget_click: WidgetClickFn,
    pub on_open_menu: PointIdFn,
    pub on_context_menu: PointFn,
    pub edit: Option<ToolbarEditHooks>,
}

fn slot_in_item(index: usize, x: f32, left: f32, width: f32) -> usize {
    if x < left + width / 2.0 {
        index
    } else {
        index + 1
    }
}

fn indicator_line(id: &'static str, p: &Palette, left: bool) -> Stateful<Div> {
    let l = div()
        .id(id)
        .debug_selector(move || id.to_string())
        .absolute()
        .top(px(2.0))
        .bottom(px(2.0))
        .w(px(2.0))
        .bg(hsla(p.accent));
    if left { l.left_0() } else { l.right_0() }
}

/// Summary label for an item inside the customize editor and drag ghosts.
pub fn item_display_label(item: &ToolbarItem) -> String {
    match &item.kind {
        ToolbarItemKind::Button { action, label, .. } => {
            if let Some(l) = label.as_deref().map(|s| display_text(s, 36))
                && !l.is_empty()
            {
                return l;
            }
            match actions::parse(action) {
                Ok(a) => display_text(&a.title(), 36),
                Err(_) => "Unavailable".into(),
            }
        }
        ToolbarItemKind::Menu { label, .. } => {
            let l = display_text(label, 36);
            if l.is_empty() { "Menu".into() } else { l }
        }
        ToolbarItemKind::Widget(w) => match w {
            ToolbarWidgetKind::BroadcastIndicator => "Broadcast status".into(),
            ToolbarWidgetKind::SessionStatus => "Session status".into(),
            ToolbarWidgetKind::LoggingToggle => "Logging toggle".into(),
        },
        ToolbarItemKind::Separator => "Separator".into(),
        ToolbarItemKind::Spacer => "Flexible spacer".into(),
    }
}

/// Container sizing and wrap mode for [`render_toolbar`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToolbarBarLayout {
    pub wrap: bool,
    pub clip_overflow: bool,
    pub fixed_height: Option<f32>,
    pub min_height: f32,
    pub pad_y: f32,
}

/// Compute the container layout mode for the global toolbar strip.
/// Normal mode stays a crisp single-row strip (`TOOLBAR_HEIGHT` with overflow clipping);
/// customize mode wraps onto additional rows so `×` badges, spacer labels, and the trailing
/// drop zone remain reachable without horizontal clipping.
pub fn toolbar_bar_layout(is_edit: bool) -> ToolbarBarLayout {
    if is_edit {
        ToolbarBarLayout {
            wrap: true,
            clip_overflow: false,
            fixed_height: None,
            min_height: TOOLBAR_HEIGHT,
            pad_y: 2.0,
        }
    } else {
        ToolbarBarLayout {
            wrap: false,
            clip_overflow: true,
            fixed_height: Some(TOOLBAR_HEIGHT),
            min_height: TOOLBAR_HEIGHT,
            pad_y: 0.0,
        }
    }
}

/// Render the global toolbar strip at default scale (`1.0`).
pub fn render_toolbar(
    cfg: &ToolbarConfig,
    live: &ToolbarLiveState,
    keymap: &Keymap,
    p: &Palette,
    hooks: &ToolbarHooks,
) -> Stateful<Div> {
    render_toolbar_scaled(cfg, live, keymap, p, hooks, 1.0)
}

/// Render the global toolbar strip scaled by `chrome_scale` (identity at `1.0`).
pub fn render_toolbar_scaled(
    cfg: &ToolbarConfig,
    live: &ToolbarLiveState,
    keymap: &Keymap,
    p: &Palette,
    hooks: &ToolbarHooks,
    chrome_scale: f32,
) -> Stateful<Div> {
    let len = cfg.items.len();
    let is_edit = hooks.edit.is_some();
    let layout = toolbar_bar_layout(is_edit);
    let bar_h = scaled_px(
        layout.fixed_height.unwrap_or(layout.min_height),
        chrome_scale,
    );
    let min_h = scaled_px(layout.min_height, chrome_scale);
    let mut row = div()
        .id("global-toolbar")
        .debug_selector(|| "global-toolbar".to_string())
        .w_full()
        .flex_none()
        .px_2()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .bg(p.chrome(p.panel))
        .border_b_1()
        .border_color(hsla(if is_edit { p.accent } else { p.border }));

    if layout.wrap {
        row = row.min_h(px(min_h)).py(px(layout.pad_y)).flex_wrap();
    } else {
        row = row.h(px(bar_h));
    }
    if layout.clip_overflow {
        row = row.overflow_hidden();
    }

    if let Some(edit) = &hooks.edit {
        // Fallback drop target on the bar itself so dropping on empty space at the right of a
        // wrapped row (even when a Spacer on an earlier row kept `toolbar-drop-tail` compact)
        // still lands at slot `len`. Children call `stop_propagation` on drop and overwrite
        // `on_drag_hover` during Capture phase when hovered.
        let bar_hover = edit.on_drag_hover.clone();
        let bar_drop = edit.on_drop_slot.clone();
        row = row
            .on_drag_move::<ToolbarDrag>(move |ev: &DragMoveEvent<ToolbarDrag>, window, cx| {
                if ev.bounds.contains(&ev.event.position) {
                    bar_hover(Some(len), window, cx);
                }
            })
            .on_drop::<ToolbarDrag>(move |d, window, cx| {
                bar_drop(d.clone(), len, window, cx);
                cx.stop_propagation();
            });
    } else {
        let on_ctx = hooks.on_context_menu.clone();
        row = row.on_mouse_down(MouseButton::Right, move |ev, window, cx| {
            on_ctx(ev.position, window, cx);
            cx.stop_propagation();
        });
    }

    let mut has_spacer = false;
    for (index, item) in cfg.items.iter().enumerate() {
        if matches!(item.kind, ToolbarItemKind::Spacer) {
            has_spacer = true;
        }
        let el = render_item(index, len, item, cfg.label_mode, live, keymap, p, hooks);
        row = row.child(el);
    }

    if let Some(edit) = &hooks.edit {
        // Trailing drop zone so users can drop at the end of the bar (after the last item).
        let hover = edit.on_drag_hover.clone();
        let drop_slot = edit.on_drop_slot.clone();
        let mut tail = div()
            .id("toolbar-drop-tail")
            .debug_selector(|| "toolbar-drop-tail".to_string())
            .relative()
            .h(srem(TOOLBAR_HEIGHT - 6.0))
            .min_w(px(28.0))
            .when(!has_spacer, |d| d.flex_1())
            .flex()
            .items_center()
            .px_2()
            .on_drag_move::<ToolbarDrag>(move |ev: &DragMoveEvent<ToolbarDrag>, window, cx| {
                if ev.bounds.contains(&ev.event.position) {
                    hover(Some(len), window, cx);
                }
            })
            .on_drop::<ToolbarDrag>(move |d, window, cx| {
                drop_slot(d.clone(), len, window, cx);
                cx.stop_propagation();
            });
        if len == 0 {
            tail = tail.child(
                div()
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("Drag actions here or click Add"),
            );
            if edit.drag_slot == Some(0) {
                tail = tail.child(indicator_line("tb-drop-indicator-tail", p, true));
            }
        }
        row = row.child(tail);
    }

    row
}

trait DivWhen {
    fn when(self, cond: bool, f: impl FnOnce(Self) -> Self) -> Self
    where
        Self: Sized;
}

impl DivWhen for Stateful<Div> {
    fn when(self, cond: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if cond { f(self) } else { self }
    }
}

/// Minimum width for a `ToolbarItemKind::Spacer`: wide enough in Customize Mode for its
/// `"Spacer"` label not to clip against its border, compact in normal mode.
pub(crate) fn spacer_min_width(is_edit: bool) -> f32 {
    if is_edit { 48.0 } else { 16.0 }
}

#[allow(clippy::too_many_arguments)]
fn render_item(
    index: usize,
    len: usize,
    item: &ToolbarItem,
    label_mode: ToolbarLabelMode,
    live: &ToolbarLiveState,
    keymap: &Keymap,
    p: &Palette,
    hooks: &ToolbarHooks,
) -> Stateful<Div> {
    let id = item.id.clone();
    let is_edit = hooks.edit.is_some();
    let is_selected = hooks
        .edit
        .as_ref()
        .is_some_and(|e| e.selected_id.as_deref() == Some(id.as_str()));

    let mut box_el = match &item.kind {
        ToolbarItemKind::Separator => {
            let mut sep = div()
                .id(("tb-sep", index))
                .relative()
                .h(srem(22.0))
                .flex()
                .items_center()
                .justify_center();
            if is_edit {
                sep = sep
                    .px_2()
                    .rounded(px(R_CONTROL))
                    .bg(hsla_a(p.input_bg, 0.5));
            } else {
                sep = sep.px_1();
            }
            sep.child(div().w(px(1.0)).h(px(16.0)).bg(hsla(p.border)))
        }
        ToolbarItemKind::Spacer => {
            let mut sp = div()
                .id(("tb-spacer", index))
                .relative()
                .flex_1()
                .min_w(px(spacer_min_width(is_edit)))
                .h(srem(24.0))
                .flex()
                .items_center()
                .justify_center();
            if is_edit {
                sp = sp
                    .px_1()
                    .overflow_hidden()
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(if is_selected { p.accent } else { p.border }))
                    .bg(hsla_a(p.input_bg, 0.35))
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("Spacer");
            }
            sp
        }
        ToolbarItemKind::Button {
            action,
            icon,
            label,
            tooltip,
        } => {
            let res = resolve_button(
                action,
                icon.as_deref(),
                label.as_deref(),
                tooltip.as_deref(),
                live,
                keymap,
            );
            let segs: &'static [Seg] = icons::icon_by_id(res.icon_id).unwrap_or(icons::TERMINAL);
            let fg = if res.available { p.text } else { p.text_dim };
            let mut btn = div()
                .id(("tb-btn", index))
                .relative()
                .h(srem(26.0))
                .px_2()
                .rounded(px(R_CONTROL))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_size(srem(T_SMALL))
                .text_color(hsla(fg));

            if is_edit {
                btn = btn.bg(hsla(p.input_bg)).cursor_pointer();
            } else if res.available {
                btn = btn.cursor_pointer().hover(|s| s.bg(hsla(p.hover)));
            }

            let show_icon = matches!(
                label_mode,
                ToolbarLabelMode::Icons | ToolbarLabelMode::IconsAndLabels
            );
            let show_label = matches!(
                label_mode,
                ToolbarLabelMode::IconsAndLabels | ToolbarLabelMode::Labels
            );
            if show_icon {
                btn = btn.child(icons::icon(segs, hsla(fg)));
            }
            if show_label {
                let text = if res.available {
                    res.label.clone()
                } else {
                    format!("{} \u{00b7} Unavailable", res.label)
                };
                btn = btn.child(div().max_w(px(140.0)).truncate().child(text));
            }
            if !is_edit {
                btn = btn.tooltip(chrome_tooltip(res.tooltip.clone(), *p));
                if res.available
                    && let Some(act) = res.action
                {
                    let on_act = hooks.on_action.clone();
                    let item_id = id.clone();
                    btn = btn
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, window, cx| {
                            on_act(item_id.clone(), act.clone(), window, cx)
                        });
                }
            }
            btn
        }
        ToolbarItemKind::Menu { icon, label, items } => {
            let safe_label = {
                let l = display_text(label, 36);
                if l.is_empty() { "Menu".into() } else { l }
            };
            let segs: &'static [Seg] = icon
                .as_deref()
                .and_then(icons::icon_by_id)
                .unwrap_or(icons::MORE);
            let mut btn = div()
                .id(("tb-menu", index))
                .relative()
                .h(srem(26.0))
                .px_2()
                .rounded(px(R_CONTROL))
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .text_size(srem(T_SMALL))
                .text_color(hsla(p.text));
            if is_edit {
                btn = btn.bg(hsla(p.input_bg)).cursor_pointer();
            } else {
                btn = btn.cursor_pointer().hover(|s| s.bg(hsla(p.hover)));
            }
            let show_icon = matches!(
                label_mode,
                ToolbarLabelMode::Icons | ToolbarLabelMode::IconsAndLabels
            );
            let show_label = matches!(
                label_mode,
                ToolbarLabelMode::IconsAndLabels | ToolbarLabelMode::Labels
            );
            if show_icon {
                btn = btn.child(icons::icon(segs, hsla(p.text)));
            }
            if show_label {
                btn = btn.child(div().max_w(px(140.0)).truncate().child(safe_label.clone()));
            }
            btn = btn.child(icons::icon(icons::CHEVRON_DOWN, hsla(p.text_dim)));
            if !is_edit {
                let tip = format!("{safe_label} ({} items)", items.len());
                btn = btn.tooltip(chrome_tooltip(tip, *p));
                let on_menu = hooks.on_open_menu.clone();
                let menu_id = id.clone();
                btn = btn.on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                    on_menu(menu_id.clone(), ev.position, window, cx);
                    cx.stop_propagation();
                });
            }
            btn
        }
        ToolbarItemKind::Widget(kind) => render_widget(*kind, index, live, p, hooks),
    };

    if let Some(edit) = &hooks.edit {
        box_el = box_el.debug_selector(move || format!("tb-item-{index}"));
        box_el = attach_edit_behaviors(box_el, index, len, item, is_selected, p, edit);
    }

    box_el
}

/// Presentation metadata (`(label, tooltip, clickable)`) for the built-in `LoggingToggle` widget.
pub fn logging_toggle_presentation(live: &ToolbarLiveState) -> (&'static str, String, bool) {
    match &live.log_status {
        ToolbarLogState::Logging => (
            "LOG",
            "Session logging active — click to stop logging".to_string(),
            true,
        ),
        ToolbarLogState::Failed(why) => (
            "Log failed",
            format!(
                "Session logging failed ({}) — click to clear and retry",
                display_text(why, 80)
            ),
            true,
        ),
        ToolbarLogState::Off if live.has_active_terminal && live.log_stopped => {
            ("Log off", LOG_STOPPED_HINT.to_string(), true)
        }
        ToolbarLogState::Off if live.has_active_terminal => (
            "Log",
            "Start session logging for the active pane".to_string(),
            true,
        ),
        ToolbarLogState::Off => (
            "Log",
            "Logging unavailable (no active terminal pane)".to_string(),
            false,
        ),
    }
}

/// The text of the broadcast chip: the number of panes that receive typing, as the broadcast bar
/// counts them (`broadcast::Summary::receiving`), shown as it is: 0 when the active pane is not
/// in the broadcast.
pub fn broadcast_chip_text(scope: BroadcastScope, panes: usize) -> String {
    let word = match scope {
        BroadcastScope::All => "All",
        BroadcastScope::Tab => "Tab",
    };
    format!("Broadcast: {word} ({panes})")
}

fn render_widget(
    kind: ToolbarWidgetKind,
    index: usize,
    live: &ToolbarLiveState,
    p: &Palette,
    hooks: &ToolbarHooks,
) -> Stateful<Div> {
    let is_edit = hooks.edit.is_some();
    match kind {
        ToolbarWidgetKind::BroadcastIndicator => {
            let active = live.broadcast_scope;
            let (dot_color, text, tip) = match active {
                Some(BroadcastScope::All) => (
                    p.warn,
                    broadcast_chip_text(BroadcastScope::All, live.broadcast_panes),
                    "Broadcasting typing to every tab — click to stop".to_string(),
                ),
                Some(BroadcastScope::Tab) => (
                    p.warn,
                    broadcast_chip_text(BroadcastScope::Tab, live.broadcast_panes),
                    "Broadcasting typing to panes in this tab — click to stop".to_string(),
                ),
                None => (
                    p.text_dim,
                    "Broadcast".to_string(),
                    "Broadcast typing is off — click to start in this tab".to_string(),
                ),
            };
            let mut chip = div()
                .id(("tb-w-cast", index))
                .relative()
                .h(srem(24.0))
                .px_2()
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(if active.is_some() { p.warn } else { p.border }))
                .bg(hsla(if active.is_some() {
                    p.raised
                } else {
                    p.input_bg
                }))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_size(srem(T_CAPTION))
                .text_color(hsla(if active.is_some() { p.text } else { p.text_dim }))
                .child(
                    div()
                        .w(px(7.0))
                        .h(px(7.0))
                        .rounded_full()
                        .bg(hsla(dot_color)),
                )
                .child(text);
            if !is_edit {
                let on_widget = hooks.on_widget_click.clone();
                chip = chip
                    .cursor_pointer()
                    .tooltip(chrome_tooltip(tip, *p))
                    .hover(|s| s.bg(hsla(p.hover)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, cx| {
                        on_widget(ToolbarWidgetKind::BroadcastIndicator, window, cx)
                    });
            }
            chip
        }
        ToolbarWidgetKind::SessionStatus => {
            let dot = if live.session_connected {
                p.ok
            } else {
                p.text_dim
            };
            let label = live
                .session_label
                .as_deref()
                .map(|s| display_text(s, 28))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "No session".into());
            let tip = if live.session_connected {
                format!("Active session: {label} (connected)")
            } else {
                format!("Active session: {label}")
            };
            let mut chip = div()
                .id(("tb-w-sess", index))
                .relative()
                .h(srem(24.0))
                .px_2()
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.border))
                .bg(hsla(p.input_bg))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_size(srem(T_CAPTION))
                .text_color(hsla(if live.session_connected {
                    p.text
                } else {
                    p.text_dim
                }))
                .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(hsla(dot)))
                .child(div().max_w(px(120.0)).truncate().child(label));
            if !is_edit {
                chip = chip.tooltip(chrome_tooltip(tip, *p));
            }
            chip
        }
        ToolbarWidgetKind::LoggingToggle => {
            let recording = matches!(live.log_status, ToolbarLogState::Logging);
            let failed = matches!(live.log_status, ToolbarLogState::Failed(_));
            let active_or_failed = recording || failed;
            let (text, tip, enabled) = logging_toggle_presentation(live);
            let dot = if active_or_failed {
                p.danger
            } else {
                p.text_dim
            };
            let mut chip = div()
                .id(("tb-w-log", index))
                .relative()
                .h(srem(24.0))
                .px_2()
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(if active_or_failed { p.danger } else { p.border }))
                .bg(hsla(if active_or_failed {
                    p.raised
                } else {
                    p.input_bg
                }))
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_size(srem(T_CAPTION))
                .text_color(hsla(if active_or_failed { p.text } else { p.text_dim }))
                .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(hsla(dot)))
                .child(text);
            if !is_edit {
                chip = chip.tooltip(chrome_tooltip(tip, *p));
                if enabled {
                    let on_widget = hooks.on_widget_click.clone();
                    chip = chip
                        .cursor_pointer()
                        .hover(|s| s.bg(hsla(p.hover)))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, window, cx| {
                            on_widget(ToolbarWidgetKind::LoggingToggle, window, cx)
                        });
                }
            }
            chip
        }
    }
}

fn attach_edit_behaviors(
    mut el: Stateful<Div>,
    index: usize,
    len: usize,
    item: &ToolbarItem,
    is_selected: bool,
    p: &Palette,
    edit: &ToolbarEditHooks,
) -> Stateful<Div> {
    let id = item.id.clone();
    let label = item_display_label(item);
    let drag = ToolbarDrag {
        source: ToolbarDragSource::BarItem(id.clone()),
        label: label.clone(),
    };

    if is_selected {
        el = el
            .border_1()
            .border_color(hsla(p.accent))
            .bg(hsla(p.selected));
    } else if !matches!(item.kind, ToolbarItemKind::Spacer) {
        el = el.border_1().border_color(hsla(p.border));
    }

    let select_fn = edit.on_select.clone();
    let select_id = id.clone();
    let hover = edit.on_drag_hover.clone();
    let hover_start = edit.on_drag_hover.clone();
    let dropped = edit.on_drop_slot.clone();
    let remove_fn = edit.on_remove.clone();
    let remove_id = id.clone();
    let pal = *p;

    // Small inline remove `×` badge in edit mode (in addition to keyboard Remove button).
    if !matches!(item.kind, ToolbarItemKind::Spacer) {
        el = el.child(
            div()
                .id(("tb-edit-rm", index))
                .ml_1()
                .px_1()
                .rounded(px(R_CONTROL))
                .text_size(px(10.0))
                .text_color(hsla(p.text_dim))
                .hover(|s| s.text_color(hsla(p.danger)).bg(hsla(p.hover)))
                .cursor_pointer()
                .child("\u{00d7}")
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| remove_fn(remove_id.clone(), window, cx)),
        );
    }

    el = el
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            select_fn(select_id.clone(), window, cx);
            cx.stop_propagation();
        })
        .on_drag(drag, move |d, _at, window, cx| {
            hover_start(None, window, cx);
            make_drag_ghost(d.label.clone(), pal, cx)
        })
        .on_drag_move::<ToolbarDrag>(move |ev: &DragMoveEvent<ToolbarDrag>, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                let slot = slot_in_item(
                    index,
                    f32::from(ev.event.position.x),
                    f32::from(ev.bounds.left()),
                    f32::from(ev.bounds.size.width),
                );
                hover(Some(slot), window, cx);
            }
        })
        .on_drop::<ToolbarDrag>(move |d, window, cx| {
            dropped(d.clone(), index, window, cx);
            cx.stop_propagation();
        });

    if edit.drag_slot == Some(index) {
        el = el.child(indicator_line("tb-drop-indicator-item", p, true));
    } else if edit.drag_slot == Some(index + 1) && index + 1 == len {
        el = el.child(indicator_line("tb-drop-indicator-item", p, false));
    }

    el
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::toolbar::ToolbarItem;
    use std::collections::BTreeMap;

    #[test]
    fn the_broadcast_chip_shows_the_real_count_not_at_least_one() {
        assert_eq!(
            broadcast_chip_text(BroadcastScope::Tab, 0),
            "Broadcast: Tab (0)"
        );
        assert_eq!(
            broadcast_chip_text(BroadcastScope::All, 3),
            "Broadcast: All (3)"
        );
    }

    #[test]
    fn resolve_button_keeps_unknown_and_missing_targets_disabled() {
        let km = Keymap::from_overrides(&BTreeMap::new());
        let live = ToolbarLiveState {
            known_bookmarks: HashSet::from(["bm-ok".into()]),
            known_quick_commands: HashSet::from(["qc-ok".into()]),
            ..Default::default()
        };

        let unknown = resolve_button("future_action:foo=1", None, None, None, &live, &km);
        assert!(!unknown.available);
        assert!(unknown.action.is_none());
        assert_eq!(unknown.label, "Unavailable");

        let gone_bm = resolve_button(
            "open_bookmark:id=deleted",
            None,
            Some("Prod"),
            None,
            &live,
            &km,
        );
        assert!(!gone_bm.available);
        assert_eq!(gone_bm.label, "Prod");
        assert!(gone_bm.tooltip.contains("Unavailable"));

        let ok_bm = resolve_button(
            "open_bookmark:id=bm-ok",
            None,
            Some("Prod"),
            None,
            &live,
            &km,
        );
        assert!(ok_bm.available);
        assert_eq!(ok_bm.icon_id, "bookmark");

        let ok_new_tab = resolve_button("new_tab", None, None, None, &live, &km);
        assert!(ok_new_tab.available);
        let expected_key = km.label(&Action::NewTab).expect("default NewTab key");
        assert!(
            ok_new_tab.tooltip.contains(&expected_key),
            "expected {} in {}",
            expected_key,
            ok_new_tab.tooltip
        );
    }

    #[test]
    fn build_dropdown_menu_handles_items_separators_and_unavailable_children() {
        let km = Keymap::from_overrides(&BTreeMap::new());
        let live = ToolbarLiveState::default();
        let children = vec![
            ToolbarItem {
                id: "c1".into(),
                kind: ToolbarItemKind::Button {
                    action: "new_tab".into(),
                    icon: None,
                    label: Some("New Tab".into()),
                    tooltip: None,
                },
            },
            ToolbarItem {
                id: "sep".into(),
                kind: ToolbarItemKind::Separator,
            },
            ToolbarItem {
                id: "c2".into(),
                kind: ToolbarItemKind::Button {
                    action: "unknown_future".into(),
                    icon: None,
                    label: Some("Future".into()),
                    tooltip: None,
                },
            },
        ];
        let (items, actions) = build_dropdown_menu(&children, &live, &km);
        assert_eq!(items.len(), 2);
        assert!(items[0].enabled);
        assert!(items[1].separator_before);
        assert!(!items[1].enabled);
        assert!(items[1].label.contains("Unavailable"));
        assert_eq!(actions, vec![("c1".into(), Action::NewTab)]);
    }

    #[test]
    fn resolve_button_sanitizes_untrusted_labels_and_tooltips() {
        let km = Keymap::from_overrides(&BTreeMap::new());
        let live = ToolbarLiveState::default();
        let r = resolve_button(
            "new_tab",
            None,
            Some("Line1\n\u{202E}Evil"),
            Some("Tip\r\nMore"),
            &live,
            &km,
        );
        assert!(!r.label.contains('\n'));
        assert!(!r.label.contains('\u{202E}'));
        assert!(!r.tooltip.contains('\n'));
        assert!(!r.tooltip.contains('\r'));
    }

    #[test]
    fn logging_toggle_presentation_distinguishes_off_logging_and_failed() {
        let off = ToolbarLiveState {
            log_status: ToolbarLogState::Off,
            has_active_terminal: true,
            ..Default::default()
        };
        let (lbl, tip, clickable) = logging_toggle_presentation(&off);
        assert_eq!(lbl, "Log");
        assert!(clickable);
        assert!(tip.contains("Start session logging"));

        let active = ToolbarLiveState {
            log_status: ToolbarLogState::Logging,
            has_active_terminal: true,
            ..Default::default()
        };
        let (lbl, tip, clickable) = logging_toggle_presentation(&active);
        assert_eq!(lbl, "LOG");
        assert!(clickable);
        assert!(tip.contains("stop"));

        let failed = ToolbarLiveState {
            log_status: ToolbarLogState::Failed("disk full".into()),
            has_active_terminal: true,
            ..Default::default()
        };
        let (lbl, tip, clickable) = logging_toggle_presentation(&failed);
        assert_eq!(lbl, "Log failed");
        assert!(clickable);
        assert!(tip.contains("disk full"));
        assert!(tip.contains("clear and retry"));

        // Stopped for this tab while logging would otherwise run: the widget says so, and a click starts it.
        let stopped = ToolbarLiveState {
            log_status: ToolbarLogState::Off,
            log_stopped: true,
            has_active_terminal: true,
            ..Default::default()
        };
        let (lbl, tip, clickable) = logging_toggle_presentation(&stopped);
        assert_eq!(lbl, "Log off");
        assert!(clickable);
        assert!(tip.contains("stopped") && tip.contains("start logging"));
        // Recording wins over a stale stopped flag.
        let both = ToolbarLiveState {
            log_status: ToolbarLogState::Logging,
            log_stopped: true,
            has_active_terminal: true,
            ..Default::default()
        };
        assert_eq!(logging_toggle_presentation(&both).0, "LOG");
    }

    #[test]
    fn toolbar_bar_layout_wraps_only_in_edit_mode() {
        let normal = toolbar_bar_layout(false);
        assert!(!normal.wrap);
        assert!(normal.clip_overflow);
        assert_eq!(normal.fixed_height, Some(TOOLBAR_HEIGHT));
        assert_eq!(normal.min_height, TOOLBAR_HEIGHT);
        assert_eq!(normal.pad_y, 0.0);

        let edit = toolbar_bar_layout(true);
        assert!(edit.wrap);
        assert!(!edit.clip_overflow);
        assert_eq!(edit.fixed_height, None);
        assert_eq!(edit.min_height, TOOLBAR_HEIGHT);
        assert!(edit.pad_y > 0.0);
    }

    #[test]
    fn spacer_min_width_keeps_edit_label_readable() {
        assert_eq!(spacer_min_width(false), 16.0);
        assert_eq!(spacer_min_width(true), 48.0);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn toolbar_renders_at_expected_height_with_live_widgets_and_edit_mode(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{VisualTestContext, size};
        struct Host {
            cfg: ToolbarConfig,
            live: ToolbarLiveState,
            edit: bool,
            drag_slot: Option<usize>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
                let km = Keymap::from_overrides(&BTreeMap::new());
                let hooks = ToolbarHooks {
                    on_action: Rc::new(|_, _, _, _| {}),
                    on_widget_click: Rc::new(|_, _, _| {}),
                    on_open_menu: Rc::new(|_, _, _, _| {}),
                    on_context_menu: Rc::new(|_, _, _| {}),
                    edit: self.edit.then(|| ToolbarEditHooks {
                        selected_id: self.cfg.items.first().map(|i| i.id.clone()),
                        drag_slot: self.drag_slot,
                        on_select: Rc::new(|_, _, _| {}),
                        on_remove: Rc::new(|_, _, _| {}),
                        on_drag_hover: Rc::new(|_, _, _| {}),
                        on_drop_slot: Rc::new(|_, _, _, _| {}),
                    }),
                };
                div()
                    .size_full()
                    .child(render_toolbar(&self.cfg, &self.live, &km, &p, &hooks))
            }
        }

        let cfg = ToolbarConfig {
            position: nekoterm_store::toolbar::ToolbarPosition::Top,
            ..Default::default()
        };
        let live = ToolbarLiveState {
            broadcast_scope: Some(BroadcastScope::Tab),
            broadcast_panes: 3,
            session_label: Some("SSH".into()),
            session_connected: true,
            log_status: ToolbarLogState::Logging,
            has_active_terminal: true,
            ..Default::default()
        };

        let (view, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| Host {
            cfg: cfg.clone(),
            live: live.clone(),
            edit: false,
            drag_slot: Some(1),
        });
        vcx.simulate_resize(size(px(960.0), px(200.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        let normal_bar = vcx
            .debug_bounds("global-toolbar")
            .expect("normal global-toolbar bounds");
        assert_eq!(normal_bar.size.height, px(TOOLBAR_HEIGHT));

        // Now switch to edit mode with drag_slot == len (> 0): only the item indicator renders,
        // NOT a duplicate tail indicator.
        let len = cfg.items.len();
        view.update(vcx, |h, cx| {
            h.edit = true;
            h.drag_slot = Some(len);
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        let ind = vcx
            .debug_bounds("tb-drop-indicator-item")
            .expect("drop indicator item bounds");
        let bar = vcx
            .debug_bounds("global-toolbar")
            .expect("global-toolbar bounds");
        let tail = vcx
            .debug_bounds("toolbar-drop-tail")
            .expect("toolbar-drop-tail bounds");
        assert!(
            ind.right() <= bar.right(),
            "indicator clipped past toolbar right edge: ind={ind:?}, bar={bar:?}"
        );
        assert!(
            tail.right() <= bar.right(),
            "trailing drop zone clipped past toolbar right edge: tail={tail:?}, bar={bar:?}"
        );
        assert!(vcx.debug_bounds("tb-drop-indicator-tail").is_none());

        // Narrow edit mode wraps onto additional rows without horizontal clipping.
        vcx.simulate_resize(size(px(640.0), px(200.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        let narrow_bar = vcx
            .debug_bounds("global-toolbar")
            .expect("narrow global-toolbar bounds");
        let narrow_tail = vcx
            .debug_bounds("toolbar-drop-tail")
            .expect("narrow toolbar-drop-tail bounds");
        assert!(
            narrow_bar.size.height > px(TOOLBAR_HEIGHT),
            "expected wrapped toolbar height > {TOOLBAR_HEIGHT}, got {:?}",
            narrow_bar.size.height
        );
        assert!(
            narrow_tail.right() <= narrow_bar.right(),
            "narrow trailing drop zone clipped: tail={narrow_tail:?}, bar={narrow_bar:?}"
        );
        if let Some(spacer_ix) = cfg
            .items
            .iter()
            .position(|i| matches!(i.kind, ToolbarItemKind::Spacer))
        {
            let name: &'static str = Box::leak(format!("tb-item-{spacer_ix}").into_boxed_str());
            let sp_bounds = vcx.debug_bounds(name).expect("spacer item bounds");
            assert!(
                sp_bounds.size.width >= px(48.0),
                "spacer pill clipped in edit mode: {sp_bounds:?}"
            );
        }

        // In a fresh empty toolbar window with drag_slot == Some(0), only the tail indicator renders.
        let empty_cfg = ToolbarConfig {
            position: nekoterm_store::toolbar::ToolbarPosition::Top,
            items: Vec::new(),
            ..Default::default()
        };
        let (_empty_view, vcx2): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| Host {
            cfg: empty_cfg,
            live,
            edit: true,
            drag_slot: Some(0),
        });
        vcx2.simulate_resize(size(px(960.0), px(200.0)));
        vcx2.run_until_parked();
        vcx2.update(|w, _| w.refresh());
        vcx2.run_until_parked();
        assert!(vcx2.debug_bounds("tb-drop-indicator-tail").is_some());
        assert!(vcx2.debug_bounds("tb-drop-indicator-item").is_none());
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn wrapped_edit_toolbar_accepts_trailing_and_item_drops(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, VisualTestContext, point, size};
        use std::cell::{Cell, RefCell};

        struct DragHost {
            cfg: ToolbarConfig,
            live: ToolbarLiveState,
            hover: Rc<Cell<Option<usize>>>,
            drops: Rc<RefCell<Vec<(String, usize)>>>,
        }

        impl Render for DragHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
                let km = Keymap::from_overrides(&BTreeMap::new());
                let hover = self.hover.clone();
                let drops = self.drops.clone();
                let this = cx.entity();
                let this_drop = cx.entity();
                let hooks = ToolbarHooks {
                    on_action: Rc::new(|_, _, _, _| {}),
                    on_widget_click: Rc::new(|_, _, _| {}),
                    on_open_menu: Rc::new(|_, _, _, _| {}),
                    on_context_menu: Rc::new(|_, _, _| {}),
                    edit: Some(ToolbarEditHooks {
                        selected_id: None,
                        drag_slot: self.hover.get(),
                        on_select: Rc::new(|_, _, _| {}),
                        on_remove: Rc::new(|_, _, _| {}),
                        on_drag_hover: Rc::new(move |slot, _, cx| {
                            if hover.get() != slot {
                                hover.set(slot);
                                this.update(cx, |_, cx| cx.notify());
                            }
                        }),
                        on_drop_slot: Rc::new(move |drag, slot, _, cx| {
                            let id = match drag.source {
                                ToolbarDragSource::BarItem(id) => id,
                                ToolbarDragSource::Catalog(it) => it.id,
                            };
                            drops.borrow_mut().push((id, slot));
                            this_drop.update(cx, |_, cx| cx.notify());
                        }),
                    }),
                };
                div()
                    .size_full()
                    .child(render_toolbar(&self.cfg, &self.live, &km, &p, &hooks))
            }
        }

        let cfg = ToolbarConfig {
            position: nekoterm_store::toolbar::ToolbarPosition::Top,
            ..Default::default()
        };
        assert!(
            cfg.items
                .iter()
                .any(|i| matches!(i.kind, ToolbarItemKind::Spacer))
        );
        let len = cfg.items.len();
        let first_id = cfg.items[0].id.clone();
        let hover = Rc::new(Cell::new(None));
        let drops = Rc::new(RefCell::new(Vec::new()));
        let hover_chk = hover.clone();
        let drops_chk = drops.clone();

        let (_view, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| DragHost {
            cfg,
            live: ToolbarLiveState::default(),
            hover,
            drops,
        });
        vcx.simulate_resize(size(px(640.0), px(240.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let bar = vcx
            .debug_bounds("global-toolbar")
            .expect("wrapped toolbar bounds");
        assert!(bar.size.height > px(TOOLBAR_HEIGHT));
        let item0 = vcx.debug_bounds("tb-item-0").expect("tb-item-0 bounds");
        let item1 = vcx.debug_bounds("tb-item-1").expect("tb-item-1 bounds");

        // 1. Drag item 0 to empty space on the right of the wrapped final row -> slot `len`.
        let empty_right_final_row = point(bar.right() - px(8.0), bar.bottom() - px(8.0));
        vcx.simulate_mouse_down(item0.center(), MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_move(
            point(item0.center().x + px(12.0), item0.center().y),
            MouseButton::Left,
            Modifiers::none(),
        );
        vcx.simulate_mouse_move(empty_right_final_row, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        assert_eq!(hover_chk.get(), Some(len));
        vcx.simulate_mouse_up(empty_right_final_row, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        assert_eq!(
            drops_chk.borrow().as_slice(),
            &[(first_id.clone(), len)],
            "empty right space of wrapped final row must accept drop at slot len"
        );

        // 2. Drag item 0 onto item 1 -> item handler takes precedence over bar fallback.
        drops_chk.borrow_mut().clear();
        let on_item1 = point(item1.left() + px(4.0), item1.center().y);
        vcx.simulate_mouse_down(item0.center(), MouseButton::Left, Modifiers::none());
        vcx.simulate_mouse_move(
            point(item0.center().x + px(12.0), item0.center().y),
            MouseButton::Left,
            Modifiers::none(),
        );
        vcx.simulate_mouse_move(on_item1, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        assert_eq!(hover_chk.get(), Some(1));
        vcx.simulate_mouse_up(on_item1, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        assert_eq!(drops_chk.borrow().as_slice(), &[(first_id, 1)]);
    }
}
