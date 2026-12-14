//! The splitter: one grip used between the sidebar and the content and between tiled panes.

use crate::ui::palette::{Palette, hsla, hsla_a};
use crate::ui::panes::Axis;
use gpui::{
    App, AppContext, Context, Div, ElementId, FocusHandle, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, Stateful, StatefulInteractiveElement, Styled, Window, div,
    px,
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

/// How a splitter shows at rest. Whatever the look, the strip is [`GRIP_WIDTH`] wide, takes the
/// pointer over its whole width and shows the accent line while pointed at (gpui drops hover
/// styles during a drag, so not while dragged, as before).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitLook {
    /// The old filled bar; the caller may paint over it (the docked panel's own divider does).
    Bare,
    /// A thin, mostly see-through line in the middle of an otherwise empty strip: between panes,
    /// and between the content and a docked panel. The backdrop shows through on both sides.
    Hairline,
    /// The edge of a side sheet (a sidebar), no line between: a faint light edge on the sheet's
    /// side and a soft shadow falling across the strip, so the sheet reads as lying on top even
    /// when it is exactly as see-through as the content. `sheet_before`: the sheet is on the left.
    SheetEdge { sheet_before: bool },
}

/// The colours of a splitter: see-through at rest, the solid accent while pointed at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeamColors {
    /// The strip's own fill: the window's ground, as the panes beside it draw it, so an empty strip
    /// is not a lighter band of bare backdrop between two see-through panes.
    pub ground: gpui::Hsla,
    /// The hairline.
    pub line: gpui::Hsla,
    /// A sheet's light edge.
    pub edge: gpui::Hsla,
    /// A sheet's shadow at its darkest (it fades to nothing across the strip).
    pub shadow: gpui::Hsla,
    /// Pointed at.
    pub active: gpui::Hsla,
}

/// The splitter colours for `p`: drawn from the theme's text colour at low alpha, so they sit on
/// any backdrop the window lets through (light lines on dark themes, dark lines on light ones).
pub fn seam_colors(p: &Palette) -> SeamColors {
    SeamColors {
        ground: hsla_a(p.bg, p.ground_alpha),
        line: hsla_a(p.text, if p.dark { 0.16 } else { 0.22 }),
        edge: hsla_a(p.text, if p.dark { 0.14 } else { 0.16 }),
        shadow: gpui::hsla(0.0, 0.0, 0.0, if p.dark { 0.34 } else { 0.12 }),
        active: hsla(p.accent),
    }
}

/// The line drawn while a splitter is pointed at: (start, width) across the strip.
const HOVER_LINE: (f32, f32) = ((GRIP_WIDTH - 3.0) / 2.0, 3.0);

/// Where a look's parts sit across the strip, as (start, width) in px from the strip's left (or
/// top) edge: the hairline, or a sheet's light edge then its shadow.
fn seam_parts(look: SplitLook) -> Vec<(f32, f32)> {
    match look {
        SplitLook::Bare => Vec::new(),
        SplitLook::Hairline => vec![((GRIP_WIDTH - 1.0) / 2.0, 1.0)],
        SplitLook::SheetEdge { sheet_before: true } => {
            vec![(0.0, 1.0), (1.0, GRIP_WIDTH - 1.0)]
        }
        SplitLook::SheetEdge {
            sheet_before: false,
        } => vec![(GRIP_WIDTH - 1.0, 1.0), (0.0, GRIP_WIDTH - 1.0)],
    }
}

/// The shadow's gradient angle (gpui follows CSS: 0 points up, 90 right, 180 down, 270 left; the
/// first stop is at the start): it runs from the sheet's side of the strip to the far side.
fn shadow_angle(axis: Axis, sheet_before: bool) -> f32 {
    match (axis, sheet_before) {
        (Axis::Horizontal, true) => 90.0,
        (Axis::Horizontal, false) => 270.0,
        (Axis::Vertical, true) => 180.0,
        (Axis::Vertical, false) => 0.0,
    }
}

/// Group name the strip's parts read the pointer through (each strip is its own group).
const SEAM_GROUP: &str = "nekoterm-splitter";

