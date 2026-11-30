//! The update mark: a small icon near the window controls (and on the Settings update row) that
//! shows while a newer version on the chosen channel is known. The rules are pure functions here;
//! the controller feeds them. The mark never opens anything by itself and never takes focus: a click
//! asks for the Details dialog, nothing else.

use super::{UpdateController, UpdateEvent};
use crate::ui::palette::{Palette, hsla};
use crate::ui::tooltip::chrome_tooltip;
use gpui::{
    App, Entity, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, div, px,
};
use nekoterm_core::update::Version;

/// The version the mark announces, or `None` (no mark).
///
/// * `running`: this build (`None`: updating is off, so never a mark).
/// * `offered`: the version of the offer the check found (already on the chosen channel).
/// * `skipped`: the version the person chose to skip.
/// * `file_held`: a verified installer is held (the person already started on this one, so
///   skipping no longer hides it).
pub fn mark_version(
    running: Option<Version>,
    offered: Option<Version>,
    skipped: Option<Version>,
    file_held: bool,
) -> Option<Version> {
    let (r, o) = (running?, offered?);
    if o <= r {
        return None;
    }
    if skipped == Some(o) && !file_held {
        return None;
    }
    Some(o)
}

/// The tooltip of the mark.
pub fn mark_tooltip(v: Version) -> String {
    format!("NekoTerm {v} is available")
}

/// The last completed check in words: "never", "just now", "N minutes ago", "N hours ago" or "N days
/// ago". `now` and `last` are seconds since the epoch; a time in the future counts as "just now".
pub fn last_check_text(now: u64, last: Option<u64>) -> String {
    let Some(l) = last else {
        return "never".into();
    };
    let d = now.saturating_sub(l);
    let plural = |n: u64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match d {
        0..=59 => "just now".into(),
        60..=3599 => plural(d / 60, "minute"),
        3600..=86_399 => plural(d / 3600, "hour"),
        _ => plural(d / 86_400, "day"),
    }
}

/// The icon: an arrow in a ring. A shape and a glyph, so the mark does not rely on colour.
pub const MARK_GLYPH: &str = "\u{2191}";

/// The mark as a small round button. `id` must be unique in the window.
pub fn mark_button(
    id: &'static str,
    v: Version,
    p: Palette,
    ctl: Entity<UpdateController>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .child(
            div()
                .w(px(18.0))
                .h(px(18.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(9.0))
                .border_1()
                .border_color(hsla(p.accent))
                .text_color(hsla(p.accent))
                .text_size(px(12.0))
                .child(MARK_GLYPH),
        )
        .mx(px(6.0))
        .cursor_pointer()
        .hover(|s| s.bg(hsla(p.hover)))
        .tooltip(chrome_tooltip(mark_tooltip(v), p))
        .on_click(move |_e, _w, cx: &mut App| {
            ctl.update(cx, |_c, cx| cx.emit(UpdateEvent::OpenDetails));
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: u32, b: u32, c: u32) -> Version {
        Version::new(a, b, c)
    }
    fn rc(a: u32, b: u32, c: u32, n: u32) -> Version {
        Version {
            rc: Some(n),
            ..Version::new(a, b, c)
        }
    }

    #[test]
    fn a_newer_offer_shows_the_mark() {
        assert_eq!(
            mark_version(Some(rc(0, 1, 0, 2)), Some(rc(0, 1, 0, 3)), None, false),
            Some(rc(0, 1, 0, 3))
        );
        assert_eq!(
            mark_version(Some(v(0, 1, 0)), Some(v(0, 2, 0)), None, false),
            Some(v(0, 2, 0))
        );
    }

    #[test]
    fn no_offer_or_a_version_that_is_not_newer_shows_nothing() {
        assert_eq!(mark_version(Some(v(0, 1, 0)), None, None, false), None);
        assert_eq!(
            mark_version(Some(v(0, 1, 0)), Some(v(0, 1, 0)), None, false),
            None
        );
        assert_eq!(
            mark_version(Some(v(0, 1, 0)), Some(rc(0, 1, 0, 3)), None, false),
            None,
            "a release candidate is older than its final release"
        );
    }

    #[test]
    fn a_build_with_updating_off_shows_nothing() {
        assert_eq!(mark_version(None, Some(v(9, 0, 0)), None, false), None);
    }

    #[test]
    fn a_skipped_version_is_hidden_unless_its_installer_is_already_held() {
        let (r, o) = (Some(v(0, 1, 0)), Some(v(0, 2, 0)));
        assert_eq!(mark_version(r, o, o, false), None);
        assert_eq!(mark_version(r, o, o, true), o);
        assert_eq!(
            mark_version(r, o, Some(v(0, 1, 5)), false),
            o,
            "skipping an older offer does not hide a newer one"
        );
    }

    #[test]
    fn the_last_check_is_told_in_words() {
        assert_eq!(last_check_text(1_000, None), "never");
        assert_eq!(last_check_text(1_030, Some(1_000)), "just now");
        assert_eq!(last_check_text(500, Some(1_000)), "just now");
        assert_eq!(last_check_text(1_000 + 60, Some(1_000)), "1 minute ago");
        assert_eq!(last_check_text(1_000 + 7_200, Some(1_000)), "2 hours ago");
        assert_eq!(
            last_check_text(1_000 + 3 * 86_400, Some(1_000)),
            "3 days ago"
        );
    }

    #[test]
    fn the_tooltip_names_the_version() {
        assert_eq!(
            mark_tooltip(rc(0, 1, 0, 3)),
            "NekoTerm 0.1.0-rc.3 is available"
        );
    }
}
