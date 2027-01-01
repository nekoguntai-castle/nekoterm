//! Keyboard navigation model and a virtualised list built on gpui's `uniform_list`.

use crate::ui::palette::{Palette, hsla};
use gpui::{
    AnyElement, App, Bounds, IntoElement, ParentElement, ScrollStrategy, Styled,
    UniformListScrollHandle, Window, canvas, div, fill, point, px, size, uniform_list,
};
use std::ops::Range;

/// What a key press did to a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavResult {
    /// Not a navigation key (or nothing to do).
    None,
    Select(usize),
    Activate(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListNav {
    pub len: usize,
    pub selected: Option<usize>,
    /// Rows moved by PageUp / PageDown.
    pub page: usize,
}

impl ListNav {
    pub fn new(len: usize) -> ListNav {
        ListNav {
            len,
            selected: None,
            page: 10,
        }
    }

    /// The list changed length: keep the selection inside it.
    pub fn set_len(&mut self, len: usize) {
        self.len = len;
        self.selected = match self.selected {
            _ if len == 0 => None,
            Some(i) => Some(i.min(len - 1)),
            None => None,
        };
    }

    /// Apply a key. The caller scrolls to the new selection.
    pub fn handle_key(&mut self, key: &str, _shift: bool, _ctrl: bool) -> NavResult {
        if self.len == 0 {
            return NavResult::None;
        }
        let last = self.len - 1;
        let cur = self.selected;
        let to = match key {
            "down" => Some(cur.map_or(0, |i| (i + 1).min(last))),
            "up" => Some(cur.map_or(last, |i| i.saturating_sub(1))),
            "home" => Some(0),
            "end" => Some(last),
            "pagedown" => Some(cur.map_or(0, |i| (i + self.page.max(1)).min(last))),
            "pageup" => Some(cur.map_or(0, |i| i.saturating_sub(self.page.max(1)))),
            "enter" => {
                return cur.map_or(NavResult::None, NavResult::Activate);
            }
            _ => None,
        };
        match to {
            Some(i) => {
                self.selected = Some(i);
                NavResult::Select(i)
            }
            None => NavResult::None,
        }
    }
}

/// Scroll so that row `ix` is visible.
pub fn scroll_to(handle: &UniformListScrollHandle, ix: usize) {
    handle.scroll_to_item(ix, ScrollStrategy::Center);
}

/// Thumb of a scrollbar: `(top offset inside the track, height)` in pixels, or `None` when
/// the content fits. `offset` is the scroll offset (zero or negative, as gpui reports it).
pub fn thumb_geometry(
    viewport: f32,
    content: f32,
    offset: f32,
    min_thumb: f32,
) -> Option<(f32, f32)> {
    if viewport <= 0.0 || content <= viewport + 0.5 {
        return None;
    }
    let max = content - viewport;
    let h = (viewport * viewport / content).max(min_thumb).min(viewport);
    let t = (-offset / max).clamp(0.0, 1.0);
    Some((t * (viewport - h), h))
}

/// Width of the drawn scrollbar thumb, and its distance from the right edge of the viewport.
pub const THUMB_W: f32 = 6.0;
pub const THUMB_MARGIN: f32 = 2.0;
/// Right padding for content under a drawn thumb, so the thumb never covers it (rc.4 on-screen
/// item 12: it sat on the end of the shortcuts sheet's key column).
pub const SCROLLBAR_GUTTER: f32 = THUMB_W + THUMB_MARGIN + 4.0;
const _: () = assert!(SCROLLBAR_GUTTER >= THUMB_W + THUMB_MARGIN + 2.0);

/// An overlay that paints a scrollbar thumb at paint time. `read` returns the viewport
/// bounds, the content height and the scroll offset (y), read fresh every frame.
pub(crate) fn thumb_overlay(
    palette: Palette,
    read: impl Fn() -> Option<(Bounds<gpui::Pixels>, f32, f32)> + 'static,
) -> AnyElement {
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .child(
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    let Some((vb, content, off)) = read() else {
                        return;
                    };
                    if let Some((top, h)) =
                        thumb_geometry(f32::from(vb.size.height), content, off, 24.0)
                    {
                        let w = px(THUMB_W);
                        let b = Bounds::new(
                            point(vb.right() - w - px(THUMB_MARGIN), vb.top() + px(top)),
                            size(w, px(h)),
                        );
                        let mut c = hsla(palette.text_dim);
                        c.a = 0.55;
                        window.paint_quad(fill(b, c).corner_radii(px(3.0)));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Scrollbar thumb overlay for a `gpui::ListState` (variable-height virtualized list).
pub fn list_thumb_overlay(state: gpui::ListState, palette: Palette) -> AnyElement {
    thumb_overlay(palette, move || {
        let vb = state.viewport_bounds();
        let viewport_h = f32::from(vb.size.height);
        let max_h = f32::from(state.max_offset_for_scrollbar().height);
        let off = f32::from(state.scroll_px_offset_for_scrollbar().y);
        Some((vb, viewport_h + max_h, off))
    })
}

/// Compute the minimal `(old_range, new_count)` splice between `old_keys` and `new_keys`
/// using both common prefix and common suffix, or `None` when identical.
pub fn minimal_splice_range<K: PartialEq>(
    old_keys: &[K],
    new_keys: &[K],
) -> Option<(Range<usize>, usize)> {
    let old_len = old_keys.len();
    let new_len = new_keys.len();
    let min_len = old_len.min(new_len);
    let mut prefix = 0;
    while prefix < min_len && old_keys[prefix] == new_keys[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while prefix + suffix < min_len
        && old_keys[old_len - 1 - suffix] == new_keys[new_len - 1 - suffix]
    {
        suffix += 1;
    }
    let old_end = old_len - suffix;
    let new_mid = new_len - prefix - suffix;
    if prefix < old_end || new_mid > 0 {
        Some((prefix..old_end, new_mid))
    } else {
        None
    }
}

/// Incrementally synchronize a `gpui::ListState` from `old_keys` to `new_keys` using minimal
/// prefix+suffix splicing so scroll position and wheel input stay intact on top/mid updates.
pub fn sync_list_state_keys<K: PartialEq>(state: &gpui::ListState, old_keys: &[K], new_keys: &[K]) {
    let old_len = state.item_count();
    let new_len = new_keys.len();
    if new_len == 0 {
        if old_len != 0 {
            state.reset(0);
        }
        return;
    }
    if old_len != old_keys.len() {
        state.reset(new_len);
        return;
    }
    if let Some((range, count)) = minimal_splice_range(old_keys, new_keys) {
        state.splice(range, count);
    }
}

/// A scrolling list of `count` fixed-height rows. Only the visible range is built; the
/// closure gets that range and returns its rows. A scrollbar thumb is drawn at paint time.
/// `uniform_list` measures the first row, so every row must have the same height.
pub fn virtual_list(
    id: &'static str,
    count: usize,
    handle: &UniformListScrollHandle,
    palette: &Palette,
    render_rows: impl Fn(Range<usize>, &mut Window, &mut App) -> Vec<AnyElement> + 'static,
) -> impl IntoElement {
    let h = handle.clone();
    div()
        .relative()
        .size_full()
        .child(
            uniform_list(id, count, render_rows)
                .track_scroll(handle.clone())
                .size_full(),
        )
        .child(thumb_overlay(*palette, move || {
            let st = h.0.borrow();
            let sz = st.last_item_size?;
            Some((
                st.base_handle.bounds(),
                f32::from(sz.contents.height),
                f32::from(st.base_handle.offset().y),
            ))
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_clamp_and_start_sensibly() {
        let mut n = ListNav::new(5);
        assert_eq!(n.handle_key("down", false, false), NavResult::Select(0));
        assert_eq!(n.handle_key("down", false, false), NavResult::Select(1));
        assert_eq!(n.handle_key("up", false, false), NavResult::Select(0));
        assert_eq!(n.handle_key("up", false, false), NavResult::Select(0));
        assert_eq!(n.handle_key("end", false, false), NavResult::Select(4));
        assert_eq!(n.handle_key("down", false, false), NavResult::Select(4));
        assert_eq!(n.handle_key("home", false, false), NavResult::Select(0));
        let mut m = ListNav::new(5);
        assert_eq!(
            m.handle_key("up", false, false),
            NavResult::Select(4),
            "up with no selection starts at the end"
        );
    }

    #[test]
    fn pages_and_enter() {
        let mut n = ListNav::new(100);
        n.page = 8;
        n.selected = Some(3);
        assert_eq!(
            n.handle_key("pagedown", false, false),
            NavResult::Select(11)
        );
        assert_eq!(n.handle_key("pageup", false, false), NavResult::Select(3));
        assert_eq!(n.handle_key("pageup", false, false), NavResult::Select(0));
        n.selected = Some(97);
        assert_eq!(
            n.handle_key("pagedown", false, false),
            NavResult::Select(99)
        );
        assert_eq!(n.handle_key("enter", false, false), NavResult::Activate(99));
        assert_eq!(n.handle_key("x", false, false), NavResult::None);
        let mut none = ListNav::new(3);
        assert_eq!(none.handle_key("enter", false, false), NavResult::None);
    }

    #[test]
    fn empty_list_and_shrinking() {
        let mut n = ListNav::new(0);
        assert_eq!(n.handle_key("down", false, false), NavResult::None);
        n.set_len(10);
        n.selected = Some(8);
        n.set_len(4);
        assert_eq!(n.selected, Some(3));
        n.set_len(0);
        assert_eq!(n.selected, None);
    }

    #[test]
    fn thumb_geometry_tracks_the_offset() {
        assert_eq!(thumb_geometry(100.0, 100.0, 0.0, 20.0), None);
        let (top, h) = thumb_geometry(100.0, 1000.0, 0.0, 20.0).unwrap();
        assert_eq!(top, 0.0);
        assert_eq!(h, 20.0, "minimum thumb size");
        let (top, h) = thumb_geometry(100.0, 1000.0, -900.0, 20.0).unwrap();
        assert!((top + h - 100.0).abs() < 0.01, "thumb reaches the bottom");
        let (top, _) = thumb_geometry(100.0, 200.0, -50.0, 20.0).unwrap();
        assert!(top > 0.0 && top < 50.0);
    }

    #[test]
    fn minimal_splice_range_handles_top_update_prepend_append_and_noop() {
        assert_eq!(minimal_splice_range(&[1, 2, 3], &[1, 2, 3]), None);
        // In-place update of row 0 only splices 0..1 -> 1.
        assert_eq!(
            minimal_splice_range(&[10, 2, 3, 4], &[99, 2, 3, 4]),
            Some((0..1, 1))
        );
        // Prepending row 0 splices 0..0 -> 1.
        assert_eq!(
            minimal_splice_range(&[2, 3, 4], &[1, 2, 3, 4]),
            Some((0..0, 1))
        );
        // Appending row 4 splices 3..3 -> 1.
        assert_eq!(
            minimal_splice_range(&[1, 2, 3], &[1, 2, 3, 4]),
            Some((3..3, 1))
        );
        // Middle replacement only touches the changed slice.
        assert_eq!(
            minimal_splice_range(&[1, 2, 3, 4, 5], &[1, 9, 4, 5]),
            Some((1..3, 1))
        );
        // Duplicate-element shrink stays within bounds.
        assert_eq!(minimal_splice_range(&[1, 1, 1], &[1, 1]), Some((2..3, 0)));
    }

    #[test]
    fn sync_list_state_keys_preserves_scroll_on_top_update_and_prepend() {
        let state = gpui::ListState::new(15, gpui::ListAlignment::Top, px(200.0));
        let keys: Vec<u32> = (0..15).collect();
        state.scroll_to(gpui::ListOffset {
            item_ix: 10,
            offset_in_item: px(0.0),
        });
        assert_eq!(state.logical_scroll_top().item_ix, 10);

        // Mutating row 0 in place keeps scroll at item 10.
        let mut updated = keys.clone();
        updated[0] = 999;
        sync_list_state_keys(&state, &keys, &updated);
        assert_eq!(state.item_count(), 15);
        assert_eq!(state.logical_scroll_top().item_ix, 10);

        // Prepending a new row at index 0 shifts logical scroll to keep the same row (10 -> 11).
        let mut prepended = vec![1000];
        prepended.extend_from_slice(&updated);
        sync_list_state_keys(&state, &updated, &prepended);
        assert_eq!(state.item_count(), 16);
        assert_eq!(state.logical_scroll_top().item_ix, 11);
    }
}
