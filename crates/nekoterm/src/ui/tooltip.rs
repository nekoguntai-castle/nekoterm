//! Hover tooltip for stateful divs.

use crate::ui::palette::{Palette, hsla};
use gpui::AppContext as _;
use gpui::{
    AnyView, App, Context, Div, Global, IntoElement, ParentElement, Render, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, div, px,
};

/// Widest a tooltip grows before it wraps.
pub const MAX_WIDTH: f32 = 320.0;

/// Counts the modal dialogs opened so far. A tooltip remembers the count it was made at and
/// draws nothing once a dialog has opened since: the element that asked for it is covered by
/// the dialog and gpui never takes the tooltip down while the pointer stays where it was.
#[derive(Default)]
pub struct ModalEpoch(pub u64);

impl Global for ModalEpoch {}

/// A modal dialog was opened: tooltips that are showing now go away.
pub fn modal_opened(cx: &mut App) {
    let next = cx.try_global::<ModalEpoch>().map_or(0, |e| e.0) + 1;
    cx.set_global(ModalEpoch(next));
}

fn epoch(cx: &App) -> u64 {
    cx.try_global::<ModalEpoch>().map_or(0, |e| e.0)
}

/// Did a layer that covers the window (a dialog, the palette, a menu) open between two frames?
/// `before` and `now` count the layers open. A close and an open inside one frame cancel out; a
/// tooltip over a menu is dropped by the menu closing anyway.
pub fn layer_opened(before: usize, now: usize) -> bool {
    now > before
}

/// Is a tooltip made at epoch `made` out of date at epoch `now`?
pub fn is_stale(made: u64, now: u64) -> bool {
    made != now
}

/// Is a modal dialog open? Set by the root every frame. A dialog covers the content area only:
/// the tab bar and its buttons stay uncovered and keep their hover, so their tooltips would be
/// made again over the dialog (rc.4 on-screen item 15). Those use [`chrome_tooltip`].
#[derive(Default)]
pub struct DialogOpen(pub bool);

impl Global for DialogOpen {}

fn dialog_open(cx: &App) -> bool {
    cx.try_global::<DialogOpen>().is_some_and(|d| d.0)
}

thread_local! {
    /// Context menus alive on this (the UI) thread.
    static MENUS_OPEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Held by every open context menu: while one is open no tooltip is drawn. The button that
/// opened a menu keeps the pointer, so gpui shows its tooltip after the hover delay, on top of
/// the menu's first items (rc.4 second on-screen check, item 5: the "..." button of the Files
/// toolbar). Counted per thread, released when the menu is dropped.
pub struct MenuOpenGuard(());

impl MenuOpenGuard {
    pub fn new() -> MenuOpenGuard {
        MENUS_OPEN.with(|n| n.set(n.get() + 1));
        MenuOpenGuard(())
    }
}

impl Default for MenuOpenGuard {
    fn default() -> Self {
        MenuOpenGuard::new()
    }
}

impl Drop for MenuOpenGuard {
    fn drop(&mut self) {
        MENUS_OPEN.with(|n| n.set(n.get().saturating_sub(1)));
    }
}

/// Is a context menu open on this thread?
pub fn menu_open() -> bool {
    MENUS_OPEN.with(|n| n.get() > 0)
}

/// Is a tooltip drawn? `chrome`: it belongs to the window chrome (tab bar), which a dialog does not
/// cover; such a tooltip is not drawn while a dialog is open. No tooltip is drawn while a
/// context menu is open ([`MenuOpenGuard`]). Any tooltip made before the last
/// layer opened is stale.
pub fn is_shown(chrome: bool, dialog_open: bool, menu_open: bool, stale: bool) -> bool {
    !stale && !menu_open && !(chrome && dialog_open)
}
pub struct TooltipView {
    text: SharedString,
    palette: Palette,
    max_width: f32,
    made_at: u64,
    /// Window chrome: hidden while a dialog is open (see [`DialogOpen`]).
    chrome: bool,
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !is_shown(
            self.chrome,
            dialog_open(cx),
            menu_open(),
            is_stale(self.made_at, epoch(cx)),
        ) {
            return div();
        }
        let p = self.palette;
        // Offset so the box does not sit under the pointer.
        div().pl(px(10.0)).pt(px(14.0)).child(
            div()
                .max_w(px(self.max_width))
                .px_2()
                .py_1()
                .bg(hsla(p.raised))
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(4.0))
                .shadow_md()
                .text_size(px(12.0))
                .text_color(hsla(p.text))
                .child(self.text.clone()),
        )
    }
}

