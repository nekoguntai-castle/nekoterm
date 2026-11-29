//! Modal dialog chrome: backdrop, frame, title, footer. A dialog is any entity that
//! renders through [`modal_frame`]; the root keeps the stack (see `focus::FocusState`)
//! and traps Tab inside the topmost one.

use crate::ui::palette::{Palette, hsla};
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, SharedString, Styled, div, px,
};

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

static MAX_HEIGHT_BITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Tallest a dialog may be (the root sets it from the window height on every render; a
/// percentage `max_h` does not resolve through the dialog entities' own root elements).
pub fn set_max_height(px_height: f32) {
    MAX_HEIGHT_BITS.store(px_height.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

/// The value `set_max_height` last stored, 0 when none (the sweep test puts it back).
#[cfg(test)]
pub(crate) fn raw_max_height() -> f32 {
    f32::from_bits(MAX_HEIGHT_BITS.load(std::sync::atomic::Ordering::Relaxed))
}

fn max_height() -> f32 {
    let v = f32::from_bits(MAX_HEIGHT_BITS.load(std::sync::atomic::Ordering::Relaxed));
    if v >= 100.0 { v } else { 560.0 }
}

/// The dialog box. `body` fills the middle; `footer` holds the buttons.
pub fn modal_frame(
    p: &Palette,
    title: impl Into<SharedString>,
    width: f32,
    body: AnyElement,
    footer: Option<AnyElement>,
) -> gpui::Div {
    let mut frame = div()
        .flex()
        .flex_col()
        .w(px(width))
        .max_w_full()
        .max_h(px(max_height()))
        .bg(hsla(p.raised))
        .border_1()
        .border_color(hsla(p.border))
        .rounded(px(8.0))
        .shadow_lg()
        .text_color(hsla(p.text))
        .text_size(px(13.0))
        .child(
            div()
                .px(px(16.0))
                .py(px(10.0))
                .border_b_1()
                .border_color(hsla(p.border))
                .text_size(px(15.0))
                .child(title.into()),
        )
        .child(
            div()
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

/// How dark the scrim behind a dialog is. `depth` counts the dialogs already open below it: a
/// dialog stacked over another gets a darker one, so the dialog under it stops competing.
pub fn scrim_alpha(depth: usize) -> f32 {
    (0.5 + 0.2 * depth.min(2) as f32).min(0.85)
}

/// Full-window dimmed backdrop that centres its child and swallows mouse input.
pub fn backdrop(child: impl IntoElement, depth: usize) -> gpui::Stateful<gpui::Div> {
    div()
        .id("modal-backdrop")
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .bg(gpui::hsla(0.0, 0.0, 0.0, scrim_alpha(depth)))
        .flex()
        .items_center()
        .justify_center()
        .occlude()
        // A wrapper that may not be wider than the window: the dialog frame's own `max_w_full`
        // resolves against it (the dialog views have no width of their own), so a dialog wider than
        // the window shrinks to it instead of running off both sides.
        .child(div().max_w_full().child(child))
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
}
