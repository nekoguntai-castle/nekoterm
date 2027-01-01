//! The tab strip above the terminal.

use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL, srem};
use crate::ui::tab_drag::{self, TabDrag, TabHooks};
use crate::ui::tab_number;
use gpui::{
    App, ClickEvent, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px,
};

pub const TAB_BAR_HEIGHT: f32 = 30.0;
/// Width of the vertical tab bar when `ui.tab_bar_position` is `"left"` or `"right"`.
pub const VERTICAL_TAB_BAR_WIDTH: f32 = 200.0;
/// Settings key for tab bar placement (`"top"`, `"left"`, or `"right"`).
pub const TAB_BAR_POSITION_KEY: &str = "ui.tab_bar_position";

/// Where the tab strip is mounted in the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabBarPosition {
    #[default]
    Top,
    Left,
    Right,
}

impl TabBarPosition {
    pub fn parse(s: &str) -> Self {
        match s {
            "left" => Self::Left,
            "right" => Self::Right,
            _ => Self::Top,
        }
    }

    pub fn serialize(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    pub fn chosen(s: &nekoterm_store::settings::AppSettings) -> Self {
        s.extra
            .get(TAB_BAR_POSITION_KEY)
            .and_then(|v| v.as_str())
            .map_or(Self::Top, Self::parse)
    }

    pub fn is_vertical(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
}

/// Compact tab width bounds for pinned tabs on the horizontal strip.
pub const TAB_PINNED_BASIS: f32 = 96.0;
pub const TAB_PINNED_MIN: f32 = 64.0;
pub const TAB_PINNED_MAX: f32 = 140.0;
/// The second row of a tmux session (`tmux_rows`): a little lower than the main row.
pub const TMUX_ROW_HEIGHT: f32 = 26.0;
/// The side of a session's earmark (`earmark`).
pub const EARMARK_SIZE: f32 = 9.0;

/// A tmux session's earmark: a filled triangle in `color` folded across the top-left corner of
/// its parent (which must be `relative`), on the session's main-row tab and on each item of its
/// second row. Drawn before the left-edge mark bar, so a bookmark mark stays on top of it; the
/// parent's left padding keeps it clear of the label.
pub fn earmark(color: nekoterm_store::Color) -> impl IntoElement {
    let fill = hsla(color);
    div()
        .absolute()
        .top_0()
        .left_0()
        .w(px(EARMARK_SIZE))
        .h(px(EARMARK_SIZE))
        .child(
            gpui::canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let o = bounds.origin;
                    let s = px(EARMARK_SIZE);
                    let mut b = gpui::PathBuilder::fill();
                    b.move_to(o);
                    b.line_to(gpui::point(o.x + s, o.y));
                    b.line_to(gpui::point(o.x, o.y + s));
                    b.close();
                    if let Ok(path) = b.build() {
                        window.paint_path(path, fill);
                    }
                },
            )
            .size_full(),
        )
}

/// The width a tab starts from, the least it shrinks to (then the strip scrolls) and the most it
/// grows to when there is room.
pub const TAB_BASIS: f32 = 160.0;
pub const TAB_MIN: f32 = 110.0;
pub const TAB_MAX: f32 = 280.0;
/// Horizontal scroll distance per `<` / `>` click when the tab strip overflows.
pub const TAB_SCROLL_STEP: f32 = 180.0;

pub fn is_overflowing(max_offset_width: f32) -> bool {
    max_offset_width > 0.5
}

/// Compute whether the tab strip overflows its unshrunk width (the width available to the tab row
/// when overflow controls are absent) from the laid-out row width and scroll `max_offset`.
///
/// When `was_overflowing` is false, `row_width == unshrunk_width`, so `max_offset_width > 0.5`
/// indicates overflow. When `was_overflowing` is true, the overflow controls shrink `row_width`
/// while `row_width + max_offset_width == content_width` (when `max_offset_width > 0`), so
/// comparing `content_width > unshrunk_width + 0.5` uses the exact same threshold with zero
/// hysteresis.
pub fn strip_overflowing(
    was_overflowing: bool,
    unshrunk_width: f32,
    row_width: f32,
    max_offset_width: f32,
) -> bool {
    if unshrunk_width <= 0.5 || row_width <= 0.5 {
        return is_overflowing(max_offset_width);
    }
    if !was_overflowing {
        is_overflowing(max_offset_width)
    } else if max_offset_width <= 0.5 {
        false
    } else {
        row_width + max_offset_width > unshrunk_width + 0.5
    }
}

pub fn can_scroll_left(offset_x: f32) -> bool {
    offset_x < -0.5
}

pub fn can_scroll_right(offset_x: f32, max_offset_width: f32) -> bool {
    max_offset_width > 0.5 && offset_x > -(max_offset_width - 0.5)
}

pub fn step_scroll_offset(current_x: f32, delta_x: f32, max_offset_width: f32) -> f32 {
    (current_x + delta_x).clamp(-max_offset_width.max(0.0), 0.0)
}

/// Build the `ContextMenu` items for the overflowing tab-picker dropdown.
pub fn tab_picker_items(tabs: &[TabSpec], active: usize) -> Vec<crate::ui::menu::MenuItem> {
    picker_items(tabs, active, |i| Some(format!("#{}", i + 1)))
}

fn picker_items(
    tabs: &[TabSpec],
    active: usize,
    number: impl Fn(usize) -> Option<String>,
) -> Vec<crate::ui::menu::MenuItem> {
    use crate::tab_activity::Activity;
    use crate::ui::menu::MenuItem;
    tabs.iter()
        .enumerate()
        .map(|(i, t)| {
            let mark = if i == active { "\u{2713} " } else { "  " };
            let clean = crate::ui::display::title_text(&t.title, "tab");
            let mut label = format!("{mark}{clean}");
            if t.attention {
                label.push_str(" [!]");
            } else {
                match t.activity {
                    Activity::Bell => label.push_str(" [bell]"),
                    Activity::Output => label.push_str(" \u{2022}"),
                    Activity::None => {}
                }
            }
            let item = MenuItem::new(format!("pick_tab:{}", t.id), label);
            match number(i) {
                Some(n) => item.shortcut(n),
                None => item,
            }
        })
        .collect()
}

