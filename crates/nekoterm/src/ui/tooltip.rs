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

/// Is a dialog, menu or the palette open in the window the tooltip is drawn in? The root of that
/// window publishes it in its gate ([`crate::ui::focus::Gate`]). A dialog covers the content area
/// only: the tab bar and its buttons stay uncovered and keep their hover, so their tooltips would
/// be made again over the dialog (rc.4 on-screen item 15). Those use [`chrome_tooltip`].
fn dialog_open(window: &Window, cx: &App) -> bool {
    crate::ui::focus::WindowGates::read(window, cx, |g| g.is_some_and(|g| g.dialog_open))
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
thread_local! {
    /// The current text of live tooltips (`chrome_tooltip_live`), by group and id, as their owner
    /// last drew them.
    static LIVE: std::cell::RefCell<std::collections::HashMap<(&'static str, u64), SharedString>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static LIVE_OWNER: std::cell::RefCell<std::collections::HashMap<(&'static str, u64), u64>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Replace every live tooltip text of `group` with `texts` (id, text). The owner calls it each time
/// it draws, so an open tooltip says what the element says now: gpui keeps an open tooltip's view
/// while the pointer rests, and never asks the builder again (rc.5 on-screen check: a tab's
/// tooltip kept saying "New output" after the mark had cleared or turned into the bell).
pub fn set_live_group(group: &'static str, texts: impl IntoIterator<Item = (u64, SharedString)>) {
    LIVE.with(|m| {
        let mut m = m.borrow_mut();
        m.retain(|(g, _), _| *g != group);
        m.extend(texts.into_iter().map(|(id, t)| ((group, id), t)));
    });
}

/// Replace only the live tooltip texts of `group` that belong to `owner_id` (a window id), so
/// multiple windows never overwrite each other's live tab tooltips.
pub fn set_live_group_for_owner(
    group: &'static str,
    owner_id: u64,
    texts: impl IntoIterator<Item = (u64, SharedString)>,
) {
    LIVE.with(|m| {
        LIVE_OWNER.with(|owners| {
            let mut m = m.borrow_mut();
            let mut owners = owners.borrow_mut();
            let stale: Vec<(&'static str, u64)> = owners
                .iter()
                .filter_map(|(k, o)| (k.0 == group && *o == owner_id).then_some(*k))
                .collect();
            for k in stale {
                owners.remove(&k);
                m.remove(&k);
            }
            for (id, t) in texts {
                let k = (group, id);
                owners.insert(k, owner_id);
                m.insert(k, t);
            }
        });
    });
}

/// Remove all live tooltip entries owned by a closed window (`owner_id`).
pub fn clear_live_group_for_owner(owner_id: u64) {
    LIVE.with(|m| {
        LIVE_OWNER.with(|owners| {
            let mut m = m.borrow_mut();
            let mut owners = owners.borrow_mut();
            let stale: Vec<(&'static str, u64)> = owners
                .iter()
                .filter_map(|(k, o)| (*o == owner_id).then_some(*k))
                .collect();
            for k in stale {
                owners.remove(&k);
                m.remove(&k);
            }
        });
    });
}

fn live_text(key: (&'static str, u64)) -> Option<SharedString> {
    LIVE.with(|m| m.borrow().get(&key).cloned())
}

pub struct TooltipView {
    text: SharedString,
    /// Read the text from the live table (`set_live_group`) under this key; `text` is what it said
    /// when the tooltip opened, used once the key is gone (the element went away).
    live: Option<(&'static str, u64)>,
    palette: Palette,
    max_width: f32,
    made_at: u64,
    /// Window chrome: hidden while a dialog is open (see [`dialog_open`]).
    chrome: bool,
}

impl TooltipView {
    /// What the tooltip says now.
    fn shown_text(&self) -> SharedString {
        self.live
            .and_then(live_text)
            .unwrap_or_else(|| self.text.clone())
    }
}

impl Render for TooltipView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !is_shown(
            self.chrome,
            dialog_open(window, cx),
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
                .child(self.shown_text()),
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
    make(text.into(), palette, max_width, false, None)
}

/// [`tooltip`] for the window chrome (the tab bar and its buttons): not drawn while a dialog is
/// open.
pub fn chrome_tooltip(
    text: impl Into<SharedString>,
    palette: Palette,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    make(text.into(), palette, MAX_WIDTH, true, None)
}

/// [`chrome_tooltip`] whose text follows the live table (`set_live_group`) under `key` while it is
/// open; `text` is what it says when the key is not in the table.
pub fn chrome_tooltip_live(
    key: (&'static str, u64),
    text: impl Into<SharedString>,
    palette: Palette,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    make(text.into(), palette, MAX_WIDTH, true, Some(key))
}

fn make(
    text: SharedString,
    palette: Palette,
    max_width: f32,
    chrome: bool,
    live: Option<(&'static str, u64)>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_window, cx| {
        let text = text.clone();
        let made_at = epoch(cx);
        cx.new(|_| TooltipView {
            text,
            live,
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

    fn view(text: &str, live: Option<(&'static str, u64)>) -> TooltipView {
        TooltipView {
            text: SharedString::from(text.to_string()),
            live,
            palette: Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]),
            max_width: MAX_WIDTH,
            made_at: 0,
            chrome: true,
        }
    }

    /// rc.5 on-screen check: an open tab tooltip kept saying "New output" after the mark cleared
    /// or turned into the bell. A live tooltip says what its owner drew last.
    #[test]
    fn an_open_live_tooltip_follows_its_owner() {
        set_live_group("test-tab", [(7, SharedString::from("web1\nNew output"))]);
        let v = view("web1\nNew output", Some(("test-tab", 7)));
        assert_eq!(v.shown_text().as_ref(), "web1\nNew output");
        set_live_group("test-tab", [(7, SharedString::from("web1\nBell"))]);
        assert_eq!(
            v.shown_text().as_ref(),
            "web1\nBell",
            "the mark became the bell"
        );
        set_live_group("test-tab", [(7, SharedString::from("web1"))]);
        assert_eq!(v.shown_text().as_ref(), "web1", "the mark cleared");
        // Another group is left alone; a key that is gone falls back to the opening text.
        set_live_group("test-other", [(7, SharedString::from("x"))]);
        assert_eq!(v.shown_text().as_ref(), "web1");
        set_live_group("test-tab", []);
        assert_eq!(v.shown_text().as_ref(), "web1\nNew output");
        // A tooltip that is not live keeps its text.
        assert_eq!(view("plain", None).shown_text().as_ref(), "plain");
    }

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
