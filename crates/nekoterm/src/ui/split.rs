//! Resizable split between sidebar and content.

use crate::ui::palette::{Palette, hsla};
use gpui::{
    App, AppContext, Context, FocusHandle, InteractiveElement, IntoElement, MouseButton, Render,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use std::rc::Rc;

/// Least width the content area keeps.
pub const MIN_CONTENT: f32 = 200.0;
pub const NUDGE: f32 = 16.0;
pub const GRIP_WIDTH: f32 = 5.0;

/// Keep a sidebar width inside `[min, max_fraction * window]` and leave the content at least
/// [`MIN_CONTENT`] px (the content limit wins over `min` in a tiny window).
pub fn clamp_sidebar(width: f32, window_width: f32, min: f32, max_fraction: f32) -> f32 {
    let by_content = (window_width - MIN_CONTENT - GRIP_WIDTH).max(0.0);
    let max = (window_width * max_fraction).min(by_content);
    if !width.is_finite() {
        return min.min(max);
    }
    width.min(max).max(min).min(by_content)
}

/// Payload of the drag (no data: only the pointer position matters).
#[derive(Clone, Copy)]
struct SplitDrag;

struct DragGhost;
impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// The grip between sidebar and content. While dragged it reports the pointer's absolute x;
/// `on_end` fires on release. Focusable: Left / Right call `on_nudge(-16 / +16)`.
pub fn splitter_handle(
    id: &'static str,
    p: &Palette,
    focus: &FocusHandle,
    on_drag: impl Fn(f32, &mut Window, &mut App) + 'static,
    on_end: impl Fn(&mut Window, &mut App) + 'static,
    on_nudge: impl Fn(f32, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let p = *p;
    let end = Rc::new(on_end);
    let end2 = end.clone();
    div()
        .id(id)
        .flex_none()
        .w(px(GRIP_WIDTH))
        .h_full()
        .cursor_col_resize()
        .bg(hsla(p.border))
        .hover(move |s| s.bg(hsla(p.accent)))
        .focus(move |s| s.bg(hsla(p.focus_ring)))
        .track_focus(focus)
        .tab_stop(true)
        .on_drag(SplitDrag, |_, _, _, cx| cx.new(|_| DragGhost))
        .on_drag_move::<SplitDrag>(move |ev, w, cx| on_drag(f32::from(ev.event.position.x), w, cx))
        .on_mouse_up(MouseButton::Left, move |_, w, cx| end(w, cx))
        .on_mouse_up_out(MouseButton::Left, move |_, w, cx| end2(w, cx))
        .on_key_down(move |ev, w, cx| match ev.keystroke.key.as_str() {
            "left" => {
                on_nudge(-NUDGE, w, cx);
                cx.stop_propagation();
            }
            "right" => {
                on_nudge(NUDGE, w, cx);
                cx.stop_propagation();
            }
            _ => {}
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_stays_between_the_minimum_and_the_fraction() {
        assert_eq!(clamp_sidebar(300.0, 1000.0, 160.0, 0.5), 300.0);
        assert_eq!(clamp_sidebar(50.0, 1000.0, 160.0, 0.5), 160.0);
        assert_eq!(clamp_sidebar(900.0, 1000.0, 160.0, 0.5), 500.0);
    }

    #[test]
    fn content_always_keeps_two_hundred_pixels() {
        let w = clamp_sidebar(900.0, 600.0, 160.0, 0.9);
        assert!(600.0 - w - GRIP_WIDTH >= MIN_CONTENT);
        let w = clamp_sidebar(300.0, 300.0, 160.0, 0.5);
        assert!((0.0..=100.0).contains(&w));
        assert!(clamp_sidebar(f32::NAN, 1000.0, 160.0, 0.5) >= 0.0);
    }
}
