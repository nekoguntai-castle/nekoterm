//! Modal dialog chrome: backdrop, frame, title, footer. A dialog is any entity that
//! renders through [`modal_frame`]; the root keeps the stack (see `focus::FocusState`)
//! and traps Tab inside the topmost one.

use crate::ui::motion;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{T_BODY, T_HEADING, srem};
use crate::ui::widgets::FloatFrame;
use gpui::{
    AnyElement, App, Div, ElementId, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window,
    div, px,
};
use std::rc::Rc;

/// What a key press means to a dialog. Enter is *not* here: single-line fields emit
/// Submit themselves and buttons handle their own Enter/Space, so a dialog confirms
/// from those events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalKey {
    Cancel,
    Next,
    Prev,
}

pub fn modal_key(key: &str, shift: bool, ctrl: bool, alt: bool) -> Option<ModalKey> {
    if ctrl || alt {
        return None;
    }
    match (key, shift) {
        ("escape", _) => Some(ModalKey::Cancel),
        ("tab", false) => Some(ModalKey::Next),
        ("tab", true) => Some(ModalKey::Prev),
        _ => None,
    }
}

/// Common key handling for a dialog's root element: Tab / Shift+Tab move focus inside the
/// dialog (trapped), everything else is reported. Returns `Some(ModalKey::Cancel)` for Esc;
/// the dialog decides what cancelling means (ask about unsaved changes, or just close).
pub fn dialog_key(
    ev: &gpui::KeyDownEvent,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) -> Option<ModalKey> {
    let ks = &ev.keystroke;
    let k = modal_key(
        &ks.key,
        ks.modifiers.shift,
        ks.modifiers.control,
        ks.modifiers.alt,
    )?;
    match k {
        ModalKey::Next => {
            crate::ui::focus::move_focus(window, cx, true);
            cx.stop_propagation();
        }
        ModalKey::Prev => {
            crate::ui::focus::move_focus(window, cx, false);
            cx.stop_propagation();
        }
        ModalKey::Cancel => {}
    }
    Some(k)
}

/// Tallest a dialog may be for a window of height `viewport_height` (a percentage `max_h` does not
/// resolve through dialog entities' own root elements). Falls back to 560 px if the viewport has
/// not been laid out yet.
pub fn max_height_for(viewport_height: f32) -> f32 {
    let v = viewport_height * 0.92;
    if v >= 100.0 { v } else { 560.0 }
}

/// The root element of a dialog: `id`, keyboard focus on `focus`, and `on_key` for key presses.
pub fn dialog_root(
    id: impl Into<ElementId>,
    focus: &FocusHandle,
    on_key: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div().id(id).track_focus(focus).on_key_down(on_key)
}

/// A row of dialog buttons for [`modal_frame`]'s `footer`.
pub fn dialog_footer() -> Div {
    div().flex().gap(px(8.0))
}

/// A vertically centred row of dialog footer items (for footers with a leading status label).
pub fn dialog_footer_centered() -> Div {
    dialog_footer().items_center()
}

/// Semantic accessibility metadata for a modal dialog frame.
pub fn modal_a11y(title: impl Into<SharedString>) -> crate::ui::a11y::A11yProps {
    crate::ui::a11y::A11yProps::dialog(title)
}

/// The dialog box. `body` fills the middle; `footer` holds the buttons.
pub fn modal_frame(
    p: &Palette,
    window: &gpui::Window,
    title: impl Into<SharedString>,
    width: f32,
    body: AnyElement,
    footer: Option<AnyElement>,
) -> gpui::Div {
    let max_h = max_height_for(f32::from(window.viewport_size().height));
    let mut frame = div()
        .debug_selector(|| "modal-frame".to_string())
        .flex()
        .flex_col()
        .w(px(width))
        .max_w_full()
        .max_h(px(max_h))
        .float_frame(p, crate::ui::widgets::FLOAT_RADIUS)
        .text_color(hsla(p.text))
        .text_size(srem(T_BODY))
        .child(
            // The title and the footer keep their height; only the body gives way (and scrolls,
            // see `fitted_body`) when the window is short.
            div()
                .flex_none()
                .px(px(16.0))
                .py(px(10.0))
                .border_b_1()
                .border_color(hsla(p.border))
                .text_size(srem(T_HEADING))
                .child(title.into()),
        )
        .child(
            div()
                .debug_selector(|| "modal-body".to_string())
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .p(px(16.0))
                .child(body),
        );
    if let Some(f) = footer {
        frame = frame.child(
            div()
                .debug_selector(|| "modal-footer".to_string())
                .flex_none()
                .px(px(16.0))
                .py(px(10.0))
                .border_t_1()
                .border_color(hsla(p.border))
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(f),
        );
    }
    frame
}

