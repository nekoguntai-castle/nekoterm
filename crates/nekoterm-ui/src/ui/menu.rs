//! Context menu: pure navigation logic plus the popup entity.

use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_SMALL, srem};
use crate::ui::widgets::FloatFrame;
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Pixels, Point, Render, Size,
    StatefulInteractiveElement, Styled, Window, anchored, deferred, div, point, px, size,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    pub id: String,
    pub label: String,
    pub shortcut: Option<String>,
    pub enabled: bool,
    pub danger: bool,
    pub separator_before: bool,
}

impl MenuItem {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> MenuItem {
        MenuItem {
            id: id.into(),
            label: label.into(),
            shortcut: None,
            enabled: true,
            danger: false,
            separator_before: false,
        }
    }
    pub fn shortcut(mut self, s: impl Into<String>) -> Self {
        self.shortcut = Some(s.into());
        self
    }
    pub fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }
    pub fn enabled(mut self, e: bool) -> Self {
        self.enabled = e;
        self
    }
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
    pub fn separator(mut self) -> Self {
        self.separator_before = true;
        self
    }
}

/// Keyboard selection over the items; disabled items are skipped.
#[derive(Clone, Debug)]
pub struct MenuNav {
    enabled: Vec<bool>,
    labels: Vec<String>,
    selected: Option<usize>,
}

