//! A vertical scroll area with a drawn scrollbar thumb.

use crate::ui::list::thumb_overlay;
use crate::ui::palette::Palette;
use gpui::{
    Bounds, Div, ElementId, InteractiveElement, ParentElement, Pixels, ScrollHandle, Stateful,
    StatefulInteractiveElement, Styled, div,
};

/// Vertical scroll container tracked by `handle`. Add children to it as usual; the thumb is
/// painted on top (read from the handle at paint time, so it follows wheel scrolling
/// without the owning view re-rendering). Give it a bounded height (`flex_1().min_h_0()` or
/// `h(..)`), or it grows with its content and never scrolls.
pub fn scroll_container(
    id: impl Into<ElementId>,
    handle: &ScrollHandle,
    palette: &Palette,
) -> Stateful<Div> {
    let h = handle.clone();
    div()
        .id(id)
        .relative()
        .overflow_y_scroll()
        .track_scroll(handle)
        .child(thumb_overlay(*palette, move || {
            let max = f32::from(h.max_offset().height);
            let vb = h.bounds();
            // The content height is the viewport plus what can scroll.
            Some((vb, f32::from(vb.size.height) + max, f32::from(h.offset().y)))
        }))
}

/// Scroll just enough to bring `child` (window coordinates) fully into the viewport.
pub fn ensure_visible(handle: &ScrollHandle, child: Bounds<Pixels>) {
    let vb = handle.bounds();
    let mut off = handle.offset();
    if child.top() < vb.top() {
        off.y += vb.top() - child.top();
    } else if child.bottom() > vb.bottom() {
        off.y -= child.bottom() - vb.bottom();
    } else {
        return;
    }
    handle.set_offset(off);
}

/// Draw another frame after this one. For a scroll made while the frame is being drawn (a
/// canvas's prepaint): `Window::refresh` does nothing while drawing, so such a scroll only showed
/// at the next redraw for some other reason. A row with no blinking cursor (a fold header of the
/// bookmark editor) stayed out of view until the next key (rc.4 on-screen item 16).
pub fn redraw_after_this_frame(window: &gpui::Window) {
    window.on_next_frame(|window, _| window.refresh());
}

/// Pure version of the scroll arithmetic: the new offset that shows `[top, bottom)`.
pub fn offset_to_show(
    offset: f32,
    viewport_top: f32,
    viewport_bottom: f32,
    top: f32,
    bottom: f32,
) -> f32 {
    if top < viewport_top {
        offset + (viewport_top - top)
    } else if bottom > viewport_bottom {
        offset - (bottom - viewport_bottom)
    } else {
        offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::list::thumb_geometry;

    #[test]
    fn showing_a_child_scrolls_the_minimum() {
        assert_eq!(offset_to_show(0.0, 100.0, 300.0, 150.0, 180.0), 0.0);
        assert_eq!(offset_to_show(0.0, 100.0, 300.0, 280.0, 340.0), -40.0);
        assert_eq!(offset_to_show(-50.0, 100.0, 300.0, 60.0, 90.0), -10.0);
    }

    #[test]
    fn thumb_uses_viewport_plus_scrollable_distance() {
        let (top, h) = thumb_geometry(200.0, 200.0 + 800.0, -400.0, 20.0).unwrap();
        assert!((h - 40.0).abs() < 0.01);
        assert!((top - 80.0).abs() < 0.01, "halfway down the track");
    }
}
