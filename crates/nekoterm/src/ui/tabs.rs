//! The tab strip above the terminal.

use crate::ui::palette::{Palette, hsla};
use crate::ui::tab_drag::{self, TabDrag, TabHooks};
use crate::ui::tab_number;
use gpui::{
    App, ClickEvent, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px,
};

pub const TAB_BAR_HEIGHT: f32 = 30.0;
/// The width a tab starts from, the least it shrinks to (then the strip scrolls) and the most it
/// grows to when there is room.
pub const TAB_BASIS: f32 = 160.0;
pub const TAB_MIN: f32 = 110.0;
pub const TAB_MAX: f32 = 280.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabSpec {
    pub id: u64,
    pub title: String,
    /// The full label, and the shell's own title under it when that says something else
    /// (`tab_label::tooltip`). Shown when the pointer rests on the tab.
    pub tooltip: String,
    /// A local tab's running program (its own title), shown after the label in a dimmer style
    /// (`tab_label::local_secondary`). Never part of the label.
    pub secondary: Option<String>,
    pub modified: bool,
    pub kind_icon: Option<&'static str>,
    /// A background tab is waiting for the user (a password prompt): drawn as a marker.
    pub attention: bool,
    /// The tab shows one pane of several (`Tab::zoom_indicator`): a short marker by the title.
    pub zoomed: bool,
    /// Output or a bell in a pane of the tab while it was not on screen (`tab_activity`): a small
    /// dot or bell after the badges. On the tab on screen only while it is zoomed and a pane hidden
    /// by the zoom has activity.
    pub activity: crate::tab_activity::Activity,
    /// A colour for the tab (a faint wash behind it): the label's colour, else the user's own
    /// colour for the bookmark. The same colour as the mark's bar.
    /// Never set for a private tab.
    pub tint: Option<nekoterm_store::Color>,
    /// The bar on the left edge and the badge: what kind of session the tab holds.
    pub mark: crate::tab_mark::Mark,
    /// Some pane of the tab is a private quick connect (`SshStart::private`): the tab is tinted, has the mask icon and a small "Private" marker.
    pub private: bool,
}

/// The muted purple that marks a private tab (readable on dark and light themes because only a
/// little of it is mixed into the tab's own colours).
pub fn private_purple() -> nekoterm_store::Color {
    nekoterm_store::Color::new(138, 99, 210)
}

/// How a private tab differs from an ordinary one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrivateLook {
    /// How much of the purple is mixed into the tab's background (0 to 1).
    pub tint: f32,
}

/// The look of a tab: `None` for an ordinary one. A private tab is tinted and has the mask icon
/// whether or not it is the active tab (the active one a little stronger).
pub fn private_look(private: bool, active: bool) -> Option<PrivateLook> {
    private.then_some(PrivateLook {
        tint: if active { 0.22 } else { 0.13 },
    })
}

/// A small mask: a rounded bar with two eye holes, drawn with shapes (no icon font needed).
fn mask_icon(tab_bg: nekoterm_store::Color) -> impl IntoElement {
    let hole = || div().size(px(3.0)).rounded(px(2.0)).bg(hsla(tab_bg));
    div()
        .flex_none()
        .w(px(14.0))
        .h(px(8.0))
        .rounded_b(px(4.0))
        .rounded_t(px(2.0))
        .bg(hsla(private_purple()))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(3.0))
        .child(hole())
        .child(hole())
}

/// What the tab's attention mark (a pane of a background tab waits for an answer) says.
pub const ATTENTION_TIP: &str = "A pane needs you";

/// The tab's tooltip with its marks said in words on the last lines: the attention mark ("A pane
/// needs you"), then the activity mark ("New output", "Bell").
pub fn tab_tooltip(base: &str, attention: bool, activity: crate::tab_activity::Activity) -> String {
    let mut s = base.to_string();
    if attention {
        s.push('\n');
        s.push_str(ATTENTION_TIP);
    }
    if let Some(a) = activity.tooltip() {
        s.push('\n');
        s.push_str(a);
    }
    s
}

/// Side of the box the activity mark is drawn in.
const ACTIVITY_BOX: f32 = crate::ui::icons::SIZE;