/// The picker with the tab numbers given (`numbers[i]`: the main-row number of tab `i`, as the
/// number keys count them; None for a tab the main row leaves out, such as a tmux window).
pub fn tab_picker_items_numbered(
    tabs: &[TabSpec],
    active: usize,
    numbers: &[Option<u8>],
) -> Vec<crate::ui::menu::MenuItem> {
    picker_items(tabs, active, |i| {
        numbers.get(i).copied().flatten().map(|n| format!("#{n}"))
    })
}

/// How a tab's zoom pill is rendered in the tab strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ZoomBadge {
    /// Tab is not zoomed.
    #[default]
    None,
    /// Tab is zoomed but not currently the shown workspace tab (e.g. a background tab, or a
    /// tmux gateway tab while one of its second-row windows is shown): passive `"zoomed"` marker.
    Passive,
    /// Tab is zoomed and currently the shown workspace tab: clickable `"unzoom"` action pill.
    Interactive,
}

impl ZoomBadge {
    pub const fn is_zoomed(self) -> bool {
        !matches!(self, Self::None)
    }

    pub const fn label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Passive => Some("zoomed"),
            Self::Interactive => Some("unzoom"),
        }
    }

    const MAX_LABEL_LEN: usize = 6;
}

/// Lightweight tab group badge metadata carried on a [`TabSpec`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabGroupBadge {
    pub id: u64,
    pub name: String,
    pub color: nekoterm_store::Color,
    pub collapsed: bool,
    /// Number of tabs in this group on the strip (for `"Name (N)"` when collapsed).
    pub count: usize,
}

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
    /// Whether the tab shows one pane of several (`Tab::zoom_indicator`) and whether clicking its
    /// badge unzooms it (`Interactive` only when this exact workspace tab is shown).
    pub zoom: ZoomBadge,
    /// Native virtual tab mirrored from a `tmux -CC` window: renders a compact `"tmux"` badge.
    pub tmux: bool,
    /// The entry of a tmux session in the main row (its gateway tab): a `"tmux · N"` badge and an
    /// earmark in the session's colour in the top-left corner, whether or not the tab is active.
    pub session: Option<SessionSpec>,
    /// The tab's place among the workspace's tabs: the slot a drag over it means. The strip may
    /// leave tabs out (a session's windows), so this is not its place in the strip.
    pub slot: usize,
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
    /// Pinned tab: compact width, subtle pin indicator, no inline close button, close protection.
    pub pinned: bool,
    /// Optional tab group accent & header metadata.
    pub group: Option<TabGroupBadge>,
}

/// What a tmux session's main-row entry shows besides its title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSpec {
    /// How many tmux windows the session has (the badge says it in words, never by colour alone).
    pub windows: usize,
    /// The session's earmark colour (`tmux_rows::session_color`), the same as its second row's.
    pub color: nekoterm_store::Color,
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

/// The tab's tooltip with its marks said in words on the last lines: "Pinned" when pinned, the
/// attention mark ("A pane needs you"), then the activity mark ("New output", "Bell").
pub fn tab_tooltip(base: &str, attention: bool, activity: crate::tab_activity::Activity) -> String {
    tab_tooltip_full(base, false, attention, activity)
}

