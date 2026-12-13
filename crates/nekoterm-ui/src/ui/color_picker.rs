//! A colour picker: a saturation/value square (white to the pure hue across, transparent to black
//! down) over a hue strip. Click or drag in either; a drag keeps going outside the control until
//! the button is released. Stateless like `slider` apart from the drag owner (`DragOwner`): the owner keeps the
//! `Hsv` and gets every new one through `on_change`. Typing a value (a hex field) and swatches are
//! the owner's: this is only the gradient part.
//!
//! gpui gradients have two stops, so the hue strip is six side-by-side segments (red, yellow,
//! green, cyan, blue, magenta, back to red).

use crate::ui::hsv::Hsv;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::R_CONTROL;
use gpui::{
    App, Bounds, DispatchPhase, Div, ElementId, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Styled, Window,
    canvas, div, linear_color_stop, linear_gradient, px,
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

/// Which control a press started in. A drag belongs to it until the button is released, wherever
/// the pointer goes: a press in the strip changes only the hue even when the pointer then moves
/// over the square.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Square,
    Strip,
}

/// The owner keeps one of these for as long as the picker is shown (the picker itself is built
/// anew on every draw), so a drag survives redraws.
pub type DragOwner = Rc<Cell<Option<Part>>>;

pub fn drag_owner() -> DragOwner {
    Rc::new(Cell::new(None))
}

/// The colour for a pointer at `(x, y)` while `part` owns the drag; `rect` is that part's
/// `(left, top, width, height)`. Outside the part clamps to its edge; the square keeps the hue,
/// the strip keeps saturation and value.
pub fn drag_value(part: Part, x: f32, y: f32, rect: (f32, f32, f32, f32), cur: Hsv) -> Hsv {
    match part {
        Part::Square => {
            let (s, v) = sv_at(x, y, (rect.0, rect.1), (rect.2, rect.3));
            Hsv::new(cur.h, s, v)
        }
        Part::Strip => Hsv::new(hue_at(x, rect.0, rect.2), cur.s, cur.v),
    }
}

type Track = Rc<Cell<Option<Bounds<Pixels>>>>;

fn tracked(track: &Track) -> impl IntoElement {
    let t = track.clone();
    canvas(move |b, _, _| t.set(Some(b)), |_, _, _, _| {})
        .absolute()
        .size_full()
}

fn value_in(track: &Track, part: Part, pos: Point<Pixels>, cur: Hsv) -> Option<Hsv> {
    track.get().map(|b| {
        drag_value(
            part,
            f32::from(pos.x),
            f32::from(pos.y),
            (
                f32::from(b.origin.x),
                f32::from(b.origin.y),
                f32::from(b.size.width),
                f32::from(b.size.height),
            ),
            cur,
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
/// `drag` is the owner's [`DragOwner`]: a press claims it, moves anywhere in the window follow it
/// (listened to at window level, so leaving the control does not stop the drag), the release
/// ends it.
pub fn color_picker(
    id: &str,
    value: Hsv,
    drag: &DragOwner,
    p: &Palette,
    on_change: impl Fn(Hsv, &mut Window, &mut App) + Clone + 'static,
) -> Div {
    let value = Hsv::new(value.h, value.s, value.v);
    let sq: Track = Rc::new(Cell::new(None));
    let strip: Track = Rc::new(Cell::new(None));

    let press = |part: Part, track: &Track| {
        let (track, drag, on_change) = (track.clone(), drag.clone(), on_change.clone());
        move |e: &MouseDownEvent, w: &mut Window, cx: &mut App| {
            drag.set(Some(part));
            if let Some(v) = value_in(&track, part, e.position, value) {
                on_change(v, w, cx);
            }
            cx.stop_propagation();
        }
    };
    let on_square = press(Part::Square, &sq);
    let on_strip = press(Part::Strip, &strip);

    // Window-level listeners, registered on every paint while the picker is shown.
    let follow = {
        let (sq, strip, drag, on_change) = (sq.clone(), strip.clone(), drag.clone(), on_change);
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                let up = drag.clone();
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, w, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let Some(part) = drag.get() else {
                        return;
                    };
                    if e.pressed_button != Some(MouseButton::Left) {
                        drag.set(None);
                        return;
                    }
                    let track = match part {
                        Part::Square => &sq,
                        Part::Strip => &strip,
                    };
                    if let Some(v) = value_in(track, part, e.position, value) {
                        on_change(v, w, cx);
                    }
                });
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, _| {
                    if phase == DispatchPhase::Bubble {
                        up.set(None);
                    }
                });
            },
        )
        .absolute()
        .size_0()
    };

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
        .on_mouse_down(MouseButton::Left, on_square);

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
        .on_mouse_down(MouseButton::Left, on_strip);

    div()
        .relative()
        .flex()
        .flex_col()
        .flex_none()
        .gap(px(6.0))
        .child(follow)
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

    #[test]
    fn a_drag_belongs_to_the_control_it_started_in() {
        let cur = Hsv::new(200.0, 0.4, 0.6);
        let square = (0.0, 0.0, 200.0, 100.0);
        let strip = (0.0, 110.0, 200.0, 14.0);
        // A strip drag that wanders over the square changes only the hue.
        let v = drag_value(Part::Strip, 50.0, 20.0, strip, cur);
        assert_eq!((v.s, v.v), (cur.s, cur.v));
        assert_eq!(v.h, 90.0);
        // A square drag below the square (over the strip) keeps the hue and clamps to the edge.
        let v = drag_value(Part::Square, 300.0, 120.0, square, cur);
        assert_eq!(v.h, cur.h);
        assert_eq!((v.s, v.v), (1.0, 0.0));
        // Far outside the window: still clamped, never NaN.
        let v = drag_value(Part::Strip, -1e6, 0.0, strip, cur);
        assert_eq!(v.h, 0.0);
        let owner = drag_owner();
        assert_eq!(owner.get(), None);
    }
}
