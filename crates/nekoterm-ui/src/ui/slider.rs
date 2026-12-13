//! A horizontal slider: click or drag along the track, or use the arrow keys (Shift for ten
//! steps, Home and End for the ends) when it has the keyboard. Stateless: the owner keeps the
//! value and gets every new one through `on_change`.

use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::R_CONTROL;
use gpui::{
    App, Bounds, ElementId, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Styled, Window, canvas, div, px,
};
use std::cell::Cell;
use std::rc::Rc;

pub const WIDTH: f32 = 220.0;
const HEIGHT: f32 = 22.0;
const THUMB: f32 = 14.0;

/// The value for a pointer at `x` on a track that starts at `left` and is `width` wide: snapped to
/// `step`, kept between `min` and `max`.
pub fn value_at(x: f32, left: f32, width: f32, min: f32, max: f32, step: f32) -> f32 {
    if width.is_nan() || width <= 0.0 || max.is_nan() || max <= min {
        return min;
    }
    let ratio = ((x - left) / width).clamp(0.0, 1.0);
    snap(min + ratio * (max - min), min, max, step)
}

/// `v` rounded to a multiple of `step` from `min`, and kept in range.
pub fn snap(v: f32, min: f32, max: f32, step: f32) -> f32 {
    let s = if step > 0.0 { step } else { 1.0 };
    (min + ((v - min) / s).round() * s).clamp(min, max)
}