/// The activity mark: a filled dot for output, a small bell for the bell, in a colour that reads
/// on `ground` (the tab's background) and on the hover colour; its own tooltip says which.
fn activity_mark(
    tab_id: u64,
    a: crate::tab_activity::Activity,
    tip: &'static str,
    ground: nekoterm_store::Color,
    p: &Palette,
) -> impl IntoElement {
    let color = hsla(crate::tab_activity::mark_color(a, p, ground));
    let inner: gpui::AnyElement = match a {
        crate::tab_activity::Activity::Bell => {
            crate::ui::icons::icon(crate::ui::icons::BELL, color).into_any_element()
        }
        _ => div()
            .size(px(7.0))
            .rounded_full()
            .bg(color)
            .into_any_element(),
    };
    div()
        .id(("tab-activity", tab_id))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(ACTIVITY_BOX))
        .h(px(ACTIVITY_BOX))
        .child(inner)
        .tooltip(crate::ui::tooltip::chrome_tooltip_live(
            (LIVE_ACTIVITY, tab_id),
            tip,
            *p,
        ))
}

/// Groups of the live tooltip table (`tooltip::set_live_group`) the strip keeps: a tab's own
/// tooltip and its activity mark's, by tab id.
const LIVE_TAB: &str = "tab";
const LIVE_ACTIVITY: &str = "tab-activity";

/// Index after moving `delta` tabs from `active` (wrapping). `active` stays when there is nothing to cycle.
pub fn next_tab(active: usize, len: usize, delta: isize) -> usize {
    if len < 2 {
        return active.min(len.saturating_sub(1));
    }
    (active as isize + delta).rem_euclid(len as isize) as usize
}

/// Index of the tab to select after closing `closed` while `active` was selected.
pub fn after_close(active: usize, closed: usize, new_len: usize) -> usize {
    if new_len == 0 {
        return 0;
    }
    let a = if closed < active { active - 1 } else { active };
    a.min(new_len - 1)
}