/// Like [`tab_tooltip`], also appending `"Pinned"` when the tab is pinned.
pub fn tab_tooltip_full(
    base: &str,
    pinned: bool,
    attention: bool,
    activity: crate::tab_activity::Activity,
) -> String {
    let mut s = base.to_string();
    if pinned {
        s.push('\n');
        s.push_str("Pinned");
    }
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
pub(crate) fn activity_mark(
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

/// The room a tab's label keeps however many marks and badges the tab has: a few letters and the
/// ellipsis ("work…").
pub const LABEL_MIN: f32 = 48.0;

/// Number of base-10 digits required to format `n` (zero allocations).
fn decimal_digits(mut n: usize) -> usize {
    let mut digits = 1;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// The narrowest a tab may get: [`TAB_MIN`], or more when its marks and badges (fixed widths)
/// would leave its label less than [`LABEL_MIN`]. A tmux session entry with an activity dot used
/// to share the strip like a plain tab and had no room left for its title at all (rc.4 on-screen
/// run, 1400 px window). Text widths are estimated on the generous side (0.6 em a character);
/// a tab only gets wider than it needs, never narrower.
pub fn tab_min_width(t: &TabSpec, numbered: bool) -> f32 {
    const GAP: f32 = 8.0; // `gap_2`
    const PADDING: f32 = 24.0; // `px_3`
    // "tmux · " has 7 Unicode scalar values ('t','m','u','x',' ','·',' ').
    const TMUX_SESSION_PREFIX_CHARS: usize = 7;
    let text = |chars: usize, size: f32| chars as f32 * size * 0.6;
    let chip = |chars: usize| 8.0 + 2.0 + text(chars, 10.0); // px 4, border 1, 10 px text
    let mut sum = 0.0f32;
    let mut count = 0usize;
    let mut push = |w: f32| {
        sum += w;
        count += 1;
    };
    if t.pinned {
        push(8.0); // subtle pin indicator
    }
    if numbered {
        push(text(1, 11.0));
    }
    if t.attention {
        push(text(1, 13.0));
    }
    if t.kind_icon.is_some() {
        push(crate::ui::icons::SIZE);
    }
    if let Some(b) = t.mark.badge.as_ref() {
        push(chip(b.chars().count().min(12)));
    }
    if t.private {
        push(14.0); // the mask
    }
    if t.activity.tooltip().is_some() {
        push(ACTIVITY_BOX);
    }
    push(if t.pinned { 28.0 } else { LABEL_MIN });
    if t.private {
        push(chip("Private".len()));
    }
    if t.tmux || t.session.is_some() {
        let badge = match &t.session {
            Some(s) => TMUX_SESSION_PREFIX_CHARS + decimal_digits(s.windows),
            None => "tmux".len(),
        };
        push(chip(badge));
    }
    if t.zoom.is_zoomed() {
        push(chip(ZoomBadge::MAX_LABEL_LEN));
    }
    if !t.pinned {
        push(8.0 + text(1, 13.0)); // the close button: px_1 and "×"
    }
    let gaps = GAP * count.saturating_sub(1) as f32;
    let floor = if t.pinned { TAB_PINNED_MIN } else { TAB_MIN };
    (sum + gaps + PADDING).max(floor)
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
    hooks: &TabHooks,
    scroll: &gpui::ScrollHandle,
    overflow: bool,
    on_overflow: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let p = *p;
    // An open tooltip says what the tab says now (the marks change while the pointer rests).
    // Compute each tab's tooltip once as a `SharedString` and share it between the live table and
    // the tab element's tooltip builder.
    let owner_id = hooks.window_id.as_u64();
    let tab_tips: Vec<gpui::SharedString> = tabs
        .iter()
        .map(|t| {
            gpui::SharedString::from(tab_tooltip_full(
                &t.tooltip,
                t.pinned,
                t.attention,
                t.activity,
            ))
        })
        .collect();
    crate::ui::tooltip::set_live_group_for_owner(
        LIVE_TAB,
        owner_id,
        tabs.iter()
            .zip(tab_tips.iter())
            .map(|(t, tip)| (t.id, tip.clone())),
    );
    crate::ui::tooltip::set_live_group_for_owner(
        LIVE_ACTIVITY,
        owner_id,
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
    // Drag slots are places among the workspace's tabs (the strip may leave some out): a drop
    // after the last tab shown lands right after it.
    let slot_len = tabs.last().map_or(0, |t| t.slot + 1);
    let is_hidden_by_group = |i: usize, t: &TabSpec| {
        !t.pinned && i != active && t.group.as_ref().is_some_and(|g| g.collapsed)
    };
    let visible_slots: Vec<usize> = tabs
        .iter()
        .enumerate()
        .filter(|(i, t)| !is_hidden_by_group(*i, t))
        .map(|(_, t)| t.slot)
        .collect();
    let mut vis_pos = 0usize;
    let mut last_group_header: Option<u64> = None;
    for ((i, t), tab_tip) in tabs.iter().enumerate().zip(tab_tips) {
        if !t.pinned
            && let Some(g) = &t.group
            && last_group_header != Some(g.id)
        {
            last_group_header = Some(g.id);
            let gid = g.id;
            let on_toggle = hooks.on_toggle_group.clone();
            let g_color = g.color;
            let label = if g.collapsed {
                format!("{} ({})", g.name, g.count)
            } else {
                g.name.clone()
            };
            let tip = if g.collapsed {
                format!("Expand group {} ({} tabs)", g.name, g.count)
            } else {
                format!("Collapse group {}", g.name)
            };
            row = row.child(
                div()
                    .id(gpui::ElementId::Name(
                        format!("tab-group-pill-{gid}-{i}").into(),
                    ))
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .h(srem(TAB_BAR_HEIGHT - 6.0))
                    .my(px(2.0))
                    .mx(px(3.0))
                    .px(px(7.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(g_color))
                    .bg(crate::ui::palette::hsla_a(g_color, 0.18))
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text))
                    .cursor_pointer()
                    .hover(move |s| s.bg(crate::ui::palette::hsla_a(g_color, 0.30)))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(tip, p))
                    .child(div().size(px(6.0)).rounded_full().bg(hsla(g_color)))
                    .child(label)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, w, cx| {
                        on_toggle(gid, w, cx);
                        cx.stop_propagation();
                    }),
            );
        } else if t.pinned || t.group.is_none() {
            last_group_header = None;
        }
        if is_hidden_by_group(i, t) {
            continue;
        }
        let next_slot = visible_slots
            .get(vis_pos + 1)
            .copied()
            .unwrap_or(t.slot + 1);
        vis_pos += 1;
        let is_active = i == active;
        let (sel, close, mid) = (on_select.clone(), on_close.clone(), on_close.clone());
        let rename = hooks.on_rename.clone();
        let unzoom = hooks.on_unzoom.clone();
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
        let numbered = hooks.numbers && tab_number::label(i, tabs.len()).is_some();
        let min_w = tab_min_width(t, numbered);
        let mut tab = div()
            .id(("tab", tid))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .h(srem(TAB_BAR_HEIGHT - 2.0))
            .px(px(if t.pinned { 8.0 } else { 12.0 }))
            .min_w(px(min_w))
            .text_size(srem(T_BODY))
            .cursor_pointer()
            .border_b_2()
            // A plain inactive tab is the strip itself: see-through with it.
            .bg(if !is_active && tint.is_none() {
                p.chrome_inner(p.panel)
            } else {
                hsla(tab_bg)
            })
            .text_color(hsla(tab_fg))
            .border_color(if is_active {
                hsla(p.accent)
            } else {
                p.chrome_inner(p.panel)
            })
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
        if t.pinned {
            tab = tab
                .flex_none()
                .flex_basis(px(TAB_PINNED_BASIS))
                .max_w(px(TAB_PINNED_MAX.max(min_w)));
        } else {
            tab = tab
                .flex_grow()
                .flex_shrink()
                .flex_basis(px(TAB_BASIS))
                .max_w(px(TAB_MAX.max(min_w)));
        }
        // The activity mark is said in words too: the tab's tooltip ends with it.
        tab = tab.tooltip(crate::ui::tooltip::chrome_tooltip_live(
            (LIVE_TAB, tid),
            tab_tip,
            p,
        ));
        if let Some(g) = &t.group {
            // Thin top colour accent bar marking group membership.
            tab = tab.relative().child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(2.5))
                    .bg(hsla(g.color)),
            );
        }
        if let Some(s) = &t.session {
            // The session's earmark in the top-left corner, active or not, under the mark bar
            // (added next) so a bookmark mark is never hidden; the underline is untouched.
            tab = tab.relative().child(earmark(s.color));
        }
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
        // gpui takes one hover style per element (a second one panics in debug builds), so it is
        // chosen here and set once below.
        let mut hover_bg = if is_active { tab_bg } else { p.hover };
        if let Some(l) = look {
            let base = if is_active { p.raised } else { p.panel };
            let tinted = base.mix(private_purple(), l.tint);
            tab = tab.bg(hsla(tinted)).border_color(hsla(if is_active {
                private_purple()
            } else {
                p.panel.mix(private_purple(), 0.5)
            }));
            hover_bg = base.mix(private_purple(), l.tint + 0.08);
        }
        tab = tab.hover(move |s| s.bg(hsla(hover_bg)));
        if is_active && focused {
            tab = tab.border_1().border_color(hsla(p.focus_ring));
        }
        if t.pinned {
            tab = tab.child(
                div()
                    .id(("tab-pin", tid))
                    .flex_none()
                    .text_size(px(9.0))
                    .text_color(hsla(p.accent_fg))
                    .child("\u{25c6}"),
            );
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
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.text_dim))
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("Private"),
            );
        }
        if t.tmux || t.session.is_some() {
            let badge = match &t.session {
                Some(s) => format!("tmux \u{b7} {}", s.windows),
                None => "tmux".to_string(),
            };
            tab = tab.child(
                div()
                    .id(("tab-tmux", tid))
                    .flex_none()
                    .px(px(4.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.accent))
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.accent_fg))
                    .child(badge),
            );
        }
        if let Some(label) = t.zoom.label() {
            let mut badge = div()
                .id(("tab-zoomed", tid))
                .debug_selector(move || format!("tab-zoomed-{tid}"))
                .flex_none()
                .px(px(4.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.accent))
                .text_size(srem(T_CAPTION))
                .text_color(hsla(p.accent_fg))
                .child(label);
            if t.zoom == ZoomBadge::Interactive {
                badge = badge
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(
                        hooks.unzoom_tip.clone(),
                        p,
                    ))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, w, cx| {
                        unzoom(tid, w, cx);
                        cx.stop_propagation();
                    });
            }
            tab = tab.child(badge);
        }
        if !t.pinned {
            tab = tab.child(
                div()
                    .id(("tab-close", tid))
                    .flex_none()
                    .px_1()
                    .rounded(px(R_CONTROL))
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
        }
        let drag = TabDrag {
            source_window: hooks.window_id,
            tab_id: tid,
            title: t.title.clone(),
        };
        row = row.child(tab_drag::attach_tab(
            tab, t.slot, next_slot, slot_len, drag, hooks, &p,
        ));
    }
    let row = tab_drag::attach_row(
        row.child(crate::ui::titlebar::attach_drag_region(
            tab_drag::trailing_space(slot_len, hooks, &p),
            hooks.titlebar,
        )),
        hooks,
    );
    let p_hover = hooks.on_pane_hover.clone();
    let p_drop = hooks.on_pane_new_drop.clone();
    let f_hover = hooks.on_pane_hover.clone();
    let f_drop = hooks.on_pane_new_drop.clone();
    let new_hl = hooks.pane_new_highlight;
    let new_menu_right = hooks.on_new_menu.clone();
    let new_menu_left = hooks.on_new_menu.clone();
    let max_off = f32::from(scroll.max_offset().width);
    let cur_x = f32::from(scroll.offset().x);
    let cur_y = scroll.offset().y;
    let scroll_measure = scroll.clone();
    let measure = gpui::canvas(
        move |bounds, _, _| bounds,
        move |bounds, _, window, cx| {
            let unshrunk = (f32::from(bounds.size.width) - TAB_BAR_HEIGHT).max(0.0);
            let row_w = f32::from(scroll_measure.bounds().size.width);
            let max_off_now = f32::from(scroll_measure.max_offset().width);
            let next = strip_overflowing(overflow, unshrunk, row_w, max_off_now);
            if next != overflow {
                on_overflow(next, window, cx);
            }
        },
    )
    .absolute()
    .size_full();
    let mut strip = div()
        .id("tab-bar")
        .relative()
        .flex()
        .flex_row()
        .w_full()
        .h(srem(TAB_BAR_HEIGHT))
        .flex_none()
        .items_end()
        .bg(p.chrome_inner(p.panel))
        .child(measure)
        .child(row);
    if overflow {
        let left_ok = can_scroll_left(cur_x);
        let right_ok = can_scroll_right(cur_x, max_off);
        let (scroll_l, scroll_r) = (scroll.clone(), scroll.clone());
        let on_picker = hooks.on_picker.clone();
        let nav_btn =
            |btn_id: &'static str, label: &'static str, enabled: bool, tip: &'static str| {
                let mut b = div()
                    .id(btn_id)
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(22.0))
                    .h(srem(TAB_BAR_HEIGHT - 2.0))
                    .text_size(srem(T_SMALL))
                    .text_color(hsla(if enabled { p.text_dim } else { p.disabled_fg }))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(tip, p))
                    .child(label);
                if enabled {
                    b = b
                        .cursor_pointer()
                        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)));
                }
                b
            };
        strip = strip
            .child(
                nav_btn("tab-scroll-left", "\u{2039}", left_ok, "Scroll tabs left").on_click(
                    move |_, w, _| {
                        if left_ok {
                            let next = step_scroll_offset(cur_x, TAB_SCROLL_STEP, max_off);
                            scroll_l.set_offset(gpui::point(px(next), cur_y));
                            w.refresh();
                        }
                    },
                ),
            )
            .child(
                nav_btn(
                    "tab-scroll-right",
                    "\u{203a}",
                    right_ok,
                    "Scroll tabs right",
                )
                .on_click(move |_, w, _| {
                    if right_ok {
                        let next = step_scroll_offset(cur_x, -TAB_SCROLL_STEP, max_off);
                        scroll_r.set_offset(gpui::point(px(next), cur_y));
                        w.refresh();
                    }
                }),
            )
            .child(
                div()
                    .id("tab-picker")
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(2.0))
                    .px(px(6.0))
                    .h(srem(TAB_BAR_HEIGHT - 2.0))
                    .cursor_pointer()
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                    .tooltip(crate::ui::tooltip::chrome_tooltip("All open tabs", p))
                    .child(format!("{} \u{25be}", tabs.len()))
                    .on_click(move |e: &ClickEvent, w, cx| {
                        on_picker(e.position(), w, cx);
                    }),
            );
    }
    // Where "+" was painted: the menu opens under it and a second click on it closes the menu
    // (`menu::toggle_click_closed_menu`, the same rule as the bookmarks header's "+").
    let new_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>> = Default::default();
    let (new_bounds_l, new_bounds_r) = (new_bounds.clone(), new_bounds.clone());
    let mut new_btn = div()
        .id("tab-new")
        .debug_selector(|| "tab-new".to_string())
        .relative()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(srem(TAB_BAR_HEIGHT))
        .h(srem(TAB_BAR_HEIGHT - 2.0))
        .cursor_pointer()
        .text_size(srem(16.0))
        .text_color(hsla(if new_hl { p.accent_fg } else { p.text_dim }))
        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
        .child("+")
        .child(
            gpui::canvas(move |b, _, _| new_bounds.set(b), |_, _, _, _| {})
                .absolute()
                .size_full(),
        )
        .tooltip(crate::ui::tooltip::chrome_tooltip(hooks.new_tip.clone(), p))
        // One "+" for everything new (the owner: a "+" that opened a shell beside a chevron that
        // did more was a miss). Left or right click opens the menu: "New tab" (selected, so
        // Enter takes it), the shells, Quick connect, Containers, Discover hosts, layouts.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev: &ClickEvent, w, cx| {
            // The press, not the release: a click made of the press that closed the menu
            // opens nothing (`menu::toggle_click_closed_menu`).
            new_menu_left(
                new_bounds_l.get(),
                crate::ui::menu::press_position(ev),
                w,
                cx,
            );
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, move |ev, w, cx| {
            new_menu_right(new_bounds_r.get(), ev.position, w, cx);
            cx.stop_propagation();
        })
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
    let strip = strip.child(new_btn);
    tab_drag::attach_pane_bar(strip, hooks)
}