impl MenuNav {
    pub fn new(items: &[MenuItem]) -> MenuNav {
        let mut n = MenuNav {
            enabled: items.iter().map(|i| i.enabled).collect(),
            labels: items.iter().map(|i| i.label.to_lowercase()).collect(),
            selected: None,
        };
        n.selected = n.enabled.iter().position(|e| *e);
        n
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn select(&mut self, i: usize) {
        if self.enabled.get(i).copied().unwrap_or(false) {
            self.selected = Some(i);
        }
    }

    pub fn down(&mut self) {
        self.step(1);
    }

    pub fn up(&mut self) {
        self.step(-1);
    }

    fn step(&mut self, dir: isize) {
        let n = self.enabled.len() as isize;
        if n == 0 || !self.enabled.iter().any(|e| *e) {
            self.selected = None;
            return;
        }
        let mut i = match self.selected {
            Some(s) => s as isize,
            None if dir > 0 => -1,
            None => n,
        };
        for _ in 0..n {
            i = (i + dir).rem_euclid(n);
            if self.enabled[i as usize] {
                self.selected = Some(i as usize);
                return;
            }
        }
    }

    pub fn first(&mut self) {
        self.selected = self.enabled.iter().position(|e| *e).or(self.selected);
    }

    pub fn last(&mut self) {
        self.selected = self.enabled.iter().rposition(|e| *e).or(self.selected);
    }

    /// Jump to the next enabled item starting with `c`, after the current one, wrapping.
    pub fn jump_letter(&mut self, c: char) -> bool {
        let c = c.to_lowercase().next().unwrap_or(c);
        let n = self.labels.len();
        let start = self.selected.map_or(0, |s| s + 1);
        for k in 0..n {
            let i = (start + k) % n;
            if self.enabled[i] && self.labels[i].starts_with(c) {
                self.selected = Some(i);
                return true;
            }
        }
        false
    }
}

/// The one rule for a "+" button that opens a menu and closes it on a second click (the tab bar's
/// "+" and the bookmarks header's "+"). The open menu was closed by a mouse-down at `pos`,
/// `elapsed` ago. When that mouse-down was on the button itself (`button`), the click on the
/// button made of that same press (`press`: where this click's button went down,
/// [`press_position`]) closed the menu and opens nothing. A press that never became a click
/// (dragged off the button before its release) swallows no later click: that one has its own
/// press. A mouse-down elsewhere, or long ago, says nothing about this click. A button not
/// painted yet (no size) swallows nothing.
pub fn toggle_click_closed_menu(
    elapsed: std::time::Duration,
    pos: Point<Pixels>,
    press: Point<Pixels>,
    button: gpui::Bounds<Pixels>,
) -> bool {
    elapsed < std::time::Duration::from_millis(1500)
        && button.size.width > px(0.0)
        && button.contains(&pos)
        && press == pos
}

/// Where the press of a click went down (a mouse click), or where a keyboard click points: what
/// [`toggle_click_closed_menu`] compares with the press that closed a menu.
pub fn press_position(e: &gpui::ClickEvent) -> Point<Pixels> {
    match e {
        gpui::ClickEvent::Mouse(m) => m.down.position,
        gpui::ClickEvent::Keyboard(_) => e.position(),
    }
}

/// Where a "+" button's menu opens: under the button, its left edges lined up, so the menu never
/// covers the button (the second click must reach it). Before the button was painted: at `click`.
pub fn menu_anchor_under(button: gpui::Bounds<Pixels>, click: Point<Pixels>) -> Point<Pixels> {
    if button.size.width > px(0.0) {
        point(button.left(), button.bottom() + px(2.0))
    } else {
        click
    }
}

/// Keep a menu of `menu` size, opened at `anchor`, fully inside the window (flipping up/left
/// is not attempted: the menu is shifted).
pub fn clamp_menu_origin(
    anchor: Point<Pixels>,
    menu: Size<Pixels>,
    window: Size<Pixels>,
) -> Point<Pixels> {
    let max_x = (window.width - menu.width).max(px(0.0));
    let max_y = (window.height - menu.height).max(px(0.0));
    point(
        anchor.x.max(px(0.0)).min(max_x),
        anchor.y.max(px(0.0)).min(max_y),
    )
}

/// Rough size used before layout is known: widest label and shortcut, fixed row height.
pub fn estimate_menu_size(items: &[MenuItem]) -> Size<Pixels> {
    let widest = items
        .iter()
        .map(|i| i.label.chars().count() + i.shortcut.as_ref().map_or(0, |s| s.chars().count() + 4))
        .max()
        .unwrap_or(8);
    size(
        px((widest as f32 * 7.5 + 32.0).max(160.0)),
        px(items.len() as f32 * 26.0 + 8.0),
    )
}

/// Height of one menu row.
pub const MENU_ROW_H: f32 = 26.0;
/// Height a separator takes: a 1 px rule with 4 px above and below.
pub const MENU_SEPARATOR_H: f32 = 9.0;
/// The frame around the rows: 4 px padding and a 1 px border on each side.
const MENU_FRAME_H: f32 = 10.0;
/// The gap the menu keeps from the window's edges.
const MENU_WINDOW_MARGIN: f32 = 4.0;

/// The height a menu of `items` needs to show every row without scrolling.
pub fn menu_content_height(items: &[MenuItem]) -> Pixels {
    let separators = items
        .iter()
        .enumerate()
        .filter(|(i, it)| it.separator_before && *i > 0)
        .count();
    px(items.len() as f32 * MENU_ROW_H + separators as f32 * MENU_SEPARATOR_H + MENU_FRAME_H)
}

/// The tallest a menu may be in a window `viewport_h` tall: the whole window less its margins
/// (the menu is moved up or left to stay inside). Only a menu taller than that scrolls. A fixed
/// cap (420 px, earlier) cut the last rows off menus that had grown past it in any window.
pub fn menu_max_height(viewport_h: Pixels) -> Pixels {
    (viewport_h - px(2.0 * MENU_WINDOW_MARGIN)).max(px(MENU_ROW_H + MENU_FRAME_H))
}

/// The id a submenu answers with when the user goes back (Escape, Left arrow).
pub const BACK_ID: &str = "\u{1}back";

/// Does this key take a submenu back to its parent menu?
pub fn back_key(key: &str, is_submenu: bool) -> bool {
    is_submenu && matches!(key, "escape" | "left")
}

/// The rows of a submenu with a first row that goes back to its parent: "‹ Parent" (the parent
/// row's name without dots). It answers `Chosen(BACK_ID)`, as Escape and Left do.
pub fn with_back_row(items: Vec<MenuItem>, parent: &str) -> Vec<MenuItem> {
    let mut out = Vec::with_capacity(items.len() + 1);
    out.push(MenuItem::new(
        BACK_ID,
        format!("\u{2039} {}", parent.trim_end_matches('.').trim()),
    ));
    let mut rest = items.into_iter();
    if let Some(mut first) = rest.next() {
        first.separator_before = true;
        out.push(first);
    }
    out.extend(rest);
    out
}

#[cfg(test)]
mod back_tests {
    use super::{BACK_ID, MenuItem, back_key, with_back_row};

    #[test]
    fn a_submenu_starts_with_a_back_row_named_after_its_parent() {
        let rows = with_back_row(
            vec![MenuItem::new("a", "A"), MenuItem::new("b", "B")],
            "Pane...",
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].id, BACK_ID);
        assert_eq!(rows[0].label, "\u{2039} Pane");
        assert!(rows[1].separator_before && !rows[2].separator_before);
    }

