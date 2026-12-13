//! A colour picker: a saturation/value square (white to the pure hue across, transparent to black
//! down) over a hue strip. Click or drag in either. Stateless like `slider`: the owner keeps the
//! `Hsv` and gets every new one through `on_change`. Typing a value (a hex field) and swatches are
//! the owner's: this is only the gradient part.
//!
//! gpui gradients have two stops, so the hue strip is six side-by-side segments (red, yellow,
//! green, cyan, blue, magenta, back to red).

use crate::ui::hsv::Hsv;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::R_CONTROL;
use gpui::{
    App, Bounds, Div, ElementId, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, ParentElement, Pixels, Point, Styled, Window, canvas, div, linear_color_stop,
    linear_gradient, px,
};
use std::cell::Cell;
use std::rc::Rc;

pub const WIDTH: f32 = 220.0;
pub const SQUARE_HEIGHT: f32 = 120.0;
pub const STRIP_HEIGHT: f32 = 14.0;
const MARK: f32 = 10.0;

fn fraction(x: f32, start: f32, len: f32) -> f32 {
    if !len.is_finite() || len <= 0.0 || x.is_nan() {
        return 0.0;
    }
    ((x - start) / len).clamp(0.0, 1.0)
}

/// Saturation and value for a pointer at `(x, y)` in a square at `origin` of `size`: saturation
/// grows to the right, value grows upwards. Outside the square clamps to its edge.
pub fn sv_at(x: f32, y: f32, origin: (f32, f32), size: (f32, f32)) -> (f32, f32) {
    let s = fraction(x, origin.0, size.0);
    let v = 1.0 - fraction(y, origin.1, size.1);
    (s, v)
}

/// The hue (0 to 360, the right end reads as just under 360) for a pointer at `x` on a strip
/// starting at `left`, `width` wide.
pub fn hue_at(x: f32, left: f32, width: f32) -> f32 {
    (fraction(x, left, width) * 360.0).min(359.9)
}

type Track = Rc<Cell<Option<Bounds<Pixels>>>>;

fn tracked(track: &Track) -> impl IntoElement {
    let t = track.clone();
    canvas(move |b, _, _| t.set(Some(b)), |_, _, _, _| {})
        .absolute()
        .size_full()
}

fn sv_of(track: &Track, pos: Point<Pixels>, hue: f32) -> Option<Hsv> {
    track.get().map(|b| {
        let (s, v) = sv_at(
            f32::from(pos.x),
            f32::from(pos.y),
            (f32::from(b.origin.x), f32::from(b.origin.y)),
            (f32::from(b.size.width), f32::from(b.size.height)),
        );
        Hsv::new(hue, s, v)
    })
}

fn hue_of(track: &Track, pos: Point<Pixels>, cur: Hsv) -> Option<Hsv> {
    track.get().map(|b| {
        Hsv::new(
            hue_at(
                f32::from(pos.x),
                f32::from(b.origin.x),
                f32::from(b.size.width),
            ),
            cur.s,
            cur.v,
        )
    })
}

/// The ring that marks the chosen point.
fn marker(left: f32, top: f32, p: &Palette) -> Div {
    div()
        .absolute()
        .left(px(left - MARK / 2.0))
        .top(px(top - MARK / 2.0))
        .size(px(MARK))
        .rounded_full()
        .border_2()
        .border_color(gpui::white())
        .child(
            div()
                .size_full()
                .rounded_full()
                .border_1()
                .border_color(hsla(p.border)),
        )
}