/// Vertical tab bar strip mounted on the left or right edge of the window body when
/// `ui.tab_bar_position` is `"left"` or `"right"`.
#[allow(clippy::too_many_arguments)]
pub fn vertical_tab_strip(
    id: &'static str,
    tabs: &[TabSpec],
    active: usize,
    on_left: bool,
    p: &Palette,
    on_select: impl Fn(u64, &mut Window, &mut App) + Clone + 'static,
    on_close: impl Fn(u64, &mut Window, &mut App) + Clone + 'static,
    hooks: &TabHooks,
    scroll: &gpui::ScrollHandle,
) -> impl IntoElement {
    let p = *p;
    let owner_id = hooks.window_id.as_u64();
    let tab_tips: Vec<gpui::SharedString> = tabs
        .iter()
        .map(|t| {
            gpui::SharedString::from(tab_tooltip_full(
                &t.tooltip,
                t.pinned,
                t.attention,
                t.activity,
            ))
        })
        .collect();
    crate::ui::tooltip::set_live_group_for_owner(
        LIVE_TAB,
        owner_id,
        tabs.iter()
            .zip(tab_tips.iter())
            .map(|(t, tip)| (t.id, tip.clone())),
    );
    crate::ui::tooltip::set_live_group_for_owner(
        LIVE_ACTIVITY,
        owner_id,
        tabs.iter()
            .filter_map(|t| t.activity.tooltip().map(|a| (t.id, a.into()))),
    );

    let slot_len = tabs.last().map_or(0, |t| t.slot + 1);
    let is_hidden_by_group = |i: usize, t: &TabSpec| {
        !t.pinned && i != active && t.group.as_ref().is_some_and(|g| g.collapsed)
    };
    let visible_slots: Vec<usize> = tabs
        .iter()
        .enumerate()
        .filter(|(i, t)| !is_hidden_by_group(*i, t))
        .map(|(_, t)| t.slot)
        .collect();
    let mut vis_pos = 0usize;
    let has_pinned = tabs.iter().any(|t| t.pinned);
    let mut pinned_box = div().flex().flex_col().gap(px(2.0)).p(px(4.0));
    let mut list_box = div()
        .id(id)
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .gap(px(2.0))
        .p(px(4.0))
        .overflow_y_scroll()
        .track_scroll(scroll);

    let mut last_group_header: Option<u64> = None;
    for ((i, t), tab_tip) in tabs.iter().enumerate().zip(tab_tips) {
        let is_active = i == active;
        if !t.pinned
            && let Some(g) = &t.group
            && last_group_header != Some(g.id)
        {
            last_group_header = Some(g.id);
            let gid = g.id;
            let on_toggle = hooks.on_toggle_group.clone();
            let g_color = g.color;
            let chevron = if g.collapsed { "\u{25b8}" } else { "\u{25be}" };
            let label = if g.collapsed {
                format!("{chevron} {} ({})", g.name, g.count)
            } else {
                format!("{chevron} {}", g.name)
            };
            list_box = list_box.child(
                div()
                    .id(gpui::ElementId::Name(
                        format!("vtab-group-{gid}-{i}").into(),
                    ))
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .px(px(6.0))
                    .py(px(3.0))
                    .rounded(px(R_CONTROL))
                    .bg(crate::ui::palette::hsla_a(g_color, 0.14))
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text))
                    .cursor_pointer()
                    .hover(move |s| s.bg(crate::ui::palette::hsla_a(g_color, 0.24)))
                    .child(div().size(px(6.0)).rounded_full().bg(hsla(g_color)))
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, w, cx| {
                        on_toggle(gid, w, cx);
                        cx.stop_propagation();
                    }),
            );
        } else if t.pinned || t.group.is_none() {
            last_group_header = None;
        }
        if is_hidden_by_group(i, t) {
            continue;
        }

        let tid = t.id;
        let next_slot = visible_slots
            .get(vis_pos + 1)
            .copied()
            .unwrap_or(t.slot + 1);
        vis_pos += 1;
        let (sel, close, mid) = (on_select.clone(), on_close.clone(), on_close.clone());
        let rename = hooks.on_rename.clone();
        let unzoom = hooks.on_unzoom.clone();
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
        let look = private_look(t.private, is_active);
        let mut row = div()
            .id(("vtab", tid))
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .h(px(28.0))
            .px(px(8.0))
            .rounded(px(R_CONTROL))
            .border_l_2()
            .border_color(if let Some(g) = &t.group {
                hsla(g.color)
            } else if is_active {
                hsla(p.accent)
            } else {
                p.chrome_inner(p.panel)
            })
            .bg(if !is_active && tint.is_none() {
                p.chrome_inner(p.panel)
            } else {
                hsla(tab_bg)
            })
            .text_size(srem(T_BODY))
            .text_color(hsla(tab_fg))
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(if is_active { tab_bg } else { p.hover })))
            .tooltip(crate::ui::tooltip::chrome_tooltip_live(
                (LIVE_TAB, tid),
                tab_tip,
                p,
            ))
            .on_click(move |e: &ClickEvent, w, cx| {
                sel(tid, w, cx);
                if e.click_count() >= 2 {
                    rename(tid, w, cx);
                }
            })
            .on_mouse_down(MouseButton::Middle, move |_, w, cx| {
                mid(tid, w, cx);
                cx.stop_propagation();
            });
        if let Some(l) = look {
            let base = if is_active { p.raised } else { p.panel };
            let tinted = base.mix(private_purple(), l.tint);
            row = row
                .bg(hsla(tinted))
                .hover(move |s| s.bg(hsla(base.mix(private_purple(), l.tint + 0.08))));
        }
        if t.pinned {
            row = row.child(
                div()
                    .flex_none()
                    .text_size(px(9.0))
                    .text_color(hsla(p.accent_fg))
                    .child("\u{25c6}"),
            );
        }
        if hooks.numbers
            && let Some(n) = tab_number::label(i, tabs.len())
        {
            row = row.child(tab_number::view(n, &p));
        }
        if t.attention {
            row = row.child(div().flex_none().text_color(hsla(p.warn)).child("\u{25cf}"));
        }
        if let Some(tip) = t.activity.tooltip() {
            row = row.child(activity_mark(tid, t.activity, tip, tab_bg, &p));
        }
        let secondary = t
            .secondary
            .as_ref()
            .map(|s| crate::ui::ellipsis::Secondary {
                text: format!("\u{00b7} {s}").into(),
                size: px(11.0),
                color: hsla(p.text_dim),
            });
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .child(crate::ui::ellipsis::ellipsis_line(title.into(), secondary)),
        );
        if t.private {
            row = row.child(
                div()
                    .flex_none()
                    .px(px(4.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.text_dim))
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("Private"),
            );
        }
        if let Some(label) = t.zoom.label() {
            let mut badge = div()
                .id(("vtab-zoomed", tid))
                .flex_none()
                .px(px(4.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.accent))
                .text_size(srem(T_CAPTION))
                .text_color(hsla(p.accent_fg))
                .child(label);
            if t.zoom == ZoomBadge::Interactive {
                badge = badge
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, w, cx| {
                        unzoom(tid, w, cx);
                        cx.stop_propagation();
                    });
            }
            row = row.child(badge);
        }
        if !t.pinned {
            row = row.child(
                div()
                    .id(("vtab-close", tid))
                    .flex_none()
                    .px_1()
                    .rounded(px(R_CONTROL))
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
        }
        let drag = TabDrag {
            source_window: hooks.window_id,
            tab_id: tid,
            title: t.title.clone(),
        };
        let wrapped =
            tab_drag::attach_vertical_tab(row, t.slot, next_slot, slot_len, drag, hooks, &p);
        if t.pinned {
            pinned_box = pinned_box.child(wrapped);
        } else {
            list_box = list_box.child(wrapped);
        }
    }
    list_box = list_box.child(tab_drag::vertical_trailing_space(slot_len, hooks, &p));

    let new_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>> = Default::default();
    let (new_bounds_l, new_bounds_r) = (new_bounds.clone(), new_bounds.clone());
    let new_menu_left = hooks.on_new_menu.clone();
    let new_menu_right = hooks.on_new_menu.clone();
    let new_btn = div()
        .id("vtab-new")
        .relative()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .w_full()
        .h(px(30.0))
        .border_t_1()
        .border_color(hsla(p.border))
        .cursor_pointer()
        .text_size(srem(T_SMALL))
        .text_color(hsla(p.text_dim))
        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
        .child("+ New tab")
        .child(
            gpui::canvas(move |b, _, _| new_bounds.set(b), |_, _, _, _| {})
                .absolute()
                .size_full(),
        )
        .tooltip(crate::ui::tooltip::chrome_tooltip(hooks.new_tip.clone(), p))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |ev: &ClickEvent, w, cx| {
            new_menu_left(
                new_bounds_l.get(),
                crate::ui::menu::press_position(ev),
                w,
                cx,
            );
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, move |ev, w, cx| {
            new_menu_right(new_bounds_r.get(), ev.position, w, cx);
            cx.stop_propagation();
        });

    let mut rail = div()
        .id("vertical-tab-bar")
        .flex()
        .flex_col()
        .flex_none()
        .w(px(VERTICAL_TAB_BAR_WIDTH))
        .h_full()
        .bg(p.chrome(p.panel))
        .border_color(hsla(p.border));
    rail = if on_left {
        rail.border_r_1()
    } else {
        rail.border_l_1()
    };
    if has_pinned {
        rail = rail.child(pinned_box.border_b_1().border_color(hsla(p.border)));
    }
    rail = rail.child(list_box).child(new_btn);
    let rail = tab_drag::attach_row(rail, hooks);
    tab_drag::attach_pane_bar(rail, hooks)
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
            zoom: ZoomBadge::None,
            tmux: false,
            session: None,
            slot: 0,
            activity: Default::default(),
            tint,
            mark: crate::tab_mark::Mark::NONE,
            private,
            pinned: false,
            group: None,
        }
    }

    #[test]
    fn a_session_entry_with_an_activity_dot_keeps_room_for_its_title() {
        // rc.4 on-screen run: at 1400 px the strip gave the session entry about 150 px; its
        // number, dot, "tmux · 3" badge and close button left nothing for "main · …".
        let mut s = spec(false, None);
        s.session = Some(SessionSpec {
            windows: 3,
            color: nekoterm_store::Color::new(212, 94, 153),
        });
        s.activity = crate::tab_activity::Activity::Output;
        let with_dot = tab_min_width(&s, true);
        assert!(with_dot >= 190.0, "{with_dot}");
        s.activity = Default::default();
        let without = tab_min_width(&s, true);
        assert!(
            with_dot > without,
            "the dot takes its own room, not the label's"
        );
        // A plain tab keeps the strip's own minimum.
        assert!(tab_min_width(&spec(false, None), false) <= TAB_MIN);
        assert!(tab_min_width(&spec(false, None), true) < TAB_MIN + 1.0);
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
    use super::*;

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

    #[test]
    fn overflow_scroll_helpers_clamp_and_track_edges() {
        assert!(!is_overflowing(0.0));
        assert!(!is_overflowing(0.4));
        assert!(is_overflowing(12.0));

        assert!(!can_scroll_left(0.0));
        assert!(can_scroll_left(-10.0));
        assert!(can_scroll_right(0.0, 200.0));
        assert!(!can_scroll_right(-200.0, 200.0));
        assert!(!can_scroll_right(0.0, 0.0));

        assert_eq!(step_scroll_offset(0.0, -180.0, 300.0), -180.0);
        assert_eq!(step_scroll_offset(-180.0, -180.0, 300.0), -300.0);
        assert_eq!(step_scroll_offset(-100.0, 180.0, 300.0), 0.0);
    }

    #[test]
    fn strip_overflow_flips_without_hysteresis() {
        let content_width = 600.0f32;
        let controls_width = 84.0f32;

        // At exact fit (unshrunk == 600.0): false -> false
        assert!(!strip_overflowing(false, 600.0, 600.0, 0.0));
        // Narrow by 1px (599.0): false -> true
        assert!(strip_overflowing(false, 599.0, 599.0, 1.0));
        // Now controls are rendered (84px): row_width = 599 - 84 = 515, max_off = 85 -> stays true
        assert!(strip_overflowing(true, 599.0, 515.0, 85.0));
        // Widen back by 1px to 600.0 (controls still rendered on this frame: row_width = 516, max_off = 84):
        // flips back to false at the EXACT same 600.0 threshold!
        assert!(!strip_overflowing(true, 600.0, 516.0, 84.0));
        // Even with 10px of controls width removed (row_width = 516, content < 600): false
        assert!(!strip_overflowing(
            true,
            content_width,
            content_width - controls_width,
            controls_width - 10.0
        ));
        assert!(!strip_overflowing(true, 700.0, 616.0, 0.0));
    }

    #[test]
    fn tab_picker_items_mark_active_and_activity_and_use_stable_tab_ids() {
        use crate::tab_activity::Activity;
        let mk = |id: u64, title: &str, attention: bool, activity: Activity| TabSpec {
            id,
            title: title.into(),
            tooltip: title.into(),
            secondary: None,
            modified: false,
            kind_icon: None,
            attention,
            zoom: ZoomBadge::None,
            tmux: false,
            session: None,
            slot: 0,
            activity,
            tint: None,
            mark: crate::tab_mark::Mark::NONE,
            private: false,
            pinned: false,
            group: None,
        };
        let specs = vec![
            mk(10, "bash", false, Activity::None),
            mk(20, "prod\n\u{202e}web", false, Activity::Bell),
            mk(30, "db", true, Activity::Output),
            mk(40, "logs", false, Activity::Output),
        ];
        let items = tab_picker_items(&specs, 1);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].id, "pick_tab:10");
        assert!(items[0].label.starts_with("  bash"));
        assert_eq!(items[0].shortcut.as_deref(), Some("#1"));
        assert_eq!(items[1].id, "pick_tab:20");
        assert!(items[1].label.starts_with("\u{2713} "));
        assert!(items[1].label.contains("[bell]"));
        assert!(!items[1].label.contains('\n') && !items[1].label.contains('\u{202e}'));
        assert_eq!(items[2].id, "pick_tab:30");
        assert!(items[2].label.contains("[!]"));
        assert_eq!(items[3].id, "pick_tab:40");
        assert!(items[3].label.contains('\u{2022}'));
    }

    #[test]
    fn the_picker_numbers_are_the_number_keys_and_a_window_has_none() {
        let mk = |id: u64, title: &str| TabSpec {
            id,
            title: title.into(),
            tooltip: title.into(),
            secondary: None,
            modified: false,
            kind_icon: None,
            attention: false,
            zoom: ZoomBadge::None,
            tmux: false,
            session: None,
            slot: 0,
            activity: Default::default(),
            tint: None,
            mark: crate::tab_mark::Mark::NONE,
            private: false,
            pinned: false,
            group: None,
        };
        let specs = vec![mk(1, "a"), mk(2, "s"), mk(10, "s \u{203a} 1 w"), mk(3, "b")];
        let numbers = [Some(1), Some(2), None, Some(3)];
        let items = tab_picker_items_numbered(&specs, 0, &numbers);
        assert_eq!(items[1].shortcut.as_deref(), Some("#2"));
        assert_eq!(
            items[2].shortcut, None,
            "a window is not a number key's target"
        );
        assert_eq!(
            items[3].shortcut.as_deref(),
            Some("#3"),
            "b is the third main-row tab"
        );
        assert_eq!(items[2].id, "pick_tab:10");
    }

    #[test]
    fn zoom_badge_distinguishes_none_passive_and_interactive_and_reserves_width() {
        assert!(!ZoomBadge::None.is_zoomed());
        assert_eq!(ZoomBadge::None.label(), None);
        assert!(ZoomBadge::Passive.is_zoomed());
        assert_eq!(ZoomBadge::Passive.label(), Some("zoomed"));
        assert!(ZoomBadge::Interactive.is_zoomed());
        assert_eq!(ZoomBadge::Interactive.label(), Some("unzoom"));

        let mut base = TabSpec {
            id: 1,
            title: "t".into(),
            tooltip: "t".into(),
            secondary: None,
            modified: false,
            kind_icon: None,
            attention: false,
            zoom: ZoomBadge::None,
            tmux: false,
            session: None,
            slot: 0,
            activity: Default::default(),
            tint: None,
            mark: crate::tab_mark::Mark::NONE,
            private: false,
            pinned: false,
            group: None,
        };
        let plain_w = tab_min_width(&base, true);
        base.zoom = ZoomBadge::Passive;
        let passive_w = tab_min_width(&base, true);
        base.zoom = ZoomBadge::Interactive;
        let interactive_w = tab_min_width(&base, true);
        assert!(
            passive_w > plain_w,
            "zoom badge must reserve width ({passive_w} <= {plain_w})"
        );
        assert_eq!(
            passive_w, interactive_w,
            "switching between zoomed and unzoom must not change tab min width"
        );
    }

    #[test]
    fn decimal_digits_matches_formatted_length() {
        for n in [
            0usize,
            1,
            9,
            10,
            11,
            99,
            100,
            999,
            1000,
            999_999,
            usize::MAX,
        ] {
            assert_eq!(decimal_digits(n), n.to_string().len(), "n={n}");
        }
        assert_eq!("tmux \u{b7} ".chars().count(), 7);
    }

    #[test]
    fn tab_min_width_zero_alloc_matches_reference_across_combinations() {
        fn reference_tab_min_width(t: &TabSpec, numbered: bool) -> f32 {
            const GAP: f32 = 8.0;
            const PADDING: f32 = 24.0;
            let text = |chars: usize, size: f32| chars as f32 * size * 0.6;
            let chip = |chars: usize| 8.0 + 2.0 + text(chars, 10.0);
            let mut parts: Vec<f32> = Vec::new();
            if numbered {
                parts.push(text(1, 11.0));
            }
            if t.attention {
                parts.push(text(1, 13.0));
            }
            if t.kind_icon.is_some() {
                parts.push(crate::ui::icons::SIZE);
            }
            if let Some(b) = t.mark.badge.as_ref() {
                parts.push(chip(b.chars().count().min(12)));
            }
            if t.private {
                parts.push(14.0);
            }
            if t.activity.tooltip().is_some() {
                parts.push(ACTIVITY_BOX);
            }
            parts.push(LABEL_MIN);
            if t.private {
                parts.push(chip("Private".len()));
            }
            if t.tmux || t.session.is_some() {
                let badge = match &t.session {
                    Some(s) => format!("tmux \u{b7} {}", s.windows).chars().count(),
                    None => "tmux".len(),
                };
                parts.push(chip(badge));
            }
            if t.zoom.is_zoomed() {
                parts.push(chip(ZoomBadge::MAX_LABEL_LEN));
            }
            parts.push(8.0 + text(1, 13.0));
            let gaps = GAP * parts.len().saturating_sub(1) as f32;
            (parts.iter().sum::<f32>() + gaps + PADDING).max(TAB_MIN)
        }

        let sessions = [
            None,
            Some(SessionSpec {
                windows: 0,
                color: nekoterm_store::Color::new(10, 20, 30),
            }),
            Some(SessionSpec {
                windows: 9,
                color: nekoterm_store::Color::new(10, 20, 30),
            }),
            Some(SessionSpec {
                windows: 10,
                color: nekoterm_store::Color::new(10, 20, 30),
            }),
            Some(SessionSpec {
                windows: 123,
                color: nekoterm_store::Color::new(10, 20, 30),
            }),
        ];
        for numbered in [false, true] {
            for attention in [false, true] {
                for private in [false, true] {
                    for tmux in [false, true] {
                        for zoom in [ZoomBadge::None, ZoomBadge::Passive, ZoomBadge::Interactive] {
                            for activity in [
                                crate::tab_activity::Activity::None,
                                crate::tab_activity::Activity::Output,
                                crate::tab_activity::Activity::Bell,
                            ] {
                                for session in &sessions {
                                    let mut mark = crate::tab_mark::Mark::NONE;
                                    if attention {
                                        mark.badge = Some("PROD".into());
                                    }
                                    let spec = TabSpec {
                                        id: 1,
                                        title: "host".into(),
                                        tooltip: "host".into(),
                                        secondary: None,
                                        modified: false,
                                        kind_icon: private.then_some("S"),
                                        attention,
                                        zoom,
                                        tmux,
                                        session: session.clone(),
                                        slot: 0,
                                        activity,
                                        tint: None,
                                        mark,
                                        private,
                                        pinned: false,
                                        group: None,
                                    };
                                    assert_eq!(
                                        tab_min_width(&spec, numbered).to_bits(),
                                        reference_tab_min_width(&spec, numbered).to_bits(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tab_bar_position_parses_and_round_trips() {
        assert_eq!(TabBarPosition::parse("top"), TabBarPosition::Top);
        assert_eq!(TabBarPosition::parse("left"), TabBarPosition::Left);
        assert_eq!(TabBarPosition::parse("right"), TabBarPosition::Right);
        assert_eq!(TabBarPosition::parse("unknown"), TabBarPosition::Top);
        assert!(!TabBarPosition::Top.is_vertical());
        assert!(TabBarPosition::Left.is_vertical());
        assert!(TabBarPosition::Right.is_vertical());
        assert_eq!(TabBarPosition::Left.serialize(), "left");
        assert_eq!(
            tab_tooltip_full("prod", true, false, crate::tab_activity::Activity::None),
            "prod\nPinned"
        );
    }
}