/// Builder for `.tooltip(...)`.
pub fn tooltip(
    text: impl Into<SharedString>,
    palette: Palette,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    tooltip_max(text, palette, MAX_WIDTH)
}

/// [`tooltip`] that wraps at `max_width` instead of [`MAX_WIDTH`].
pub fn tooltip_max(
    text: impl Into<SharedString>,
    palette: Palette,
    max_width: f32,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    make(text.into(), palette, max_width, false)
}

/// [`tooltip`] for the window chrome (the tab bar and its buttons): not drawn while a dialog is
/// open.
pub fn chrome_tooltip(
    text: impl Into<SharedString>,
    palette: Palette,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    make(text.into(), palette, MAX_WIDTH, true)
}

fn make(
    text: SharedString,
    palette: Palette,
    max_width: f32,
    chrome: bool,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_window, cx| {
        let text = text.clone();
        let made_at = epoch(cx);
        cx.new(|_| TooltipView {
            text,
            palette,
            max_width,
            made_at,
            chrome,
        })
        .into()
    }
}

pub fn with_tooltip(
    el: Stateful<Div>,
    text: impl Into<SharedString>,
    palette: Palette,
) -> Stateful<Div> {
    el.tooltip(tooltip(text, palette))
}

/// [`with_tooltip`] with a narrower box, for tooltips on a row of neighbours the box would cover.
pub fn with_tooltip_max(
    el: Stateful<Div>,
    text: impl Into<SharedString>,
    palette: Palette,
    max_width: f32,
) -> Stateful<Div> {
    el.tooltip(tooltip_max(text, palette, max_width))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layer_opening_is_noticed_and_closing_or_no_change_is_not() {
        assert!(layer_opened(0, 1), "a dialog opened");
        assert!(layer_opened(1, 2), "a second one stacked");
        assert!(!layer_opened(1, 1));
        assert!(!layer_opened(2, 1), "closing is not opening");
        assert!(!layer_opened(0, 0));
    }

    #[test]
    fn a_tooltip_made_before_a_dialog_opened_is_stale() {
        assert!(!is_stale(3, 3), "same epoch: still shown");
        assert!(is_stale(3, 4), "a dialog opened since");
    }

    #[test]
    fn a_tooltip_made_over_the_dialog_is_not_stale() {
        // Epoch 4 = after the dialog opened; hovering its own controls makes tooltips at 4.
        assert!(!is_stale(4, 4));
    }

    #[test]
    fn a_chrome_tooltip_is_not_drawn_while_a_dialog_is_open() {
        // rc.4 on-screen item 15: the keyboard button's tooltip stayed over the shortcuts sheet
        // and a tab's over the Rename dialog. The tab bar is not under the dialog's backdrop, so
        // the hover goes on and gpui makes the tooltip again after the dialog opened.
        assert!(!is_shown(true, true, false, false));
        assert!(is_shown(true, false, false, false));
        // A tooltip inside the dialog (not chrome) is drawn.
        assert!(is_shown(false, true, false, false));
        assert!(!is_shown(false, false, false, true), "stale");
    }

    #[test]
    fn no_tooltip_is_drawn_while_a_menu_is_open() {
        // rc.4 second on-screen check, item 5: the "..." button's tooltip covered the first
        // items of the menu it had just opened (the pointer stays on the button).
        assert!(!is_shown(false, false, true, false), "over a menu");
        assert!(!is_shown(true, false, true, false), "chrome over a menu");
        assert!(is_shown(false, false, false, false));
        assert!(!menu_open());
        let a = MenuOpenGuard::new();
        let b = MenuOpenGuard::new();
        assert!(menu_open());
        drop(a);
        assert!(menu_open(), "one is still open");
        drop(b);
        assert!(!menu_open(), "all closed");
    }
}
