//! One line of text that ends in "…" when it does not fit its box.
//!
//! gpui 0.2.2's own `truncate()` does not cut a no-wrap text in a flex row: the text element is
//! measured once per frame, first without a width (to learn its natural size), and that answer is
//! reused when the layout later gives it a width, so the text is clipped by the box with no
//! ellipsis (rc.4 on-screen item 9, tab names). This element is cut at paint time, when the real
//! width is known. It has no natural width of its own: give it a flexible box (`flex_1`,
//! `min_w_0`) and a height.

use gpui::{
    App, Bounds, Div, ElementId, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, canvas, div, point, px,
};

/// One line of `text` that takes the room left in a row (`flex_1`) and ends in "…" when cut;
/// `tip` (the full text, or the explanation a short note stands for) is its tooltip. Font,
/// size and colour are inherited: set them on the returned element.
pub fn fitted(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    tip: impl Into<SharedString>,
    p: crate::ui::palette::Palette,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .min_w(px(0.0))
        .h(px(18.0))
        .overflow_hidden()
        .child(ellipsis_line(text.into(), None))
        .tooltip(crate::ui::tooltip::tooltip(tip, p))
}

/// The width `text` takes in the window's font at `size` (bold or not), measured now (at
/// render time, for a box that should be as wide as its label but no wider than a limit; the
/// label itself is then cut at paint time by [`ellipsis_line`]).
pub fn text_width(text: &str, size: Pixels, bold: bool, window: &mut Window) -> f32 {
    let mut font = window.text_style().font();
    if bold {
        font.weight = gpui::FontWeight::BOLD;
    }
    let run = gpui::TextRun {
        len: text.len(),
        font,
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    f32::from(
        window
            .text_system()
            .shape_line(SharedString::from(text.to_string()), size, &[run], None)
            .width,
    )
}

/// The mark put at the end of a cut text.
pub const ELLIPSIS: &str = "\u{2026}";

/// The longest prefix of `text` (cut at a character boundary) that fits `width` with
/// [`ELLIPSIS`] after it, and the ellipsis; the whole text when it fits. `measure` gives the
/// width of a string. `None` when not even the ellipsis fits.
pub fn fit(text: &str, width: f32, measure: &mut dyn FnMut(&str) -> f32) -> Option<String> {
    if measure(text) <= width {
        return Some(text.to_string());
    }
    if measure(ELLIPSIS) > width {
        return None;
    }
    // Binary search over character boundaries for the longest prefix that fits.
    let bounds: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let (mut lo, mut hi) = (0usize, bounds.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cut = bounds.get(mid).copied().unwrap_or(text.len());
        let candidate = format!("{}{ELLIPSIS}", text[..cut].trim_end());
        if measure(&candidate) <= width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let cut = bounds.get(lo).copied().unwrap_or(text.len());
    Some(format!("{}{ELLIPSIS}", text[..cut].trim_end()))
}

/// A second, dimmer part drawn after the main text when there is room left (a tab's running
/// program after its label).
#[derive(Clone)]
pub struct Secondary {
    pub text: SharedString,
    pub size: Pixels,
    pub color: Hsla,
}

/// The gap between the main text and the secondary part.
const GAP: f32 = 4.0;

/// The narrowest room worth drawing a secondary part in (an ellipsis and a letter or two).
const SECONDARY_MIN: f32 = 24.0;

/// `main` in the inherited font, size and colour, cut with an ellipsis to the element's width;
/// then `secondary` in what is left, if anything useful is.
pub fn ellipsis_line(main: SharedString, secondary: Option<Secondary>) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| paint_line(&main, secondary.as_ref(), bounds, window, cx),
    )
    .size_full()
}

fn paint_line(
    main: &str,
    secondary: Option<&Secondary>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let style = window.text_style();
    let rem = window.rem_size();
    let size = style.font_size.to_pixels(rem);
    let line_h = style.line_height_in_pixels(rem);
    let font = style.font();
    let shape = |window: &mut Window, s: &str, size: Pixels, color: Hsla| {
        let run = gpui::TextRun {
            len: s.len(),
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        window
            .text_system()
            .shape_line(SharedString::from(s.to_string()), size, &[run], None)
    };
    let width = f32::from(bounds.size.width);
    let Some(text) = fit(main, width, &mut |s| {
        f32::from(shape(window, s, size, style.color).width)
    }) else {
        return;
    };
    let line = shape(window, &text, size, style.color);
    let y = bounds.origin.y + (bounds.size.height - line_h) / 2.0;
    let used = f32::from(line.width);
    let _ = line.paint(point(bounds.origin.x, y), line_h, window, cx);
    let Some(sec) = secondary else { return };
    let room = width - used - GAP;
    if room < SECONDARY_MIN {
        return;
    }
    let Some(t) = fit(&sec.text, room, &mut |s| {
        f32::from(shape(window, s, sec.size, sec.color).width)
    }) else {
        return;
    };
    let l = shape(window, &t, sec.size, sec.color);
    let _ = l.paint(
        point(bounds.origin.x + px(used + GAP), y),
        line_h,
        window,
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character is 10 px wide.
    fn chars(s: &str) -> f32 {
        s.chars().count() as f32 * 10.0
    }

    #[test]
    fn a_text_that_fits_is_kept_whole() {
        assert_eq!(fit("abc", 30.0, &mut chars).as_deref(), Some("abc"));
    }

    #[test]
    fn a_text_that_does_not_fit_ends_in_an_ellipsis_within_the_width() {
        // rc.4 on-screen item 9: "Deploy logs for the payme" was cut with no mark.
        let got =
            fit("Deploy logs for the payments service", 100.0, &mut chars).unwrap_or_default();
        assert!(got.ends_with(ELLIPSIS), "{got}");
        assert!(chars(&got) <= 100.0, "{got}");
        assert_eq!(got, "Deploy lo\u{2026}");
        // A space before the cut is not kept in front of the ellipsis.
        assert_eq!(
            fit("ab cdef", 40.0, &mut chars).as_deref(),
            Some("ab\u{2026}")
        );
    }

    #[test]
    fn wide_characters_are_never_split_and_no_room_draws_nothing() {
        let got =
            fit("\u{65e5}\u{672c}\u{8a9e}\u{30c6}\u{30ad}", 35.0, &mut chars).unwrap_or_default();
        assert_eq!(got, "\u{65e5}\u{672c}\u{2026}");
        assert_eq!(fit("abc", 5.0, &mut chars), None);
        assert_eq!(fit("abc", 10.0, &mut chars).as_deref(), Some("\u{2026}"));
    }
}
