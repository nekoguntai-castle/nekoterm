//! Drawing a tab mark (`crate::tab_mark`): the thin bar and the badge. One place, so the tab,
//! a pane's corner chip and any later caller draw the same thing.

use crate::tab_mark::{Mark, Style, badge_text};
use crate::ui::palette::{Palette, hsla};
use gpui::{ParentElement, Styled, div, px};

/// Width of the bar.
pub const BAR_WIDTH: f32 = 3.0;

/// The bar for `mark` in a box `height` tall (empty for no mark). Full: the whole height. Short:
/// half of it, centred. Dashed: short strokes with gaps. Private: dots.
pub fn bar(mark: &Mark, height: f32) -> gpui::Div {
    let col = div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .flex_none()
        .w(px(BAR_WIDTH))
        .h(px(height));
    let color = hsla(mark.color);
    match mark.style {
        Style::None => div().w(px(0.0)).h(px(height)),
        Style::Full | Style::Unknown => col.child(div().w(px(BAR_WIDTH)).h(px(height)).bg(color)),
        Style::Short => col.child(div().w(px(BAR_WIDTH)).h(px(height / 2.0)).bg(color)),
        Style::Dashed => {
            let (dash, gap) = (5.0, 3.0);
            let n = (((height + gap) / (dash + gap)).floor() as usize).max(1);
            let mut c = col.gap(px(gap));
            for _ in 0..n {
                c = c.child(div().w(px(BAR_WIDTH)).h(px(dash)).bg(color));
            }
            c
        }
        Style::Private => {
            let (dot, gap) = (BAR_WIDTH, 2.0);
            let n = (((height + gap) / (dot + gap)).floor() as usize).max(1);
            let mut c = col.gap(px(gap));
            for _ in 0..n {
                c = c.child(div().w(px(dot)).h(px(dot)).rounded(px(1.5)).bg(color));
            }
            c
        }
    }
}

/// The badge: the label's short text on the label's colour, in black or white by what reads.
/// `None` when the mark has no badge.
pub fn badge(mark: &Mark) -> Option<gpui::Div> {
    let text = mark.badge.as_ref()?;
    Some(
        div()
            .flex_none()
            .px(px(4.0))
            .rounded(px(3.0))
            .bg(hsla(mark.color))
            .text_color(hsla(badge_text(mark.color)))
            .text_size(px(10.0))
            .child(crate::ui::display::display_text(text, 12)),
    )
}

/// A small chip for a pane: the bar standing up beside the badge, on the panel colour. `None`
/// when the mark draws nothing.
pub fn chip(mark: &Mark, p: &Palette) -> Option<gpui::Div> {
    if !mark.is_shown() {
        return None;
    }
    let mut c = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .px(px(4.0))
        .py(px(2.0))
        .rounded(px(3.0))
        .bg(hsla(p.panel))
        .border_1()
        .border_color(hsla(p.border))
        .child(bar(mark, 14.0));
    if let Some(b) = badge(mark) {
        c = c.child(b);
    }
    Some(c)
}

/// Height of the strip above a pane in a split that shows the pane's mark chip. The pane's
/// terminal or list starts below it, so the chip never covers its first line or toolbar.
pub const PANE_HEADER_HEIGHT: f32 = 22.0;

/// The height reserved above a pane: the header when the tab is split and the pane's mark draws
/// something, none otherwise (a single pane, a zoomed pane, an unmarked pane).
pub fn header_height(several: bool, mark_shown: bool) -> f32 {
    if several && mark_shown {
        PANE_HEADER_HEIGHT
    } else {
        0.0
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;

    #[test]
    fn only_a_marked_pane_in_a_split_reserves_a_header() {
        assert_eq!(header_height(true, true), PANE_HEADER_HEIGHT);
        assert_eq!(header_height(true, false), 0.0);
        assert_eq!(header_height(false, true), 0.0, "a single or zoomed pane");
        assert_eq!(header_height(false, false), 0.0);
    }

    #[test]
    fn the_header_is_taller_than_the_chip_it_holds() {
        // The chip: a 14 px bar, 2 px of padding above and below, a 1 px border each side.
        const { assert!(PANE_HEADER_HEIGHT >= 14.0 + 4.0 + 2.0) };
    }
}