/// The strip. `focused` draws a focus ring on the active tab (keyboard cycling with
/// Ctrl+Tab is an app shortcut; the tabs themselves are not focusable so a click on a tab
/// never takes the keyboard from the terminal).
#[allow(clippy::too_many_arguments)]
pub fn tab_strip(
    id: &'static str,
    tabs: &[TabSpec],
    active: usize,
    focused: bool,
    p: &Palette,
    on_select: impl Fn(u64, &mut Window, &mut App) + Clone + 'static,
    on_close: impl Fn(u64, &mut Window, &mut App) + Clone + 'static,
    on_new: impl Fn(&mut Window, &mut App) + 'static,
    hooks: &TabHooks,
    scroll: &gpui::ScrollHandle,
) -> impl IntoElement {
    let p = *p;
    // An open tooltip says what the tab says now (the marks change while the pointer rests).
    crate::ui::tooltip::set_live_group(
        LIVE_TAB,
        tabs.iter().map(|t| {
            (
                t.id,
                tab_tooltip(&t.tooltip, t.attention, t.activity).into(),
            )
        }),
    );
    crate::ui::tooltip::set_live_group(
        LIVE_ACTIVITY,
        tabs.iter()
            .filter_map(|t| t.activity.tooltip().map(|a| (t.id, a.into()))),
    );
    let mut row = div()
        .id(id)
        .flex()
        .flex_row()
        .items_end()
        .flex_1()
        .min_w_0()
        .h_full()
        .overflow_x_scroll()
        .track_scroll(scroll);
    for (i, t) in tabs.iter().enumerate() {
        let is_active = i == active;
        let (sel, close, mid) = (on_select.clone(), on_close.clone(), on_close.clone());
        let rename = hooks.on_rename.clone();
        let tid = t.id;
        let title = if t.modified {
            format!("{} \u{2022}", t.title)
        } else {
            t.title.clone()
        };
        let tint = effective_tint(t).map(|c| crate::tab_tint::look(c, &p, is_active));
        let (tab_bg, tab_fg) = match &tint {
            Some(l) => (l.wash, l.text),
            None => (
                if is_active { p.raised } else { p.panel },
                if is_active { p.text } else { p.text_dim },
            ),
        };
        let mut tab = div()
            .id(("tab", tid))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            // Tabs share the free width (up to a maximum) instead of staying narrow, and shrink to a
            // minimum before the strip scrolls.
            .flex_grow()
            .flex_shrink()
            .flex_basis(px(TAB_BASIS))
            .h(px(TAB_BAR_HEIGHT - 2.0))
            .px_3()
            .min_w(px(TAB_MIN))
            .max_w(px(TAB_MAX))
            .text_size(px(13.0))
            .cursor_pointer()
            .border_b_2()
            .bg(hsla(tab_bg))
            .text_color(hsla(tab_fg))
            .border_color(hsla(if is_active { p.accent } else { p.panel }))
            .hover(move |s| s.bg(hsla(if is_active { tab_bg } else { p.hover })))
            .on_click(move |e: &ClickEvent, w, cx| {
                sel(tid, w, cx);
                // A double click names the tab.
                if e.click_count() >= 2 {
                    rename(tid, w, cx);
                }
            })
            .on_mouse_down(MouseButton::Middle, move |_, w, cx| {
                mid(tid, w, cx);
                cx.stop_propagation();
            });
        // The activity mark is said in words too: the tab's tooltip ends with it.
        tab = tab.tooltip(crate::ui::tooltip::chrome_tooltip_live(
            (LIVE_TAB, tid),
            tab_tooltip(&t.tooltip, t.attention, t.activity),
            p,
        ));
        if t.mark.is_shown() {
            // The mark on the left edge: its style says what kind of session, its colour which.
            tab = tab.relative().child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .child(crate::ui::mark_bar::bar(&t.mark, TAB_BAR_HEIGHT - 2.0)),
            );
        }
        let look = private_look(t.private, is_active);
        if let Some(l) = look {
            let base = if is_active { p.raised } else { p.panel };
            let tinted = base.mix(private_purple(), l.tint);
            tab = tab
                .bg(hsla(tinted))
                .border_color(hsla(if is_active {
                    private_purple()
                } else {
                    p.panel.mix(private_purple(), 0.5)
                }))
                .hover(move |s| s.bg(hsla(base.mix(private_purple(), l.tint + 0.08))));
        }
        if is_active && focused {
            tab = tab.border_1().border_color(hsla(p.focus_ring));
        }
        if hooks.numbers
            && let Some(n) = tab_number::label(i, tabs.len())
        {
            tab = tab.child(tab_number::view(n, &p));
        }
        if t.attention {
            tab = tab.child(
                div()
                    .id(("tab-attention", tid))
                    .flex_none()
                    .text_color(hsla(p.warn))
                    .child("\u{25cf}")
                    .tooltip(crate::ui::tooltip::chrome_tooltip(ATTENTION_TIP, p)),
            );
        }
        if let Some(icon) = t.kind_icon {
            tab = tab.child(div().flex_none().text_color(hsla(p.text_dim)).child(icon));
        }
        if let Some(b) = crate::ui::mark_bar::badge(&t.mark) {
            tab = tab.child(b);
        }
        if let Some(l) = look {
            let base = if is_active { p.raised } else { p.panel };
            tab = tab.child(mask_icon(base.mix(private_purple(), l.tint)));
        }
        // After the badges, never over them; a fixed width, so the label's ellipsis takes the rest.
        if let Some(tip) = t.activity.tooltip() {
            let ground = match look {
                Some(l) => {
                    (if is_active { p.raised } else { p.panel }).mix(private_purple(), l.tint)
                }
                None => tab_bg,
            };
            tab = tab.child(activity_mark(tid, t.activity, tip, ground, &p));
        }
        // The label, cut with an ellipsis to the room the tab has; the running program after it,
        // dimmer, in what is left (`ui::ellipsis`: gpui's own `truncate` cuts with no mark here).
        let secondary = t
            .secondary
            .as_ref()
            .map(|s| crate::ui::ellipsis::Secondary {
                text: format!("\u{00b7} {s}").into(),
                size: px(11.0),
                color: hsla(p.text_dim),
            });
        let label_row = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .child(crate::ui::ellipsis::ellipsis_line(title.into(), secondary));
        tab = tab.child(label_row);
        if t.private {
            tab = tab.child(
                div()
                    .id(("tab-private", tid))
                    .flex_none()
                    .px(px(4.0))
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(hsla(p.text_dim))
                    .text_size(px(10.0))
                    .text_color(hsla(p.text_dim))
                    .child("Private"),
            );
        }
        if t.zoomed {
            tab = tab.child(
                div()
                    .id(("tab-zoomed", tid))
                    .flex_none()
                    .px(px(4.0))
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(hsla(p.accent))
                    .text_size(px(10.0))
                    .text_color(hsla(p.accent_fg))
                    .child("zoom"),
            );
        }
        tab = tab.child(
            div()
                .id(("tab-close", tid))
                .flex_none()
                .px_1()
                .rounded_sm()
                .text_color(hsla(p.text_dim))
                .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                .child("\u{00d7}")
                .tooltip(crate::ui::tooltip::chrome_tooltip(
                    hooks.close_tip.clone(),
                    p,
                ))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, w, cx| {
                    close(tid, w, cx);
                    cx.stop_propagation();
                }),
        );
        let drag = TabDrag {
            tab_id: tid,
            title: t.title.clone(),
        };
        row = row.child(tab_drag::attach_tab(tab, i, tabs.len(), drag, hooks, &p));
    }
    let row = tab_drag::attach_row(
        row.child(crate::ui::titlebar::attach_drag_region(
            tab_drag::trailing_space(tabs.len(), hooks),
            hooks.titlebar,
        )),
        hooks,
    );
    let p_hover = hooks.on_pane_hover.clone();
    let p_drop = hooks.on_pane_new_drop.clone();
    let f_hover = hooks.on_pane_hover.clone();
    let f_drop = hooks.on_pane_new_drop.clone();
    let new_hl = hooks.pane_new_highlight;
    let mut new_btn = div()
        .id("tab-new")
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(TAB_BAR_HEIGHT))
        .h(px(TAB_BAR_HEIGHT - 2.0))
        .cursor_pointer()
        .text_size(px(16.0))
        .text_color(hsla(if new_hl { p.accent_fg } else { p.text_dim }))
        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
        .child("+")
        .tooltip(crate::ui::tooltip::chrome_tooltip(hooks.new_tip.clone(), p))
        .on_click(move |_, w, cx| on_new(w, cx))
        .on_drag_move::<tab_drag::PaneDrag>(move |ev, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                p_hover(
                    ev.drag(cx).pane_id,
                    Some(tab_drag::PaneDropTarget::NewTab),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<tab_drag::PaneDrag>(move |d, window, cx| p_drop(d.pane_id, window, cx))
        .on_drag_move::<tab_drag::FloatMoveDrag>(move |ev, window, cx| {
            if ev.bounds.contains(&ev.event.position) {
                f_hover(
                    ev.drag(cx).pane_id,
                    Some(tab_drag::PaneDropTarget::NewTab),
                    window,
                    cx,
                );
            }
        })
        .on_drop::<tab_drag::FloatMoveDrag>(move |d, window, cx| f_drop(d.pane_id, window, cx));
    if new_hl {
        new_btn = new_btn
            .border_2()
            .border_color(hsla(p.accent))
            .bg(crate::ui::palette::hsla_a(p.accent, 0.2));
    }
    tab_drag::attach_pane_bar(
        div()
            .id("tab-bar")
            .flex()
            .flex_row()
            .w_full()
            .h(px(TAB_BAR_HEIGHT))
            .flex_none()
            .items_end()
            .bg(hsla(p.panel))
            .child(row)
            .child(new_btn),
        hooks,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycling_wraps_both_ways() {
        assert_eq!(next_tab(0, 3, 1), 1);
        assert_eq!(next_tab(2, 3, 1), 0);
        assert_eq!(next_tab(0, 3, -1), 2);
        assert_eq!(next_tab(0, 1, 1), 0);
        assert_eq!(next_tab(0, 0, 1), 0);
    }

    #[test]
    fn closing_keeps_the_same_tab_selected() {
        assert_eq!(
            after_close(2, 0, 3),
            1,
            "a tab left of the active one closed"
        );
        assert_eq!(after_close(1, 2, 3), 1);
        assert_eq!(after_close(2, 2, 2), 1, "the last tab closed");
        assert_eq!(after_close(0, 0, 2), 0);
        assert_eq!(after_close(0, 0, 0), 0);
    }
}

#[cfg(test)]
mod private_look_tests {
    use super::*;

    #[test]
    fn only_private_tabs_have_the_look_and_it_shows_whether_or_not_they_are_active() {
        assert_eq!(private_look(false, true), None);
        assert_eq!(private_look(false, false), None);
        let (a, b) = (
            private_look(true, true).expect("active"),
            private_look(true, false).expect("inactive"),
        );
        assert!(b.tint > 0.0, "an inactive private tab is still tinted");
        assert!(a.tint > b.tint, "the active one is a little stronger");
        assert!(
            a.tint <= 0.3,
            "never so strong that the title is hard to read"
        );
    }
}

/// The bookmark or profile colour a tab shows. A private tab shows none: the private look (purple
/// tint, mask, "Private" marker) is a safety signal and must not be mixed with, or hidden by, a
/// host colour.
pub fn effective_tint(t: &TabSpec) -> Option<nekoterm_store::Color> {
    t.tint.filter(|_| !t.private)
}

#[cfg(test)]
mod tint_precedence_tests {
    use super::*;

    fn spec(private: bool, tint: Option<nekoterm_store::Color>) -> TabSpec {
        TabSpec {
            id: 1,
            title: "t".into(),
            tooltip: "t".into(),
            secondary: None,
            modified: false,
            kind_icon: None,
            attention: false,
            zoomed: false,
            activity: Default::default(),
            tint,
            mark: crate::tab_mark::Mark::NONE,
            private,
        }
    }

    #[test]
    fn the_tab_tooltip_says_the_activity_mark_in_words() {
        use crate::tab_activity::Activity;
        assert_eq!(tab_tooltip("web1", false, Activity::None), "web1");
        assert_eq!(
            tab_tooltip("web1", false, Activity::Output),
            "web1\nNew output"
        );
        assert_eq!(tab_tooltip("web1", false, Activity::Bell), "web1\nBell");
    }

    /// rc.5 on-screen check: the attention dot had no tooltip saying what it is.
    #[test]
    fn the_tab_tooltip_says_the_attention_mark_in_words() {
        use crate::tab_activity::Activity;
        assert_eq!(
            tab_tooltip("web1", true, Activity::None),
            "web1\nA pane needs you"
        );
        assert_eq!(
            tab_tooltip("web1", true, Activity::Bell),
            "web1\nA pane needs you\nBell"
        );
    }

    #[test]
    fn private_look_wins_over_a_host_colour() {
        let c = nekoterm_store::Color::new(200, 0, 0);
        assert_eq!(effective_tint(&spec(false, Some(c))), Some(c));
        assert_eq!(effective_tint(&spec(true, Some(c))), None);
        assert_eq!(effective_tint(&spec(true, None)), None);
    }
}

/// The horizontal scroll offset (0 or negative, as gpui keeps it) that brings the item spanning
/// `item_left..item_right` fully into the view `view_left..view_right` with the least movement.
/// Positions are unscrolled layout positions, as gpui reports child bounds. An item wider than the
/// view is lined up with the left edge. The result stays within `-max_offset..=0`; `current` is
/// returned unchanged when the item is already fully visible.
pub fn reveal_offset(
    view_left: f32,
    view_right: f32,
    item_left: f32,
    item_right: f32,
    current: f32,
    max_offset: f32,
) -> f32 {
    let wanted = if item_left + current < view_left {
        view_left - item_left
    } else if item_right + current > view_right {
        if item_right - item_left >= view_right - view_left {
            view_left - item_left
        } else {
            view_right - item_right
        }
    } else {
        current
    };
    wanted.clamp(-max_offset.max(0.0), 0.0)
}

#[cfg(test)]
mod reveal_tests {
    use super::reveal_offset;

    // A view 100..400 (300 wide); tabs 100 wide laid out from 100: 100..200, 200..300, ...
    fn reveal(item: usize, current: f32) -> f32 {
        let left = 100.0 + item as f32 * 100.0;
        reveal_offset(100.0, 400.0, left, left + 100.0, current, 400.0)
    }

    #[test]
    fn a_tab_in_view_does_not_move_the_strip() {
        assert_eq!(reveal(0, 0.0), 0.0);
        assert_eq!(reveal(2, 0.0), 0.0);
        assert_eq!(reveal(2, -50.0), -50.0);
    }

    #[test]
    fn a_tab_past_the_right_edge_scrolls_just_far_enough() {
        // The fourth tab (400..500) needs 100 more; the sixth (600..700) needs 300.
        assert_eq!(reveal(3, 0.0), -100.0);
        assert_eq!(reveal(5, 0.0), -300.0);
        // Partly hidden on the right: only the hidden part.
        assert_eq!(reveal(2, -50.0), -50.0);
        assert_eq!(reveal_offset(100.0, 400.0, 350.0, 450.0, 0.0, 400.0), -50.0);
    }

    #[test]
    fn a_tab_before_the_left_edge_scrolls_back_to_it() {
        assert_eq!(reveal(0, -300.0), 0.0);
        assert_eq!(reveal(4, -300.0), -300.0);
        assert_eq!(reveal(3, -350.0), -300.0);
    }

    #[test]
    fn the_offset_stays_within_what_the_strip_can_scroll() {
        assert_eq!(
            reveal_offset(100.0, 400.0, 900.0, 1000.0, 0.0, 400.0),
            -400.0
        );
        assert_eq!(reveal_offset(100.0, 400.0, 0.0, 100.0, 80.0, 400.0), 0.0);
        assert_eq!(reveal_offset(100.0, 400.0, 900.0, 1000.0, 0.0, -5.0), 0.0);
    }

    #[test]
    fn a_tab_wider_than_the_view_is_lined_up_on_the_left() {
        assert_eq!(
            reveal_offset(100.0, 200.0, 300.0, 450.0, 0.0, 1000.0),
            -200.0
        );
    }
}
