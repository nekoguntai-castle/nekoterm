//! Tab numbers: the small dim number at the start of a tab, and which tab a number key goes to.
//!
//! The number is worked out from the tab's place in the strip every time the strip is drawn, never
//! stored, so it follows a reorder, a close and an open without anything to keep in step.
//!
//! Ctrl+Alt+1 to 8 go to the tabs in those places. Ctrl+Alt+9 goes to the last tab, whatever
//! its place (as Windows Terminal does), so the last tab is the one numbered 9 once there are nine
//! or more; with fewer, the numbers are just the places and 9 still reaches the last tab.

use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{T_CAPTION, srem};
use gpui::{IntoElement, ParentElement, Styled, div};
use nekoterm_store::settings::AppSettings;

/// Stored under the generic `ui.*` settings keys: absent means on.
pub const KEY: &str = "ui.tab_numbers";

/// Are numbers shown on the tabs?
pub fn enabled(s: &AppSettings) -> bool {
    s.extra.get(KEY).and_then(|v| v.as_bool()).unwrap_or(true)
}

/// The number shown on the tab at `index` of `len`: its place from 1 to 8, and 9 for the last tab
/// of a strip of nine or more (what Ctrl+Alt+9 goes to). The tabs between carry none.
pub fn label(index: usize, len: usize) -> Option<u8> {
    if index >= len {
        return None;
    }
    if len >= 9 && index + 1 == len {
        return Some(9);
    }
    (index < 8).then_some(index as u8 + 1)
}

/// The index of the tab that number `n` (1 to 9) switches to in a strip of `len`: the place `n`,
/// and the last tab for 9. None when there is no such tab.
pub fn target(n: u8, len: usize) -> Option<usize> {
    match n {
        0 => None,
        9 => len.checked_sub(1),
        n => (usize::from(n) <= len).then_some(usize::from(n) - 1),
    }
}

/// The dim number for the start of a tab.
pub fn view(n: u8, p: &Palette) -> impl IntoElement {
    div()
        .flex_none()
        .text_size(srem(T_CAPTION))
        .text_color(hsla(p.text_dim))
        .child(n.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_follow_the_place_and_the_last_tab_is_nine() {
        let shown = |len: usize| (0..len).map(|i| label(i, len)).collect::<Vec<_>>();
        assert_eq!(shown(0), vec![]);
        assert_eq!(shown(3), vec![Some(1), Some(2), Some(3)]);
        assert_eq!(shown(8)[7], Some(8));
        assert_eq!(shown(9)[7], Some(8));
        assert_eq!(shown(9)[8], Some(9));
        let ten = shown(10);
        assert_eq!(ten[7], Some(8));
        assert_eq!(ten[8], None, "between 8 and the last");
        assert_eq!(ten[9], Some(9));
        assert_eq!(label(5, 3), None);
    }

    #[test]
    fn a_number_goes_to_the_tab_it_is_shown_on() {
        for len in 1..14usize {
            for i in 0..len {
                if let Some(n) = label(i, len) {
                    assert_eq!(target(n, len), Some(i), "len {len} tab {i}");
                }
            }
        }
    }

    #[test]
    fn nine_is_the_last_tab_and_a_missing_place_is_nothing() {
        assert_eq!(target(9, 3), Some(2));
        assert_eq!(target(9, 1), Some(0));
        assert_eq!(target(9, 12), Some(11));
        assert_eq!(target(9, 0), None);
        assert_eq!(target(1, 0), None);
        assert_eq!(target(4, 3), None);
        assert_eq!(target(3, 3), Some(2));
        assert_eq!(target(0, 3), None);
    }

    #[test]
    fn the_number_shown_follows_the_position_after_a_move() {
        use crate::ui::panes::{PaneEntry, PaneId, Workspace};
        struct S;
        impl PaneEntry for S {
            fn pane_title(&self) -> &str {
                ""
            }
            fn set_pane_title(&mut self, _: String) {}
        }
        let mut ws: Workspace<S> = Workspace::default();
        for id in 1..=4u64 {
            ws.push_tab(id, "t".into(), PaneId::alloc(), S);
        }
        let numbers = |ws: &Workspace<S>| {
            ws.tabs
                .iter()
                .enumerate()
                .map(|(i, t)| (t.id, label(i, ws.tabs.len()).unwrap_or(0)))
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers(&ws), vec![(1, 1), (2, 2), (3, 3), (4, 4)]);
        assert!(ws.move_tab(3, 0));
        assert_eq!(numbers(&ws), vec![(4, 1), (1, 2), (2, 3), (3, 4)]);
        assert!(ws.move_tab(1, 2));
        assert_eq!(numbers(&ws), vec![(4, 1), (2, 2), (1, 3), (3, 4)]);
    }

    #[test]
    fn the_setting_is_on_unless_turned_off() {
        let mut s = AppSettings::default();
        assert!(enabled(&s));
        s.extra.insert(KEY.into(), false.into());
        assert!(!enabled(&s));
        s.extra.insert(KEY.into(), "x".into());
        assert!(enabled(&s), "nonsense means the default");
        s.extra.insert(KEY.into(), true.into());
        assert!(enabled(&s));
    }
}