/// A dialog body that fits a short window: `shell` (the body's own box) holds `content`, which
/// scrolls when there is not room for all of it, and then `actions`, which always stay in view.
/// Put in a [`modal_frame`], whose height is capped to the window (rc.5 on-screen check: the
/// host-key question ran past the bottom of a 974x629 window and squeezed the dialog's title).
pub fn fitted_body(
    shell: gpui::Div,
    scroll_id: &'static str,
    content: Vec<AnyElement>,
    actions: Option<AnyElement>,
) -> gpui::Div {
    let mut d = shell.flex().flex_col().flex_shrink().min_h_0().child(
        div()
            .id(scroll_id)
            .debug_selector(|| "fitted-body-scroll".to_string())
            .flex()
            .flex_col()
            .gap_1()
            .min_h_0()
            .flex_shrink()
            .overflow_y_scroll()
            .children(content),
    );
    if let Some(a) = actions {
        d = d.child(
            div()
                .debug_selector(|| "fitted-body-actions".to_string())
                .flex_none()
                .pt_1()
                .child(a),
        );
    }
    d
}

/// How dark the scrim behind a dialog is. `depth` counts the dialogs already open below it: a
/// dialog stacked over another gets a darker one, so the dialog under it stops competing.
pub fn scrim_alpha(depth: usize) -> f32 {
    (0.5 + 0.2 * depth.min(2) as f32).min(0.85)
}

/// Full-window dimmed backdrop that centres its child and swallows mouse input.
pub fn backdrop(child: impl IntoElement, depth: usize) -> gpui::Stateful<gpui::Div> {
    backdrop_over(None, child, depth)
}

/// Callback invoked when clicking the dimmed backdrop outside a dismissable modal.
pub type DismissFn = Rc<dyn Fn(&mut Window, &mut App)>;

/// Full-window dimmed backdrop with a caller-supplied `id`, scrim `alpha`, optional `top_offset`
/// (when `Some`, aligns `content` to the top with `pt(top)` instead of vertically centering it),
/// optional click-outside `on_dismiss` handler, and `content`.
pub fn backdrop_dismissable_with(
    id: impl Into<ElementId>,
    alpha: f32,
    top_offset: Option<gpui::Pixels>,
    on_dismiss: Option<DismissFn>,
    content: impl IntoElement,
) -> gpui::Stateful<gpui::Div> {
    let id: ElementId = id.into();
    let wrap_id = ElementId::NamedChild(Box::new(id.clone()), "wrap".into());
    let scrim_id = ElementId::NamedChild(Box::new(id.clone()), "scrim".into());
    let fade_id = ElementId::NamedChild(Box::new(id.clone()), "fade".into());
    let mut wrap = div().id(wrap_id).max_w_full();
    if on_dismiss.is_some() {
        wrap = wrap
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation());
    }
    let mut bd = div()
        .id(id)
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .justify_center()
        .occlude();
    bd = match top_offset {
        Some(top) => bd.items_start().pt(top),
        None => bd.items_center(),
    };
    bd = bd
        .child(motion::fade_in(
            scrim_id,
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(gpui::hsla(0.0, 0.0, 0.0, alpha)),
        ))
        .child(motion::fade_in(fade_id, wrap.child(content)));
    if let Some(dismiss) = on_dismiss {
        bd = bd.on_click(move |_e, window, cx| dismiss(window, cx));
    }
    bd
}

/// Full-window dimmed backdrop that optionally invokes `on_dismiss` when clicked outside `child`.
pub fn backdrop_dismissable(
    child: impl IntoElement,
    depth: usize,
    on_dismiss: Option<DismissFn>,
) -> gpui::Stateful<gpui::Div> {
    backdrop_dismissable_with(
        ("modal-backdrop", depth),
        scrim_alpha(depth),
        None,
        on_dismiss,
        child,
    )
}

/// [`backdrop`] with `under` drawn on the scrim and below the dialog: the order is scrim,
/// `under`, dialog. A highlight around a pane (`under`, placed absolutely in window coordinates)
/// so never crosses the dialog's title, text or buttons (rc.5 on-screen check).
pub fn backdrop_over(
    under: Option<AnyElement>,
    child: impl IntoElement,
    depth: usize,
) -> gpui::Stateful<gpui::Div> {
    let mut d = scrim(depth);
    if let Some(u) = under {
        d = d.child(u);
    }
    // A wrapper that may not be wider than the window: the dialog frame's own `max_w_full`
    // resolves against it (the dialog views have no width of their own), so a dialog wider than
    // the window shrinks to it instead of running off both sides.
    d.child(motion::fade_in(
        ("modal-dialog-fade", depth),
        div().max_w_full().child(child),
    ))
}