/// Where the thumb sits, 0 to 1.
pub fn fraction(v: f32, min: f32, max: f32) -> f32 {
    if max > min {
        ((v - min) / (max - min)).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// The value after a key: arrows step (Shift: ten), Home and End go to the ends. `None` for any
/// other key.
pub fn after_key(key: &str, shift: bool, v: f32, min: f32, max: f32, step: f32) -> Option<f32> {
    let n = if shift { 10.0 } else { 1.0 } * step;
    let next = match key {
        "left" | "down" => v - n,
        "right" | "up" => v + n,
        "home" => min,
        "end" => max,
        _ => return None,
    };
    Some(snap(next, min, max, step))
}

#[allow(clippy::too_many_arguments)]
pub fn slider(
    id: impl Into<ElementId>,
    value: f32,
    min: f32,
    max: f32,
    step: f32,
    enabled: bool,
    p: &Palette,
    on_change: impl Fn(f32, &mut Window, &mut App) + Clone + 'static,
) -> impl IntoElement {
    let p = *p;
    let track: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
    let frac = fraction(value, min, max);
    let (t_down, t_move, t_cap) = (track.clone(), track.clone(), track.clone());
    let (c_down, c_move, c_key) = (on_change.clone(), on_change.clone(), on_change);
    let pick = move |t: &Rc<Cell<Option<Bounds<Pixels>>>>, x: Pixels| {
        t.get().map(|b| {
            value_at(
                f32::from(x),
                f32::from(b.origin.x),
                f32::from(b.size.width),
                min,
                max,
                step,
            )
        })
    };
    let mut el = div()
        .id(id)
        .relative()
        .w(px(WIDTH))
        .h(px(HEIGHT))
        .flex_none()
        .rounded(px(R_CONTROL))
        .border_1()
        .border_color(gpui::transparent_black())
        .child(
            canvas(move |b, _, _| t_cap.set(Some(b)), |_, _, _, _| {})
                .absolute()
                .size_full(),
        )
        // The track and its filled part.
        .child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(HEIGHT / 2.0 - 2.0))
                .h(px(4.0))
                .rounded(px(2.0))
                .bg(hsla(p.input_bg))
                .border_1()
                .border_color(hsla(p.border)),
        )
        .child(
            div()
                .absolute()
                .left_0()
                .w(px(WIDTH * frac))
                .top(px(HEIGHT / 2.0 - 2.0))
                .h(px(4.0))
                .rounded(px(2.0))
                .bg(hsla(if enabled { p.accent } else { p.text_dim })),
        )
        .child(
            div()
                .absolute()
                .left(px((WIDTH - THUMB) * frac))
                .top(px((HEIGHT - THUMB) / 2.0))
                .size(px(THUMB))
                .rounded_full()
                .bg(hsla(if enabled { p.accent } else { p.text_dim }))
                .border_1()
                .border_color(hsla(p.panel)),
        );
    if enabled {
        let ring = hsla(p.focus_ring);
        let show_ring = p.focus_visible;
        el = el
            .tab_index(0)
            .cursor_pointer()
            // Like every focus ring: only after keyboard use (`Palette::focus_visible`).
            .focus(move |s| if show_ring { s.border_color(ring) } else { s })
            .on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, w, cx| {
                if let Some(v) = pick(&t_down, e.position.x) {
                    c_down(v, w, cx);
                }
                cx.stop_propagation();
            })
            .on_mouse_move(move |e: &MouseMoveEvent, w, cx| {
                if e.pressed_button == Some(MouseButton::Left)
                    && let Some(v) = pick(&t_move, e.position.x)
                {
                    c_move(v, w, cx);
                }
            })
            .on_key_down(move |e: &KeyDownEvent, w, cx| {
                if let Some(v) = after_key(
                    &e.keystroke.key,
                    e.keystroke.modifiers.shift,
                    value,
                    min,
                    max,
                    step,
                ) {
                    c_key(v, w, cx);
                    cx.stop_propagation();
                }
            });
    } else {
        el = el.opacity(0.5);
    }
    el
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pointer_maps_to_a_snapped_value_in_range() {
        // 200 wide track starting at x=100, 30 to 100 in steps of 1.
        assert_eq!(value_at(100.0, 100.0, 200.0, 30.0, 100.0, 1.0), 30.0);
        assert_eq!(value_at(300.0, 100.0, 200.0, 30.0, 100.0, 1.0), 100.0);
        assert_eq!(value_at(200.0, 100.0, 200.0, 30.0, 100.0, 1.0), 65.0);
        // Outside the track clamps.
        assert_eq!(value_at(-50.0, 100.0, 200.0, 30.0, 100.0, 1.0), 30.0);
        assert_eq!(value_at(900.0, 100.0, 200.0, 30.0, 100.0, 1.0), 100.0);
        // Steps of 5.
        assert_eq!(value_at(213.0, 100.0, 200.0, 30.0, 100.0, 5.0), 70.0);
        // A broken track gives the minimum rather than a NaN.
        assert_eq!(value_at(10.0, 0.0, 0.0, 0.0, 100.0, 1.0), 0.0);
        assert_eq!(value_at(10.0, 0.0, 100.0, 5.0, 5.0, 1.0), 5.0);
    }

    #[test]
    fn the_thumb_fraction_is_clamped() {
        assert_eq!(fraction(30.0, 30.0, 100.0), 0.0);
        assert_eq!(fraction(100.0, 30.0, 100.0), 1.0);
        assert_eq!(fraction(500.0, 30.0, 100.0), 1.0);
        assert_eq!(fraction(65.0, 30.0, 100.0), 0.5);
        assert_eq!(fraction(1.0, 5.0, 5.0), 0.0);
    }

    #[test]
    fn keys_step_and_jump() {
        assert_eq!(after_key("left", false, 80.0, 30.0, 100.0, 1.0), Some(79.0));
        assert_eq!(
            after_key("right", false, 80.0, 30.0, 100.0, 1.0),
            Some(81.0)
        );
        assert_eq!(after_key("right", true, 80.0, 30.0, 100.0, 1.0), Some(90.0));
        assert_eq!(
            after_key("right", true, 95.0, 30.0, 100.0, 1.0),
            Some(100.0)
        );
        assert_eq!(after_key("home", false, 80.0, 30.0, 100.0, 1.0), Some(30.0));
        assert_eq!(after_key("end", false, 80.0, 30.0, 100.0, 1.0), Some(100.0));
        assert_eq!(after_key("left", false, 30.0, 30.0, 100.0, 1.0), Some(30.0));
        assert_eq!(after_key("a", false, 80.0, 30.0, 100.0, 1.0), None);
        assert_eq!(after_key("tab", false, 80.0, 30.0, 100.0, 1.0), None);
    }
}