/// The parts of a look, as children of the strip.
fn seam_children(look: SplitLook, axis: Axis, p: &Palette) -> Vec<Div> {
    if look == SplitLook::Bare {
        return Vec::new();
    }
    let c = seam_colors(p);
    // One part: `start`/`width` across the strip, the strip's whole length along it.
    let part = |(start, width): (f32, f32)| {
        let d = div().absolute();
        match axis {
            Axis::Horizontal => d.top_0().bottom_0().left(px(start)).w(px(width)),
            Axis::Vertical => d.left_0().right_0().top(px(start)).h(px(width)),
        }
    };
    let parts = seam_parts(look);
    let mut out = Vec::new();
    match look {
        SplitLook::Bare => {}
        SplitLook::Hairline => out.push(part(parts[0]).bg(c.line)),
        SplitLook::SheetEdge { sheet_before } => {
            out.push(part(parts[0]).bg(c.edge));
            // The shadow is darkest at the sheet and gone at the far side of the strip.
            let clear = gpui::hsla(0.0, 0.0, 0.0, 0.0);
            let angle = shadow_angle(axis, sheet_before);
            out.push(part(parts[1]).bg(gpui::linear_gradient(
                angle,
                gpui::linear_color_stop(c.shadow, 0.0),
                gpui::linear_color_stop(clear, 1.0),
            )));
        }
    }
    let active = c.active;
    out.push(part(HOVER_LINE).group_hover(SEAM_GROUP, move |s| s.bg(active)));
    out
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
    look: SplitLook,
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
    let mut d = div().id(id).flex_none();
    d = if look == SplitLook::Bare {
        d.bg(hsla(p.border)).hover(move |s| s.bg(hsla(p.accent)))
    } else {
        // The window's ground, like the panes beside it; its parts draw on top.
        d.relative()
            .bg(seam_colors(&p).ground)
            .group(SEAM_GROUP)
            .children(seam_children(look, axis, &p))
    };
    d = d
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

    #[test]
    fn a_seam_at_rest_lets_the_backdrop_through_and_lights_up_when_pointed_at() {
        for t in nekoterm_store::theme::builtin_themes() {
            let p = Palette::from_theme(&t);
            let s = seam_colors(&p);
            // At rest nothing is a bar: every part is mostly see-through, but still there.
            for (what, c) in [("line", s.line), ("edge", s.edge), ("shadow", s.shadow)] {
                assert!(c.a > 0.05 && c.a <= 0.4, "{}: {what} alpha {}", t.name, c.a);
            }
            // Pointed at: the solid accent, so the grip is easy to find.
            assert_eq!(s.active, hsla(p.accent), "{}", t.name);
            assert_eq!(s.active.a, 1.0);
            // The strip is filled like the window's ground: as see-through as the panes, no more.
            assert_eq!(s.ground, hsla(p.bg));
            let mut q = p;
            q.set_see_through(0.4, 0.4);
            assert!((seam_colors(&q).ground.a - q.ground_alpha).abs() < 1e-6);
            assert!(q.ground_alpha < 1.0);
        }
    }

    #[test]
    fn a_sheet_shadow_runs_away_from_the_sheet() {
        // gpui's angle (CSS convention) as a unit direction: x right, y down.
        let dir = |deg: f32| {
            let r = deg.to_radians();
            (r.sin().round(), (-r.cos()).round())
        };
        assert_eq!(dir(shadow_angle(Axis::Horizontal, true)), (1.0, 0.0));
        assert_eq!(dir(shadow_angle(Axis::Horizontal, false)), (-1.0, 0.0));
        assert_eq!(dir(shadow_angle(Axis::Vertical, true)), (0.0, 1.0));
        assert_eq!(dir(shadow_angle(Axis::Vertical, false)), (0.0, -1.0));
        // And the shadow part starts right after (or ends right before) the sheet's edge.
        let before = seam_parts(SplitLook::SheetEdge { sheet_before: true });
        assert_eq!(before[1].0, before[0].0 + before[0].1);
        let after = seam_parts(SplitLook::SheetEdge {
            sheet_before: false,
        });
        assert_eq!(after[1].0 + after[1].1, after[0].0);
    }

    #[test]
    fn a_seam_draws_inside_its_own_strip() {
        for look in [
            SplitLook::Hairline,
            SplitLook::SheetEdge { sheet_before: true },
            SplitLook::SheetEdge {
                sheet_before: false,
            },
        ] {
            for (start, width) in seam_parts(look) {
                assert!(start >= 0.0 && width > 0.0, "{look:?}");
                assert!(
                    start + width <= GRIP_WIDTH + 1e-3,
                    "{look:?}: {start}+{width}"
                );
            }
        }
        // The hairline and the hover line sit in the middle of the strip.
        let mid = |(s, w): (f32, f32)| s + w / 2.0;
        assert!((mid(seam_parts(SplitLook::Hairline)[0]) - GRIP_WIDTH / 2.0).abs() < 1e-3);
        assert!((mid(HOVER_LINE) - GRIP_WIDTH / 2.0).abs() < 1e-3);
        // The sheet's light edge is on the sheet's side.
        assert_eq!(
            seam_parts(SplitLook::SheetEdge { sheet_before: true })[0].0,
            0.0
        );
        assert_eq!(
            seam_parts(SplitLook::SheetEdge {
                sheet_before: false
            })[0]
                .0,
            GRIP_WIDTH - 1.0
        );
        assert!(seam_parts(SplitLook::Bare).is_empty());
    }
}