/// The dimmed, input-swallowing full-window layer that centres what is put in it. The dimming is
/// its first child, so it can fade in (`motion::fade_in`) while the layer takes the mouse at
/// once.
fn scrim(depth: usize) -> gpui::Stateful<gpui::Div> {
    div()
        .id(("modal-backdrop", depth))
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .occlude()
        .child(motion::fade_in(
            ("modal-scrim-fade", depth),
            div().absolute().top_0().left_0().size_full().bg(gpui::hsla(
                0.0,
                0.0,
                0.0,
                scrim_alpha(depth),
            )),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stacked_dialog_gets_a_darker_scrim() {
        assert!(scrim_alpha(1) > scrim_alpha(0));
        assert!(scrim_alpha(2) >= scrim_alpha(1));
        assert!(scrim_alpha(50) <= 0.9, "never fully black");
    }

    #[test]
    fn dialog_keys() {
        assert_eq!(
            modal_key("escape", false, false, false),
            Some(ModalKey::Cancel)
        );
        assert_eq!(modal_key("tab", false, false, false), Some(ModalKey::Next));
        assert_eq!(modal_key("tab", true, false, false), Some(ModalKey::Prev));
        assert_eq!(
            modal_key("tab", false, true, false),
            None,
            "Ctrl+Tab is the app's tab switcher"
        );
        assert_eq!(modal_key("a", false, false, false), None);
    }

    #[test]
    fn max_height_for_uses_viewport_with_small_fallback() {
        assert!((max_height_for(1000.0) - 920.0).abs() < 0.01);
        assert!((max_height_for(600.0) - 552.0).abs() < 0.01);
        assert_eq!(max_height_for(0.0), 560.0);
        assert_eq!(max_height_for(50.0), 560.0);
    }

    #[test]
    fn backdrop_dismissable_with_and_footer_centered_construct_cleanly() {
        let _f = dialog_footer_centered();
        let _b1 = backdrop_dismissable_with("test-bd", 0.25, Some(px(48.0)), None, div());
        let _b2 = backdrop_dismissable_with(
            ("test-bd", 1usize),
            0.5,
            None,
            Some(Rc::new(|_, _| {})),
            div(),
        );
    }
}

/// Paint order of [`backdrop_over`], checked by where a click lands (gpui test-support: Linux
/// and macOS only, like the tests of `ui/widgets.rs`).
#[cfg(all(test, not(windows)))]
mod layer_tests {
    use super::*;
    use gpui::{
        Context, MouseButton, Render, TestAppContext, VisualTestContext, Window, point, size,
    };
    use std::cell::Cell;
    use std::rc::Rc;

    struct Host {
        ring_hit: Rc<Cell<bool>>,
        dialog_hit: Rc<Cell<bool>>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let (r, d) = (self.ring_hit.clone(), self.dialog_hit.clone());
            // A ring over the whole window, as the pane's highlight is when the pane fills it.
            let ring = div()
                .id("ring")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_mouse_down(MouseButton::Left, move |_, _, _| r.set(true))
                .into_any_element();
            let dialog = div()
                .id("dialog")
                .w(px(200.0))
                .h(px(100.0))
                .occlude()
                .on_mouse_down(MouseButton::Left, move |_, _, _| d.set(true));
            div()
                .size_full()
                .relative()
                .child(backdrop_over(Some(ring), dialog, 0))
        }
    }

    /// rc.5 on-screen check: the highlighted ring of the pane a window dialog asks for was drawn
    /// over the dialog, crossing its title and buttons. It must be under the dialog.
    #[gpui::test]
    fn the_ring_is_drawn_under_the_dialog(cx: &mut TestAppContext) {
        let ring_hit = Rc::new(Cell::new(false));
        let dialog_hit = Rc::new(Cell::new(false));
        let (rh, dh) = (ring_hit.clone(), dialog_hit.clone());
        let (_, cx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| Host {
            ring_hit: rh,
            dialog_hit: dh,
        });
        cx.simulate_resize(size(px(600.0), px(400.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        // The middle of the window: inside the dialog and inside the ring.
        cx.simulate_click(point(px(300.0), px(200.0)), gpui::Modifiers::none());
        assert!(dialog_hit.get(), "the dialog is on top");
        assert!(!ring_hit.get(), "the ring is drawn over the dialog");
        // Outside the dialog the ring is still there (drawn on the scrim).
        cx.simulate_click(point(px(20.0), px(20.0)), gpui::Modifiers::none());
        assert!(ring_hit.get(), "the ring is drawn at all");
    }

    /// A dialog shaped like the frame (a title that keeps its height, the body under it) in a box
    /// 200 high: the body holds far more text than fits.
    struct Short;

    impl Render for Short {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let lines = (0..30)
                .map(|i| {
                    div()
                        .h(px(20.0))
                        .child(format!("line {i}"))
                        .into_any_element()
                })
                .collect();
            let actions = div().h(px(30.0)).child("Yes").into_any_element();
            div().size_full().child(
                div()
                    .flex()
                    .flex_col()
                    .h(px(200.0))
                    .child(
                        div()
                            .debug_selector(|| "short-title".to_string())
                            .flex_none()
                            .h(px(40.0))
                            .child("Title"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .child(fitted_body(div(), "short-scroll", lines, Some(actions))),
                    ),
            )
        }
    }

    /// rc.5 on-screen check: at a small window the host-key question ran past the bottom of the
    /// window and squeezed the dialog's title. The text scrolls now; the title keeps its height and
    /// the buttons stay inside the box.
    #[gpui::test]
    fn a_tall_question_scrolls_and_keeps_its_buttons_in_view(cx: &mut TestAppContext) {
        let (_, cx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| Short);
        cx.simulate_resize(size(px(400.0), px(400.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let title = cx.debug_bounds("short-title").expect("title laid out");
        let scroll = cx
            .debug_bounds("fitted-body-scroll")
            .expect("scroll laid out");
        let actions = cx
            .debug_bounds("fitted-body-actions")
            .expect("actions laid out");
        assert_eq!(title.size.height, px(40.0), "the title is not squeezed");
        assert!(
            actions.bottom() <= px(200.5),
            "buttons cut off: {actions:?}"
        );
        assert!(
            actions.size.height >= px(30.0),
            "buttons squeezed: {actions:?}"
        );
        assert!(
            scroll.bottom() <= actions.top() + px(0.5),
            "text over the buttons"
        );
        assert!(scroll.size.height < px(600.0), "the text did not give way");
    }

    struct TopAlignedBackdropHost {
        dismissed: Rc<Cell<usize>>,
        card_hits: Rc<Cell<usize>>,
    }

    impl Render for TopAlignedBackdropHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let dismissed = self.dismissed.clone();
            let card_hits = self.card_hits.clone();
            let card = div()
                .id("test-pal-card")
                .w(px(200.0))
                .h(px(120.0))
                .on_mouse_down(MouseButton::Left, move |_, _, _| {
                    card_hits.set(card_hits.get() + 1);
                });
            div()
                .size_full()
                .relative()
                .child(backdrop_dismissable_with(
                    "test-pal",
                    0.25,
                    Some(px(70.0)),
                    Some(Rc::new(move |_, _| {
                        dismissed.set(dismissed.get() + 1);
                    })),
                    card,
                ))
        }
    }

    #[gpui::test]
    fn backdrop_dismissable_with_top_offset_dismisses_outside_and_not_inside_card(
        cx: &mut TestAppContext,
    ) {
        let dismissed = Rc::new(Cell::new(0));
        let card_hits = Rc::new(Cell::new(0));
        let (d, c) = (dismissed.clone(), card_hits.clone());
        let (_, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|_, _| TopAlignedBackdropHost {
                dismissed: d,
                card_hits: c,
            });
        cx.simulate_resize(size(px(600.0), px(400.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        // Inside the card (x in [200, 400], y in [70, 190]): must NOT dismiss.
        cx.simulate_click(point(px(300.0), px(120.0)), gpui::Modifiers::none());
        assert_eq!(card_hits.get(), 1, "click reached card");
        assert_eq!(dismissed.get(), 0, "click inside card must not dismiss");

        // In the top 70px margin above the card: MUST dismiss.
        cx.simulate_click(point(px(300.0), px(30.0)), gpui::Modifiers::none());
        assert_eq!(dismissed.get(), 1, "click in top margin must dismiss");

        // Outside the card to the left: MUST dismiss.
        cx.simulate_click(point(px(40.0), px(120.0)), gpui::Modifiers::none());
        assert_eq!(dismissed.get(), 2, "click outside card must dismiss");
    }
}
