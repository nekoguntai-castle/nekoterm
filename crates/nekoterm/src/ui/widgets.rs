//! Stateless widgets: button, checkbox, radio group, segmented control, labelled rows.
//! State lives in the owning view; the widgets only draw it and report clicks.
//! Each is a tab stop with a visible focus ring, and Enter/Space activates it when
//! focused (gpui turns those keys into a keyboard `ClickEvent`).

use crate::ui::palette::{Palette, hsla};
use gpui::{
    AnyElement, App, ClickEvent, Div, ElementId, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, px,
};

// Layout probes for the Settings sweep test (`settings_ui/layout_sweep.rs`). A selector is only
// built inside the `debug_selector` closure, which gpui runs in test builds alone, so a release
// build allocates nothing. Each form row and segmented control gets a number from a per-thread
// counter; the parts of one row share it. The test resets the counter before every draw.
thread_local! {
    static PROBE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PROBE_SEGMENTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PROBE_EPOCH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// What the test needs to name a row or control in a message: (kind, number, text).
    #[cfg(test)]
    static PROBE_TEXT: std::cell::RefCell<Vec<(&'static str, usize, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The number of the item being built: taken from `counter` by the first part that asks.
fn probe_number(
    counter: &'static std::thread::LocalKey<std::cell::Cell<usize>>,
    mine: &std::cell::Cell<Option<usize>>,
) -> usize {
    mine.get().unwrap_or_else(|| {
        let n = counter.with(|c| {
            let n = c.get();
            c.set(n + 1);
            n
        });
        mine.set(Some(n));
        n
    })
}

/// Which draw the numbers belong to: a name from an earlier draw never matches a later one
/// (gpui keeps the bounds of names a frame no longer has).
pub(crate) fn probe_epoch() -> usize {
    PROBE_EPOCH.with(|c| c.get())
}

/// Start numbering again from 0 (the test calls it before each draw).
#[cfg(test)]
pub(crate) fn reset_probe_numbers() {
    PROBE_ROWS.with(|c| c.set(0));
    PROBE_SEGMENTED.with(|c| c.set(0));
    PROBE_EPOCH.with(|c| c.set(c.get() + 1));
    PROBE_TEXT.with(|t| t.borrow_mut().clear());
}

/// Remember the text (label or id) of probe `n` of `kind`.
#[cfg(test)]
fn note_probe_text(kind: &'static str, n: usize, text: String) {
    PROBE_TEXT.with(|t| t.borrow_mut().push((kind, n, text)));
}

/// The label of form row `n` or the id of segmented control `n` of the last draw.
#[cfg(test)]
pub(crate) fn probe_text(kind: &'static str, n: usize) -> Option<String> {
    PROBE_TEXT.with(|t| {
        t.borrow()
            .iter()
            .rev()
            .find(|(k, i, _)| *k == kind && *i == n)
            .map(|(_, _, s)| s.clone())
    })
}

/// How many form rows and segmented controls were built since the last reset.
#[cfg(test)]
pub(crate) fn probe_counts() -> (usize, usize) {
    (
        PROBE_ROWS.with(|c| c.get()),
        PROBE_SEGMENTED.with(|c| c.get()),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Danger,
    /// Borderless, for toolbars and small inline actions.
    Ghost,
}

/// Width of the keyboard focus ring in pixels.
pub const RING_WIDTH: f32 = 2.0;

/// Give a stateful element the standard focus ring.
pub fn focus_ring<E: InteractiveElement + Styled + StatefulInteractiveElement>(
    el: E,
    p: &Palette,
) -> E {
    let ring = hsla(p.focus_ring);
    el.focus(move |mut s| {
        // Outside the element, so a selected state drawn on its own border or fill stays visible
        // inside the ring; 2 px, and layout does not move.
        s.box_shadow = Some(vec![gpui::BoxShadow {
            color: ring,
            offset: gpui::point(px(0.0), px(0.0)),
            blur_radius: px(0.0),
            spread_radius: px(RING_WIDTH),
        }]);
        s
    })
}

/// Focus ring for an element whose parent clips what is drawn outside it (a scroll area, a
/// full-width list row): the element's own edge takes the ring colour (inside, never clipped)
/// and the outside ring is added where there is room. Do not use it for an element whose
/// selected state is its border colour.
pub fn focus_ring_edge<E: InteractiveElement + Styled + StatefulInteractiveElement>(
    el: E,
    p: &Palette,
) -> E {
    let ring = hsla(p.focus_ring);
    el.focus(move |mut s| {
        s.border_color = Some(ring);
        s.box_shadow = Some(vec![gpui::BoxShadow {
            color: ring,
            offset: gpui::point(px(0.0), px(0.0)),
            blur_radius: px(0.0),
            spread_radius: px(RING_WIDTH),
        }]);
        s
    })
}

/// Focus ring drawn only inside the element: its (2 px) border takes the ring colour. For
/// the segments of [`segmented`], whose box clips everything outside the segments.
pub fn focus_ring_inside<E: InteractiveElement + Styled + StatefulInteractiveElement>(
    el: E,
    p: &Palette,
) -> E {
    let ring = hsla(p.focus_ring);
    el.focus(move |s| s.border_color(ring))
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    enabled: bool,
    p: &Palette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    // A disabled button is the same flat neutral for every kind (never a red or blue fill with a
    // dimmed label): a flat fill offset from the dialog, a plain 1 px edge, the disabled label.
    let (bg, fg, border) = if !enabled {
        (p.disabled_bg, p.disabled_fg, p.border)
    } else {
        match kind {
            ButtonKind::Primary => (p.accent, p.accent_text, p.accent),
            ButtonKind::Danger => (p.danger, crate::ui::palette::text_on(p.danger), p.danger),
            ButtonKind::Secondary => (p.raised, p.text, p.border),
            ButtonKind::Ghost => (p.raised, p.text, p.raised),
        }
    };
    let hover = if kind == ButtonKind::Ghost || kind == ButtonKind::Secondary {
        p.hover
    } else {
        bg.mix(p.text, 0.12)
    };
    let mut b = div()
        .id(id)
        .px(px(12.0))
        .py(px(4.0))
        .min_h(px(26.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .border_1()
        .border_color(hsla(border))
        .bg(hsla(bg))
        .text_color(hsla(fg))
        .text_size(px(13.0))
        .child(label.into());
    if enabled {
        b = b
            .tab_index(0)
            .cursor_pointer()
            .hover(move |s| s.bg(hsla(hover)))
            .on_click(on_click);
        focus_ring(b, p)
    } else {
        // Still focusable: a button that gets disabled while it has the keyboard (Import after
        // it ran) must not leave the dialog with no focused element (Esc would go nowhere).
        focus_ring(
            b.tab_index(0)
                .cursor(gpui::CursorStyle::OperationNotAllowed),
            p,
        )
    }
}

/// Check box with a label. `checked` is the owner's state; the click handler flips it.
pub fn checkbox(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    checked: bool,
    enabled: bool,
    p: &Palette,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let boxed = div()
        .size(px(16.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.0))
        .border_1()
        .border_color(hsla(if !enabled {
            p.disabled_fg
        } else if checked {
            p.accent
        } else {
            p.text_dim
        }))
        .bg(hsla(if !enabled {
            p.disabled_bg
        } else if checked {
            p.accent
        } else {
            p.input_bg
        }))
        .text_color(hsla(if enabled {
            p.accent_text
        } else {
            p.disabled_fg
        }))
        .text_size(px(12.0))
        .child(if checked { "\u{2713}" } else { "" });
    let mut row = div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(8.0))
        .py(px(2.0))
        .px(px(2.0))
        .rounded(px(4.0))
        .border_1()
        .border_color(hsla(p.raised))
        .text_color(hsla(p.text))
        .text_size(px(13.0))
        .child(boxed)
        .child(label.into());
    if enabled {
        row = row.tab_index(0).cursor_pointer().on_click(on_toggle);
        focus_ring(row, p)
    } else {
        focus_ring(
            row.tab_index(0)
                .text_color(hsla(p.disabled_fg))
                .cursor(gpui::CursorStyle::OperationNotAllowed),
            p,
        )
    }
}

/// One radio option; the owner draws a column or row of them.
pub fn radio(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    p: &Palette,
    on_pick: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let dot = div()
        .size(px(16.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .border_1()
        .border_color(hsla(if selected { p.accent } else { p.text_dim }))
        .child(div().size(px(8.0)).rounded(px(4.0)).bg(hsla(if selected {
            p.accent
        } else {
            p.input_bg
        })));
    let row = div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(8.0))
        .py(px(2.0))
        .px(px(2.0))
        .rounded(px(4.0))
        .border_1()
        .border_color(hsla(p.raised))
        .text_color(hsla(p.text))
        .text_size(px(13.0))
        .tab_index(0)
        .cursor_pointer()
        .on_click(on_pick)
        .child(dot)
        .child(label.into());
    focus_ring(row, p)
}

/// A row of mutually exclusive buttons. `options` are (label, selected, handler) built by the owner.
///
/// The bordered box hugs its segments: it is a flex item of an outer row, so it is never wider
/// than its segments (no empty space after the last one) and never cuts a label off. When the
/// column is narrower than all the segments, they wrap onto a second line inside the box.
pub fn segmented(
    id: impl Into<ElementId>,
    p: &Palette,
    segments: Vec<AnyElement>,
) -> Stateful<Div> {
    let mut boxed = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .min_w(px(0.0))
        .max_w_full()
        .rounded(px(4.0))
        .border_1()
        .border_color(hsla(p.border))
        .overflow_hidden()
        .debug_selector(|| "segmented-box".to_string());
    for s in segments {
        boxed = boxed.child(s);
    }
    let mine = std::cell::Cell::new(None);
    let id: ElementId = id.into();
    let probe_id = id.clone();
    div()
        .id(id)
        .flex()
        .flex_row()
        .debug_selector(|| {
            let n = probe_number(&PROBE_SEGMENTED, &mine);
            let _ = &probe_id;
            #[cfg(test)]
            note_probe_text("segmented", n, probe_id.to_string());
            format!("segmented-wrap-{}-{n}", probe_epoch())
        })
        .child(boxed)
}

/// [`segmented`] for a flex row: it keeps the width of its segments and never shrinks or wraps
/// (the row is the caller's to size). Use [`segmented`] itself in a form row, where the column's
/// width is the limit and the control wraps inside it.
pub fn segmented_fit(
    id: impl Into<ElementId>,
    p: &Palette,
    segments: Vec<AnyElement>,
) -> Stateful<Div> {
    segmented(id, p, segments).flex_none()
}

/// One segment of [`segmented`].
pub fn segment(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    p: &Palette,
    on_pick: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let label: SharedString = label.into();
    let selector_label = label.clone();
    let el = div()
        .id(id)
        .debug_selector(move || format!("segment-{selector_label}"))
        .flex_none()
        .whitespace_nowrap()
        .px(px(9.0))
        .py(px(3.0))
        .text_size(px(13.0))
        .bg(hsla(if selected { p.accent } else { p.input_bg }))
        .text_color(hsla(if selected { p.accent_text } else { p.text }))
        .border_2()
        .border_color(hsla(if selected { p.accent } else { p.input_bg }))
        .tab_index(0)
        .cursor_pointer()
        .on_click(on_pick)
        .child(label);
    focus_ring_inside(el, p).into_any_element()
}

/// `label` on the left, the control on the right; `hint` below in the dim colour.
pub fn form_row(
    label: impl Into<SharedString>,
    hint: Option<SharedString>,
    control: impl IntoElement,
    p: &Palette,
) -> Div {
    build_form_row(label.into(), hint, control, p, false)
}

/// [`form_row`] with the control on its own line under the label and hint, as wide as the row.
/// For a control that needs more than the control column holds (a segmented control with long
/// labels): it would wrap, or be cut off.
pub fn form_row_stacked(
    label: impl Into<SharedString>,
    hint: Option<SharedString>,
    control: impl IntoElement,
    p: &Palette,
) -> Div {
    build_form_row(label.into(), hint, control, p, true)
}

fn build_form_row(
    label: SharedString,
    hint: Option<SharedString>,
    control: impl IntoElement,
    p: &Palette,
    stacked: bool,
) -> Div {
    let mine = std::cell::Cell::new(None);
    let probe = |part: &str| {
        format!(
            "form-{part}-{}-{}",
            probe_epoch(),
            probe_number(&PROBE_ROWS, &mine)
        )
    };
    let mut left = div().flex().flex_col().flex_none().pt(px(4.0));
    left = if stacked {
        left.w_full()
    } else {
        left.w(px(190.0))
    };
    let mut left = left.debug_selector(|| probe("left")).child(
        div()
            .text_size(px(13.0))
            .text_color(hsla(p.text))
            .debug_selector(|| {
                let name = probe("label");
                #[cfg(test)]
                note_probe_text("row", probe_number(&PROBE_ROWS, &mine), label.to_string());
                name
            })
            .child(label),
    );
    if let Some(h) = hint {
        left = left.child(
            div()
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .debug_selector(|| probe("hint"))
                .child(h),
        );
    }
    let row = div()
        .flex()
        .gap(px(12.0))
        .py(px(4.0))
        .debug_selector(|| probe("row"))
        .child(left);
    let control = div()
        .min_w(px(0.0))
        .debug_selector(|| probe("control"))
        .child(control);
    if stacked {
        row.flex_col()
            .gap(px(2.0))
            .child(control.w_full().pb(px(2.0)))
    } else {
        row.flex_row().child(control.flex_1())
    }
}

pub fn section_title(text: impl Into<SharedString>, p: &Palette) -> Div {
    div()
        .pt(px(10.0))
        .pb(px(4.0))
        .text_size(px(12.0))
        .text_color(hsla(p.accent_fg))
        .child(text.into())
}

/// Inline validation / status message under a field.
pub fn message(text: impl Into<SharedString>, color: nekoterm_store::Color) -> Div {
    div()
        .text_size(px(12.0))
        .text_color(hsla(color))
        .child(text.into())
}

/// A message area that always takes the height of `lines` lines, filled or not, so a dialog
/// does not grow, re-centre and move its buttons from under the pointer when a message appears.
pub fn message_slot(text: Option<(SharedString, nekoterm_store::Color)>, lines: usize) -> Div {
    let slot = div().flex_none().min_h(px(16.0 * lines as f32));
    match text {
        Some((t, c)) => slot.child(message(t, c)),
        None => slot,
    }
}

/// A small coloured label ("NekoTerm", "SERVER").
pub fn badge(
    text: impl Into<SharedString>,
    bg: nekoterm_store::Color,
    fg: nekoterm_store::Color,
) -> Div {
    div()
        .px(px(8.0))
        .py(px(1.0))
        .rounded(px(3.0))
        .bg(hsla(bg))
        .text_color(hsla(fg))
        .text_size(px(12.0))
        .child(text.into())
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use gpui::{Bounds, Context, Pixels, Render, TestAppContext, VisualTestContext, size};

    /// A window holding `form_row("Option", None, segmented(..))`, as Settings lays it out.
    struct Probe {
        labels: &'static [&'static str],
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            let segs = self
                .labels
                .iter()
                .enumerate()
                .map(|(i, l)| segment(("seg", i), *l, i == 0, &p, |_, _, _| {}))
                .collect();
            div().size_full().child(form_row(
                "Option",
                None,
                segmented("seg-test", &p, segs),
                &p,
            ))
        }
    }

    /// Open a window `width` wide and return the bounds of the bordered box and of each segment.
    fn lay_out(
        cx: &mut TestAppContext,
        width: f32,
        labels: &'static [&'static str],
    ) -> (Bounds<Pixels>, Vec<Bounds<Pixels>>) {
        let (_, cx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| Probe { labels });
        cx.simulate_resize(size(px(width), px(400.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let boxed = cx.debug_bounds("segmented-box").expect("box laid out");
        let segs = labels
            .iter()
            .map(|l| {
                let name: &'static str = Box::leak(format!("segment-{l}").into_boxed_str());
                cx.debug_bounds(name).expect("segment laid out")
            })
            .collect();
        (boxed, segs)
    }

    #[gpui::test]
    fn the_box_hugs_its_segments_when_there_is_room(cx: &mut TestAppContext) {
        let (boxed, segs) = lay_out(cx, 900.0, &["None", "Mica", "Mica Alt", "Acrylic"]);
        let last = segs.last().expect("segments");
        // The box ends one border width after the last segment: no empty space.
        let gap = boxed.right() - last.right();
        assert!(
            gap >= px(0.0) && gap <= px(2.0),
            "empty space after the last segment: box right {:?}, last segment right {:?}",
            boxed.right(),
            last.right()
        );
    }

    #[gpui::test]
    fn a_narrow_column_wraps_instead_of_cutting_a_label(cx: &mut TestAppContext) {
        let labels: &'static [&'static str] = &["Stable", "Release candidates", "Nightly builds"];
        let (boxed, segs) = lay_out(cx, 400.0, labels);
        for (l, s) in labels.iter().zip(&segs) {
            assert!(
                s.right() <= boxed.right(),
                "segment {l:?} is clipped: segment {s:?}, box {boxed:?}"
            );
        }
        assert!(
            segs.last().map(|s| s.origin.y) > segs.first().map(|s| s.origin.y),
            "segments did not wrap: {segs:?}"
        );
    }

    /// A flex row (as the quick-connect bar and the forwarding card lay out): a fixed label, then
    /// the control. The row is narrower than label + segments.
    struct RowProbe;

    impl Render for RowProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            let segs = ["Local", "Remote", "Dynamic"]
                .iter()
                .enumerate()
                .map(|(i, l)| segment(("row-seg", i), *l, i == 0, &p, |_, _, _| {}))
                .collect();
            div().size_full().child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_none().w(px(120.0)).child("When it exists"))
                    .child(segmented_fit("row-test", &p, segs)),
            )
        }
    }

    #[gpui::test]
    fn a_control_in_a_narrow_flex_row_keeps_its_width_and_does_not_wrap(cx: &mut TestAppContext) {
        let (_, cx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| RowProbe);
        // Wide enough for the label and about half of the segments.
        cx.simulate_resize(size(px(200.0), px(400.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let boxed = cx.debug_bounds("segmented-box").expect("box laid out");
        let segs: Vec<_> = ["Local", "Remote", "Dynamic"]
            .iter()
            .map(|l| {
                let name: &'static str = Box::leak(format!("segment-{l}").into_boxed_str());
                cx.debug_bounds(name).expect("segment laid out")
            })
            .collect();
        assert!(
            segs.iter().all(|s| s.origin.y == segs[0].origin.y),
            "the segments wrapped: {segs:?}"
        );
        let sum = segs.iter().fold(px(0.0), |a, s| a + s.size.width);
        assert!(
            boxed.size.width >= sum,
            "the box shrank below its segments: box {boxed:?}, segments {segs:?}"
        );
    }
}