    #[test]
    fn escape_and_left_go_back_only_in_a_submenu() {
        assert!(back_key("escape", true));
        assert!(back_key("left", true));
        assert!(!back_key("escape", false));
        assert!(!back_key("left", false));
        assert!(!back_key("right", true));
        assert!(!back_key("enter", true));
    }
}

pub enum MenuEvent {
    Chosen(String),
    Dismissed,
}

pub struct ContextMenu {
    items: Vec<MenuItem>,
    nav: MenuNav,
    anchor: Point<Pixels>,
    palette: Palette,
    focus: FocusHandle,
    scroll: gpui::ScrollHandle,
    prev_focus: Option<FocusHandle>,
    focused_once: bool,
    done: bool,
    dismissed_outside_at: Option<Point<Pixels>>,
    /// A submenu: Escape and Left go back to the menu it came from (`MenuEvent::Chosen(BACK_ID)`).
    back: bool,
    /// Keeps tooltips away while the menu is open (`tooltip::MenuOpenGuard`); dropped when it
    /// finishes, even if the owner keeps the entity a little longer.
    tooltips_off: Option<crate::ui::tooltip::MenuOpenGuard>,
}

impl EventEmitter<MenuEvent> for ContextMenu {}

impl Focusable for ContextMenu {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ContextMenu {
    pub fn new(
        items: Vec<MenuItem>,
        anchor: Point<Pixels>,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> ContextMenu {
        let nav = MenuNav::new(&items);
        ContextMenu {
            items,
            nav,
            anchor,
            palette,
            focus: cx.focus_handle(),
            scroll: gpui::ScrollHandle::new(),
            prev_focus: None,
            focused_once: false,
            done: false,
            dismissed_outside_at: None,
            back: false,
            tooltips_off: Some(crate::ui::tooltip::MenuOpenGuard::new()),
        }
    }

    /// Make this a submenu: Escape or Left arrow answers `Chosen(BACK_ID)`, and the owner shows the
    /// menu it came from again (Escape in that one closes).
    pub fn with_back(mut self) -> Self {
        self.back = true;
        self
    }

    pub fn set_palette(&mut self, p: Palette) {
        self.palette = p;
    }

    /// Update the menu's items in place (used when async shell discovery completes while open),
    /// preserving the highlighted item by id when still present and enabled.
    pub fn set_items(&mut self, items: Vec<MenuItem>, cx: &mut Context<Self>) {
        if self.done {
            return;
        }
        let prev_id = self
            .nav
            .selected()
            .and_then(|i| self.items.get(i))
            .map(|it| it.id.clone());
        self.items = items;
        self.nav = MenuNav::new(&self.items);
        if let Some(id) = prev_id
            && let Some(idx) = self.items.iter().position(|it| it.id == id && it.enabled)
        {
            self.nav.select(idx);
        }
        cx.notify();
    }

    /// Position of the outside mouse-down that dismissed this menu, if dismissed by clicking outside.
    pub fn dismissed_outside_at(&self) -> Option<Point<Pixels>> {
        self.dismissed_outside_at
    }

    fn finish(&mut self, ev: MenuEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.done {
            return;
        }
        self.done = true;
        self.tooltips_off = None;
        if let Some(prev) = self.prev_focus.take() {
            window.focus(&prev);
        }
        cx.emit(ev);
        cx.notify();
    }

    fn choose(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = self.items.get(i).filter(|it| it.enabled) {
            let id = item.id.clone();
            self.finish(MenuEvent::Chosen(id), window, cx);
        }
    }

    fn child_index(&self, item_ix: usize) -> usize {
        let mut child = 0;
        for (i, item) in self.items.iter().enumerate() {
            if item.separator_before && i > 0 {
                child += 1;
            }
            if i == item_ix {
                return child;
            }
            child += 1;
        }
        child
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        cx.stop_propagation();
        match ks.key.as_str() {
            "down" => self.nav.down(),
            "up" => self.nav.up(),
            "home" => self.nav.first(),
            "end" => self.nav.last(),
            k if back_key(k, self.back) => {
                return self.finish(MenuEvent::Chosen(BACK_ID.to_string()), window, cx);
            }
            "escape" => return self.finish(MenuEvent::Dismissed, window, cx),
            "enter" => {
                if let Some(i) = self.nav.selected() {
                    return self.choose(i, window, cx);
                }
            }
            "tab" => return self.finish(MenuEvent::Dismissed, window, cx),
            _ => {
                if !ks.modifiers.control
                    && !ks.modifiers.alt
                    && let Some(c) = ks.key_char.as_deref().and_then(|s| s.chars().next())
                    && c.is_alphanumeric()
                {
                    self.nav.jump_letter(c);
                }
            }
        }
        if let Some(i) = self.nav.selected() {
            self.scroll.scroll_to_item(self.child_index(i));
        }
        cx.notify();
    }
}

impl Render for ContextMenu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            self.focused_once = true;
            self.prev_focus = window.focused(cx);
            window.focus(&self.focus);
        }
        let p = self.palette;
        let max_h = menu_max_height(window.viewport_size().height);
        let mut menu = div()
            .id("context-menu")
            .debug_selector(|| "context-menu".to_string())
            .track_focus(&self.focus)
            .key_context("ContextMenu")
            .on_key_down(cx.listener(|this, ev, window, cx| this.on_key(ev, window, cx)))
            .on_mouse_down_out(cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                this.dismissed_outside_at = Some(ev.position);
                this.finish(MenuEvent::Dismissed, window, cx);
            }))
            .occlude()
            .min_w(px(160.0))
            .max_h(max_h)
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            // Rows sit 4 px inside the frame with their own smaller radius, so a highlighted
            // first or last row stays inside the frame's rounded corners.
            .p_1()
            .float_frame(&p, crate::ui::widgets::FLOAT_RADIUS)
            .text_size(srem(T_BODY))
            .text_color(hsla(p.text))
            .flex()
            .flex_col();
        // The menu as a whole shows the ring when it owns focus; the selected row is the cursor.
        if self.focus.is_focused(window) {
            menu = menu.border_color(hsla(p.focus_ring));
        }
        for (i, item) in self.items.iter().enumerate() {
            if item.separator_before && i > 0 {
                menu = menu.child(div().flex_none().h(px(1.0)).my_1().bg(hsla(p.border)));
            }
            let selected = self.nav.selected() == Some(i);
            let color = if !item.enabled {
                p.text_dim
            } else if item.danger {
                p.danger
            } else if selected {
                p.selected_text
            } else {
                p.text
            };
            let mut row = div()
                .id(("menu-item", i))
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_4()
                .px_3()
                .h(px(MENU_ROW_H))
                .rounded(px(R_CONTROL))
                .text_color(hsla(color))
                .child(item.label.clone());
            if selected && item.enabled {
                row = row.bg(hsla(p.selected));
            }
            if let Some(s) = &item.shortcut {
                row = row.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .text_size(srem(T_SMALL))
                        .child(s.clone()),
                );
            }
            if item.enabled {
                row = row
                    .cursor_pointer()
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if this.nav.selected() != Some(i) {
                            this.nav.select(i);
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| this.choose(i, window, cx)));
            }
            menu = menu.child(row);
        }
        deferred(
            anchored()
                .position(self.anchor)
                .snap_to_window_with_margin(px(MENU_WINDOW_MARGIN))
                .child(crate::ui::motion::fade_in("context-menu-fade", menu)),
        )
        .with_priority(10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<MenuItem> {
        vec![
            MenuItem::new("connect", "Connect"),
            MenuItem::new("tab", "Connect in new tab").disabled(),
            MenuItem::new("edit", "Edit...").separator(),
            MenuItem::new("dup", "Duplicate"),
            MenuItem::new("del", "Delete").danger().separator(),
        ]
    }

    #[test]
    fn starts_on_the_first_enabled_item_and_skips_disabled() {
        let mut n = MenuNav::new(&items());
        assert_eq!(n.selected(), Some(0));
        n.down();
        assert_eq!(n.selected(), Some(2), "item 1 is disabled");
        n.down();
        n.down();
        assert_eq!(n.selected(), Some(4));
        n.down();
        assert_eq!(n.selected(), Some(0), "wraps");
        n.up();
        assert_eq!(n.selected(), Some(4), "wraps backwards");
    }

    #[test]
    fn home_end_and_select() {
        let mut n = MenuNav::new(&items());
        n.last();
        assert_eq!(n.selected(), Some(4));
        n.first();
        assert_eq!(n.selected(), Some(0));
        n.select(1);
        assert_eq!(n.selected(), Some(0), "cannot select a disabled item");
        n.select(3);
        assert_eq!(n.selected(), Some(3));
    }

    #[test]
    fn first_letter_jump_cycles_and_ignores_disabled() {
        let mut n = MenuNav::new(&items());
        assert!(n.jump_letter('d'));
        assert_eq!(n.selected(), Some(3));
        assert!(n.jump_letter('D'));
        assert_eq!(n.selected(), Some(4));
        assert!(n.jump_letter('d'));
        assert_eq!(n.selected(), Some(3));
        assert!(n.jump_letter('c'));
        assert_eq!(
            n.selected(),
            Some(0),
            "'Connect in new tab' is disabled, wraps to Connect"
        );
        assert!(!n.jump_letter('z'));
    }

    #[test]
    fn all_disabled_selects_nothing() {
        let mut n = MenuNav::new(&[MenuItem::new("a", "A").disabled()]);
        assert_eq!(n.selected(), None);
        n.down();
        n.up();
        n.first();
        assert_eq!(n.selected(), None);
        let mut e = MenuNav::new(&[]);
        e.down();
        assert_eq!(e.selected(), None);
    }

    #[test]
    fn menu_stays_inside_the_window() {
        let win = size(px(1000.0), px(640.0));
        let m = size(px(200.0), px(300.0));
        assert_eq!(
            clamp_menu_origin(point(px(100.0), px(100.0)), m, win),
            point(px(100.0), px(100.0))
        );
        assert_eq!(
            clamp_menu_origin(point(px(950.0), px(600.0)), m, win),
            point(px(800.0), px(340.0))
        );
        assert_eq!(
            clamp_menu_origin(point(px(-5.0), px(-5.0)), m, win),
            point(px(0.0), px(0.0))
        );
        // A menu larger than the window pins to the top-left.
        assert_eq!(
            clamp_menu_origin(point(px(50.0), px(50.0)), size(px(2000.0), px(2000.0)), win),
            point(px(0.0), px(0.0))
        );
    }

    #[test]
    fn a_click_on_plus_right_after_closing_its_menu_opens_nothing() {
        use std::time::Duration;
        let button = gpui::Bounds::new(point(px(200.0), px(6.0)), size(px(18.0), px(26.0)));
        // Anywhere on the button, the right half included.
        let left_part = point(px(202.0), px(10.0));
        let right_part = point(px(216.0), px(30.0));
        let elsewhere = point(px(100.0), px(300.0));
        let quick = Duration::from_millis(30);
        // The click made of the press that closed the menu (its button went down there).
        assert!(toggle_click_closed_menu(
            quick, left_part, left_part, button
        ));
        assert!(toggle_click_closed_menu(
            quick, right_part, right_part, button
        ));
        // A slow second click (over the old 500 ms of the tab bar's rule) is still the same one.
        assert!(toggle_click_closed_menu(
            Duration::from_millis(800),
            right_part,
            right_part,
            button
        ));
        assert!(!toggle_click_closed_menu(
            quick, elsewhere, elsewhere, button
        ));
        assert!(!toggle_click_closed_menu(
            Duration::from_secs(3),
            right_part,
            right_part,
            button
        ));
        // Not painted yet: no bounds, nothing is swallowed.
        assert!(!toggle_click_closed_menu(
            quick,
            left_part,
            left_part,
            gpui::Bounds::default()
        ));
    }

    #[test]
    fn a_closing_press_that_never_became_a_click_swallows_no_later_click() {
        // Audit 2 J7 review: the press on "+" that closed the menu was dragged off before its
        // release, so no click came of it. The next real click on "+" (its own press, elsewhere
        // on the button) opens the menu.
        use std::time::Duration;
        let button = gpui::Bounds::new(point(px(200.0), px(6.0)), size(px(18.0), px(26.0)));
        let closing = point(px(202.0), px(10.0));
        let later = point(px(210.0), px(20.0));
        assert!(!toggle_click_closed_menu(
            Duration::from_millis(400),
            closing,
            later,
            button
        ));
    }

    #[test]
    fn the_plus_menu_opens_under_the_button_never_over_it() {
        let button = gpui::Bounds::new(point(px(200.0), px(6.0)), size(px(18.0), px(26.0)));
        let click = point(px(214.0), px(20.0));
        let at = menu_anchor_under(button, click);
        assert_eq!(at.x, button.left());
        assert!(
            at.y >= button.bottom(),
            "menu top {:?} over the button {button:?}",
            at.y
        );
        assert_eq!(menu_anchor_under(gpui::Bounds::default(), click), click);
    }

    #[test]
    fn a_menu_that_fits_the_window_never_scrolls() {
        // The tab menu at its longest: 19 rows, 4 separators (540 px). The old 420 px cap cut
        // its last rows off ("Close tab" and below) in any window.
        let rows: Vec<MenuItem> = (0..19)
            .map(|i| {
                let it = MenuItem::new(format!("r{i}"), format!("Row {i}"));
                if [2, 4, 10, 15].contains(&i) {
                    it.separator()
                } else {
                    it
                }
            })
            .collect();
        let need = menu_content_height(&rows);
        assert_eq!(need, px(19.0 * 26.0 + 4.0 * 9.0 + 10.0));
        for h in [640.0, 720.0, 900.0, 1400.0] {
            assert!(
                menu_max_height(px(h)) >= need,
                "a {need:?} menu is cut off in a {h} px window (cap {:?})",
                menu_max_height(px(h))
            );
        }
    }

    #[test]
    fn a_window_too_short_for_the_menu_still_keeps_it_inside() {
        // Shorter than the menu: it takes the window less the margins and scrolls the rest.
        assert_eq!(menu_max_height(px(300.0)), px(292.0));
        // Never below one row, however small the window.
        assert!(menu_max_height(px(10.0)) >= px(MENU_ROW_H + MENU_FRAME_H));
    }

    #[test]
    fn size_estimate_grows_with_content() {
        let a = estimate_menu_size(&items());
        let b = estimate_menu_size(&items()[..2]);
        assert!(a.height > b.height);
        assert!(a.width >= px(160.0));
    }

    #[cfg(all(test, not(windows)))]
    #[gpui::test]
    fn gpui_long_context_menu_caps_height_and_scrolls(cx: &mut gpui::TestAppContext) {
        let themes = nekoterm_store::theme::builtin_themes();
        let palette = Palette::from_theme(&themes[0]);
        let long: Vec<MenuItem> = (0..30)
            .map(|i| MenuItem::new(format!("t:{i}"), format!("Tab {i}")))
            .collect();
        let (menu, vcx): (gpui::Entity<ContextMenu>, &mut gpui::VisualTestContext) = cx
            .add_window_view(|_w, cx| {
                ContextMenu::new(long, point(px(10.0), px(10.0)), palette, cx)
            });
        vcx.simulate_resize(size(px(800.0), px(600.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        let bounds = vcx
            .debug_bounds("context-menu")
            .expect("context-menu debug bounds");
        assert!(
            bounds.size.height <= px(592.5),
            "menu height should cap at the window less its margins: {bounds:?}"
        );
        menu.read_with(vcx, |m, _| {
            assert!(
                f32::from(m.scroll.max_offset().height) > 100.0,
                "30-item menu should scroll vertically"
            );
        });
    }

    /// rc.4: the tab menu (19 rows, 4 separators, 540 px) was drawn 420 px tall in any window,
    /// its last rows scrolled out of view. In a window with room it is drawn whole.
    #[cfg(all(test, not(windows)))]
    #[gpui::test]
    fn gpui_a_menu_with_room_is_drawn_whole(cx: &mut gpui::TestAppContext) {
        let themes = nekoterm_store::theme::builtin_themes();
        let palette = Palette::from_theme(&themes[0]);
        let rows: Vec<MenuItem> = (0..19)
            .map(|i| {
                let it = MenuItem::new(format!("r{i}"), format!("Row {i}"));
                if [2, 4, 10, 15].contains(&i) {
                    it.separator()
                } else {
                    it
                }
            })
            .collect();
        let need = menu_content_height(&rows);
        let (menu, vcx): (gpui::Entity<ContextMenu>, &mut gpui::VisualTestContext) = cx
            .add_window_view(|_w, cx| {
                ContextMenu::new(rows, point(px(10.0), px(40.0)), palette, cx)
            });
        vcx.simulate_resize(size(px(800.0), px(720.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        let bounds = vcx
            .debug_bounds("context-menu")
            .expect("context-menu debug bounds");
        assert!(
            (f32::from(bounds.size.height) - f32::from(need)).abs() < 0.5,
            "the menu should be drawn at its full {need:?}: {bounds:?}"
        );
        assert!(
            bounds.bottom() <= px(720.0),
            "inside the window: {bounds:?}"
        );
        menu.read_with(vcx, |m, _| {
            assert!(
                f32::from(m.scroll.max_offset().height) < 0.5,
                "a menu with room should not scroll"
            );
        });
    }
}