/// The square and the strip, one under the other, `WIDTH` wide. `id` prefixes the element ids.
pub fn color_picker(
    id: &str,
    value: Hsv,
    p: &Palette,
    on_change: impl Fn(Hsv, &mut Window, &mut App) + Clone + 'static,
) -> Div {
    let value = Hsv::new(value.h, value.s, value.v);
    let sq: Track = Rc::new(Cell::new(None));
    let strip: Track = Rc::new(Cell::new(None));
    let hue = value.h;

    let (sq_down, sq_move) = (sq.clone(), sq.clone());
    let (c_down, c_move) = (on_change.clone(), on_change.clone());
    let square = div()
        .id(ElementId::Name(format!("{id}-square").into()))
        .relative()
        .w(px(WIDTH))
        .h(px(SQUARE_HEIGHT))
        .flex_none()
        .rounded(px(R_CONTROL))
        .border_1()
        .border_color(hsla(p.border))
        .cursor_crosshair()
        .child(tracked(&sq))
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(px(R_CONTROL))
                .bg(linear_gradient(
                    90.0,
                    linear_color_stop(gpui::white(), 0.0),
                    linear_color_stop(hsla(value.pure_hue()), 1.0),
                )),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(px(R_CONTROL))
                .bg(linear_gradient(
                    180.0,
                    linear_color_stop(gpui::transparent_black(), 0.0),
                    linear_color_stop(gpui::black(), 1.0),
                )),
        )
        .child(marker(value.s * WIDTH, (1.0 - value.v) * SQUARE_HEIGHT, p))
        .on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, w, cx| {
            if let Some(v) = sv_of(&sq_down, e.position, hue) {
                c_down(v, w, cx);
            }
            cx.stop_propagation();
        })
        .on_mouse_move(move |e: &MouseMoveEvent, w, cx| {
            if e.pressed_button == Some(MouseButton::Left)
                && let Some(v) = sv_of(&sq_move, e.position, hue)
            {
                c_move(v, w, cx);
            }
        });

    let (st_down, st_move) = (strip.clone(), strip.clone());
    let (h_down, h_move) = (on_change.clone(), on_change);
    let mut bands = div().absolute().inset_0().flex().flex_row();
    for i in 0..6 {
        let from = Hsv::new(60.0 * i as f32, 1.0, 1.0).to_rgb();
        let to = Hsv::new(60.0 * (i + 1) as f32, 1.0, 1.0).to_rgb();
        bands = bands.child(div().flex_1().h_full().bg(linear_gradient(
            90.0,
            linear_color_stop(hsla(from), 0.0),
            linear_color_stop(hsla(to), 1.0),
        )));
    }
    let hue_strip = div()
        .id(ElementId::Name(format!("{id}-hue").into()))
        .relative()
        .w(px(WIDTH))
        .h(px(STRIP_HEIGHT))
        .flex_none()
        .rounded(px(R_CONTROL))
        .overflow_hidden()
        .border_1()
        .border_color(hsla(p.border))
        .cursor_pointer()
        .child(tracked(&strip))
        .child(bands)
        .child(
            div()
                .absolute()
                .left(px((value.h / 360.0 * WIDTH - 2.0).clamp(0.0, WIDTH - 4.0)))
                .top_0()
                .bottom_0()
                .w(px(4.0))
                .rounded(px(1.0))
                .border_1()
                .border_color(gpui::white()),
        )
        .on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, w, cx| {
            if let Some(v) = hue_of(&st_down, e.position, value) {
                h_down(v, w, cx);
            }
            cx.stop_propagation();
        })
        .on_mouse_move(move |e: &MouseMoveEvent, w, cx| {
            if e.pressed_button == Some(MouseButton::Left)
                && let Some(v) = hue_of(&st_move, e.position, value)
            {
                h_move(v, w, cx);
            }
        });

    div()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(6.0))
        .child(square)
        .child(hue_strip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_square_maps_right_to_saturation_and_up_to_value() {
        let o = (100.0, 50.0);
        let sz = (200.0, 100.0);
        assert_eq!(sv_at(100.0, 50.0, o, sz), (0.0, 1.0), "top left: white");
        assert_eq!(
            sv_at(300.0, 50.0, o, sz),
            (1.0, 1.0),
            "top right: the pure hue"
        );
        assert_eq!(sv_at(300.0, 150.0, o, sz), (1.0, 0.0), "bottom: black");
        assert_eq!(sv_at(200.0, 100.0, o, sz), (0.5, 0.5));
        // Outside clamps; a broken square gives the edge, not a NaN.
        assert_eq!(sv_at(-10.0, 900.0, o, sz), (0.0, 0.0));
        assert_eq!(sv_at(10.0, 10.0, o, (0.0, f32::NAN)), (0.0, 1.0));
        assert_eq!(sv_at(f32::NAN, f32::NAN, o, sz), (0.0, 1.0));
    }

    #[test]
    fn the_strip_maps_across_to_hue() {
        assert_eq!(hue_at(0.0, 0.0, 360.0), 0.0);
        assert_eq!(hue_at(180.0, 0.0, 360.0), 180.0);
        assert!(
            hue_at(360.0, 0.0, 360.0) < 360.0,
            "the right end is not red again"
        );
        assert_eq!(hue_at(-5.0, 0.0, 360.0), 0.0);
        assert_eq!(hue_at(110.0, 10.0, 200.0), 180.0);
        assert_eq!(hue_at(5.0, 0.0, 0.0), 0.0);
    }
}
