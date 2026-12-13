//! The splitter: one grip used between the sidebar and the content and between tiled panes.

use crate::ui::palette::{Palette, hsla};
use crate::ui::panes::Axis;
use gpui::{
    App, AppContext, Context, Div, ElementId, FocusHandle, InteractiveElement, IntoElement,
    MouseButton, Render, Stateful, StatefulInteractiveElement, Styled, Window, div, px,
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

/// Payload of the drag: which handle started it. Every handle listens for drag moves of this
/// type, so each one ignores a drag that is not its own.
#[derive(Clone, Copy)]
struct SplitDrag(u64);

struct DragGhost;
impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// The one grip used between the sidebar and the content and between tiled panes.
///
/// `axis` is the axis the children sit along: `Horizontal` gives a vertical bar (children side by
/// side, dragged left and right), `Vertical` a horizontal bar. `drag_id` tells simultaneous
/// handles apart. While dragged it reports the pointer's position along the axis in window
/// coordinates; `on_end` fires on release. With a focus handle it is a tab stop and the arrow keys
/// along the axis call `on_nudge(-16 / +16)`. The caller may position it (`.absolute()`) and size
/// its length.
#[allow(clippy::too_many_arguments)]
pub fn splitter_handle(
    id: impl Into<ElementId>,
    axis: Axis,
    drag_id: u64,
    p: &Palette,
    focus: Option<&FocusHandle>,
    on_drag: impl Fn(f32, &mut Window, &mut App) + 'static,
    on_end: impl Fn(&mut Window, &mut App) + 'static,
    on_nudge: impl Fn(f32, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let p = *p;
    let end = Rc::new(on_end);
    let end2 = end.clone();
    let (back, fwd) = match axis {
        Axis::Horizontal => ("left", "right"),
        Axis::Vertical => ("up", "down"),
    };
    let mut d = div()
        .id(id)
        .flex_none()
        .bg(hsla(p.border))
        .hover(move |s| s.bg(hsla(p.accent)))
        .on_drag(SplitDrag(drag_id), |_, _, _, cx| cx.new(|_| DragGhost))
        .on_drag_move::<SplitDrag>(move |ev, w, cx| {
            if ev.drag(cx).0 != drag_id {
                return;
            }
            let pos = match axis {
                Axis::Horizontal => ev.event.position.x,
                Axis::Vertical => ev.event.position.y,
            };
            on_drag(f32::from(pos), w, cx)
        })
        .on_mouse_up(MouseButton::Left, move |_, w, cx| end(w, cx))
        .on_mouse_up_out(MouseButton::Left, move |_, w, cx| end2(w, cx))
        .on_key_down(move |ev, w, cx| {
            let k = ev.keystroke.key.as_str();
            if k == back {
                on_nudge(-NUDGE, w, cx);
                cx.stop_propagation();
            } else if k == fwd {
                on_nudge(NUDGE, w, cx);
                cx.stop_propagation();
            }
        });
    d = match axis {
        Axis::Horizontal => d.w(px(GRIP_WIDTH)).h_full().cursor_col_resize(),
        Axis::Vertical => d.h(px(GRIP_WIDTH)).w_full().cursor_row_resize(),
    };
    if let Some(f) = focus {
        d = d
            // Like every focus ring: only after keyboard use (`Palette::focus_visible`).
            .focus(move |s| {
                if p.focus_visible {
                    s.bg(hsla(p.focus_ring))
                } else {
                    s
                }
            })
            .track_focus(f)
            .tab_stop(true);
    }
    d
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
