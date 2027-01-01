//! Stateless widgets: button, checkbox, radio group, segmented control, labelled rows.
//! State lives in the owning view; the widgets only draw it and report clicks.
//! Each is a tab stop with a visible focus ring, and Enter/Space activates it when
//! focused (gpui turns those keys into a keyboard `ClickEvent`).

use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_HEADING, T_SMALL, srem};
use gpui::{
    AnyElement, App, ClickEvent, Div, ElementId, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement,
    Styled, Window, canvas, div, px,
};
use std::rc::Rc;

// Layout probes for the Settings sweep test (`settings_ui/layout_sweep.rs`). Compiled only when
// the `layout-probe` feature is active (enabled via `nekoterm`'s non-Windows dev-dependencies),
// and recording text only after `reset_probe_numbers()` has bumped `PROBE_EPOCH` so production
// and `--all-targets` builds never accumulate unbounded TLS state.
#[cfg(feature = "layout-probe")]
thread_local! {
    static PROBE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PROBE_SEGMENTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PROBE_EPOCH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// What the test needs to name a row or control in a message: (kind, number, text).
    static PROBE_TEXT: std::cell::RefCell<Vec<(&'static str, usize, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The number of the item being built: taken from `counter` by the first part that asks.
#[cfg(feature = "layout-probe")]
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
#[cfg(feature = "layout-probe")]
#[doc(hidden)]
pub fn probe_epoch() -> usize {
    PROBE_EPOCH.with(|c| c.get())
}

/// Start numbering again from 0 (the test calls it before each draw).
#[cfg(feature = "layout-probe")]
#[doc(hidden)]
pub fn reset_probe_numbers() {
    PROBE_ROWS.with(|c| c.set(0));
    PROBE_SEGMENTED.with(|c| c.set(0));
    PROBE_EPOCH.with(|c| c.set(c.get() + 1));
    PROBE_TEXT.with(|t| t.borrow_mut().clear());
}

/// Remember the text (label or id) of probe `n` of `kind`.
#[cfg(feature = "layout-probe")]
fn note_probe_text(kind: &'static str, n: usize, text: String) {
    if probe_epoch() == 0 {
        return;
    }
    PROBE_TEXT.with(|t| t.borrow_mut().push((kind, n, text)));
}

/// The label of form row `n` or the id of segmented control `n` of the last draw.
#[cfg(feature = "layout-probe")]
#[doc(hidden)]
pub fn probe_text(kind: &'static str, n: usize) -> Option<String> {
    PROBE_TEXT.with(|t| {
        t.borrow()
            .iter()
            .rev()
            .find(|(k, i, _)| *k == kind && *i == n)
            .map(|(_, _, s)| s.clone())
    })
}

/// How many form rows and segmented controls were built since the last reset.
#[cfg(feature = "layout-probe")]
#[doc(hidden)]
pub fn probe_counts() -> (usize, usize) {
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

/// The gap between an element and its ring, in the colour of a dialog: it keeps the ring a crisp
/// line apart from the element (a primary button's fill and the ring do not run together).
pub const RING_GAP: f32 = 1.0;

/// Blur of the ring's shadow. gpui's shadow shader (DirectX and Vulkan alike) sums samples taken
/// over plus or minus three blurs, so a blur of 0 sums nothing and the shadow is not drawn at all:
/// every focus ring was invisible (rc.4 on-screen item 6). Half a pixel keeps the edge crisp (the
/// old 1 px blur read as a glow) while still being drawn.
pub const RING_BLUR: f32 = 0.5;

/// A focus ring of `width` px as a box shadow around the element (see [`RING_BLUR`]).
pub fn ring_shadow(color: gpui::Hsla, width: f32) -> gpui::BoxShadow {
    gpui::BoxShadow {
        color,
        offset: gpui::point(px(0.0), px(0.0)),
        blur_radius: px(RING_BLUR),
        spread_radius: px(width + RING_BLUR),
    }
}

/// Whether an element's own (base) style paints a fill that hides what is drawn under it.
fn has_own_fill(base: &gpui::StyleRefinement) -> bool {
    match &base.background {
        Some(gpui::Fill::Color(b)) => !b.is_transparent(),
        None => false,
    }
}

/// The focused style of the standard ring for an element whose base style is `base`.
///
/// gpui draws a box shadow as a whole blurred rectangle under the element, not as a frame: on an
/// element with no fill of its own the shadow shows through and floods it with the ring colour
/// (rc.4 second on-screen check, item 1: a focused check box row went black in Light and white in
/// Dark, its label unreadable). So the outside ring is only for elements with their own fill; an
/// element without one takes the ring colour on its own border instead (inside, never over the
/// content), which is why those elements keep a transparent border of the ring's width.
/// `edge` also colours the border of a filled element (see [`focus_ring_edge`]).
pub(crate) fn ring_refinement(
    base: &gpui::StyleRefinement,
    ring: gpui::Hsla,
    gap: gpui::Hsla,
    edge: bool,
) -> gpui::StyleRefinement {
    let mut s = gpui::StyleRefinement::default();
    if has_own_fill(base) {
        // gpui paints the shadows in order: the ring first, the gap over its inner part.
        s.box_shadow = Some(vec![
            ring_shadow(ring, RING_GAP + RING_WIDTH),
            ring_shadow(gap, RING_GAP),
        ]);
        if edge {
            s.border_color = Some(ring);
        }
    } else {
        s.border_color = Some(ring);
    }
    s
}

/// Give a stateful element the standard focus ring. Call it after the element's fill is set:
/// whether the ring goes outside or on the element's border depends on it ([`ring_refinement`]).
pub fn focus_ring<E: InteractiveElement + Styled + StatefulInteractiveElement>(
    mut el: E,
    p: &Palette,
) -> E {
    // Outside a filled element, so a selected state drawn on its own border or fill stays
    // visible inside the ring; 2 px, and layout does not move.
    if !p.focus_visible {
        return el;
    }
    let f = ring_refinement(el.style(), hsla(p.focus_ring), hsla(p.raised), false);
    el.focus(move |_| f)
}

/// Focus ring for an element whose parent clips what is drawn outside it (a scroll area, a
/// full-width list row): the element's own edge takes the ring colour (inside, never clipped)
/// and the outside ring is added where there is room. Do not use it for an element whose
/// selected state is its border colour.
pub fn focus_ring_edge<E: InteractiveElement + Styled + StatefulInteractiveElement>(
    mut el: E,
    p: &Palette,
) -> E {
    if !p.focus_visible {
        return el;
    }
    let f = ring_refinement(el.style(), hsla(p.focus_ring), hsla(p.raised), true);
    el.focus(move |_| f)
}

/// Focus ring drawn only inside the element: its (2 px) border takes the ring colour. For
/// the segments of [`segmented`], whose box clips everything outside the segments.
pub fn focus_ring_inside<E: InteractiveElement + Styled + StatefulInteractiveElement>(
    el: E,
    p: &Palette,
) -> E {
    if !p.focus_visible {
        return el;
    }
    let ring = hsla(p.focus_ring);
    el.focus(move |s| s.border_color(ring))
}

/// Corner radius of anything floating over the window (toasts, menus, the palette, dialogs).
pub const FLOAT_RADIUS: f32 = crate::ui::scale::R_FLOAT;

/// The shared look of a floating surface: the opaque dialog colour (`Palette::float`), a quiet
/// hairline, the floating radius and a soft, wide shadow with a faint contact shadow under it.
/// One look for toasts, menus, tooltips, the command palette and dialogs, so they read as one
/// family. Also as a method: [`FloatFrame::float_frame`].
pub fn float_frame<E: Styled>(mut el: E, p: &Palette, radius: f32) -> E {
    let a = if p.dark { 0.40 } else { 0.16 };
    el.style().box_shadow = Some(vec![
        gpui::BoxShadow {
            color: gpui::hsla(0.0, 0.0, 0.0, a * 0.6),
            offset: gpui::point(px(0.0), px(1.0)),
            blur_radius: px(2.0),
            spread_radius: px(0.0),
        },
        gpui::BoxShadow {
            color: gpui::hsla(0.0, 0.0, 0.0, a),
            offset: gpui::point(px(0.0), px(8.0)),
            blur_radius: px(24.0),
            spread_radius: px(0.0),
        },
    ]);
    el.bg(p.float(p.raised))
        .border_1()
        .border_color(hsla(p.edge))
        .rounded(px(radius))
}

/// [`float_frame`] as a method, so it can sit in a builder chain.
pub trait FloatFrame: Styled + Sized {
    fn float_frame(self, p: &Palette, radius: f32) -> Self {
        float_frame(self, p, radius)
    }
}
impl<E: Styled> FloatFrame for E {}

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
    let id: ElementId = id.into();
    // For tests: which buttons are drawn disabled. A caller's own selector replaces it.
    let disabled_as = (!enabled).then(|| format!("disabled-{id}"));
    let mut b = div()
        .id(id)
        .px(px(12.0))
        .py(px(4.0))
        .min_h(px(26.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(R_CONTROL))
        .border_1()
        .border_color(hsla(border))
        .bg(hsla(bg))
        .text_color(hsla(fg))
        .text_size(srem(T_BODY))
        .child(label.into());
    if let Some(name) = disabled_as {
        b = b.debug_selector(move || name);
    }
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

/// Builder for [`button`]: `Btn::secondary(id, label, p).enabled(ok).on(listener)` is exactly
/// `button(id, label, ButtonKind::Secondary, ok, p, listener)` (enabled unless `.enabled` says
/// otherwise).
pub struct Btn<'a> {
    id: ElementId,
    label: SharedString,
    kind: ButtonKind,
    enabled: bool,
    a11y: Option<crate::ui::a11y::A11yProps>,
    p: &'a Palette,
}

impl<'a> Btn<'a> {
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        kind: ButtonKind,
        p: &'a Palette,
    ) -> Self {
        Btn {
            id: id.into(),
            label: label.into(),
            kind,
            enabled: true,
            a11y: None,
            p,
        }
    }
    pub fn primary(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        p: &'a Palette,
    ) -> Self {
        Self::new(id, label, ButtonKind::Primary, p)
    }
    pub fn secondary(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        p: &'a Palette,
    ) -> Self {
        Self::new(id, label, ButtonKind::Secondary, p)
    }
    pub fn danger(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        p: &'a Palette,
    ) -> Self {
        Self::new(id, label, ButtonKind::Danger, p)
    }
    pub fn ghost(id: impl Into<ElementId>, label: impl Into<SharedString>, p: &'a Palette) -> Self {
        Self::new(id, label, ButtonKind::Ghost, p)
    }
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    /// Attach explicit semantic accessibility properties (defaults to Button role + label).
    pub fn a11y(mut self, props: crate::ui::a11y::A11yProps) -> Self {
        self.a11y = Some(props);
        self
    }
    /// Resolved semantic accessibility metadata for this button.
    pub fn a11y_props(&self) -> crate::ui::a11y::A11yProps {
        self.a11y
            .clone()
            .unwrap_or_else(|| crate::ui::a11y::A11yProps::button(self.label.clone()))
            .disabled(!self.enabled)
    }
    /// Build the button with its click handler.
    pub fn on(
        self,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        button(
            self.id,
            self.label,
            self.kind,
            self.enabled,
            self.p,
            on_click,
        )
    }
}

/// Semantic accessibility metadata for a [`checkbox`] widget.
pub fn checkbox_a11y(
    label: impl Into<SharedString>,
    checked: bool,
    enabled: bool,
) -> crate::ui::a11y::A11yProps {
    crate::ui::a11y::A11yProps::checkbox(label, checked).disabled(!enabled)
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
        .rounded(px(R_CONTROL))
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
        // No fill of its own (it sits on whatever ground the dialog has), so the focus ring is
        // this transparent 2 px border ([`ring_refinement`]); 1 px padding keeps the old size.
        .py(px(1.0))
        .px(px(1.0))
        .rounded(px(R_CONTROL))
        .border_2()
        .border_color(gpui::transparent_black())
        .text_color(hsla(p.text))
        .text_size(srem(T_BODY))
        .child(boxed)
        // The label wraps in a narrow column instead of running over what is beside it (rc.4
        // on-screen item 13: it ran under "Reset to default"). A bare text child cannot shrink:
        // gpui measures its smallest width as its whole width.
        .child(div().min_w_0().child(label.into()));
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
        .rounded_full()
        .border_1()
        .border_color(hsla(if selected { p.accent } else { p.text_dim }))
        .child(
            div()
                .size(px(8.0))
                .rounded(px(R_CONTROL))
                .bg(hsla(if selected { p.accent } else { p.input_bg })),
        );
    let row = div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(8.0))
        // No fill of its own (it sits on whatever ground the dialog has), so the focus ring is
        // this transparent 2 px border ([`ring_refinement`]); 1 px padding keeps the old size.
        .py(px(1.0))
        .px(px(1.0))
        .rounded(px(R_CONTROL))
        .border_2()
        .border_color(gpui::transparent_black())
        .text_color(hsla(p.text))
        .text_size(srem(T_BODY))
        .tab_index(0)
        .cursor_pointer()
        .on_click(on_pick)
        .child(dot)
        .child(label.into());
    focus_ring(row, p)
}

/// What choosing an item of a radio-style group does.
pub type PickFn = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// Key handling of a radio-style group (the segments of a segmented control, the colour
/// swatches): the group is one stop for Tab, which leaves it whichever item has the keyboard,
/// and the arrow keys move to the neighbouring item and choose it. `index` is the item that
/// has the keyboard; `picks` are the handlers of all items, in order. Every item stays a real
/// tab stop (so the arrows can move focus onto it); Tab walks past the others.
pub fn radio_keys(
    index: usize,
    picks: Rc<Vec<PickFn>>,
) -> impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static {
    move |ev, window, cx| {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        if m.control || m.alt || m.platform {
            return;
        }
        let n = picks.len();
        match (ks.key.as_str(), m.shift) {
            ("tab", shift) => {
                let steps = if shift { index + 1 } else { n - index };
                for _ in 0..steps {
                    crate::ui::focus::move_focus(window, cx, !shift);
                }
                cx.stop_propagation();
            }
            ("left" | "up", false) => {
                if index > 0 {
                    crate::ui::focus::move_focus(window, cx, false);
                    picks[index - 1](&ClickEvent::default(), window, cx);
                }
                cx.stop_propagation();
            }
            ("right" | "down", false) => {
                if index + 1 < n {
                    crate::ui::focus::move_focus(window, cx, true);
                    picks[index + 1](&ClickEvent::default(), window, cx);
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

/// One segment of [`segmented`], not built yet: the group needs all of them to wire the arrow
/// keys. A segment used on its own (`row.child(segment(..))`) is a plain button-like element.
pub struct Seg {
    id: ElementId,
    label: SharedString,
    selected: bool,
    pick: PickFn,
    palette: Palette,
    tooltip: Option<SharedString>,
    disabled: bool,
}

impl Seg {
    /// A tooltip for the segment.
    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Seg {
        self.tooltip = Some(text.into());
        self
    }

    /// Dimmed and not clickable (and not a tab stop); the tooltip says why.
    pub fn disabled(mut self, d: bool) -> Seg {
        self.disabled = d;
        self
    }

    fn build(self, group: Option<(usize, Rc<Vec<PickFn>>)>) -> Stateful<Div> {
        let p = self.palette;
        let selector_label = self.label.clone();
        let pick = self.pick.clone();
        // Two pixels of border, always: the box clips outside its segments, so the focus ring is
        // drawn on that border (`focus_ring_inside`) and nothing moves.
        let mut el = div()
            .id(self.id)
            .debug_selector(move || format!("segment-{selector_label}"))
            .flex_none()
            .whitespace_nowrap()
            .px(px(9.0))
            .py(px(3.0))
            .text_size(srem(T_BODY))
            .bg(hsla(if self.selected { p.accent } else { p.input_bg }))
            .text_color(hsla(if self.selected { p.accent_text } else { p.text }))
            .border_2()
            .border_color(hsla(if self.selected { p.accent } else { p.input_bg }))
            .child(self.label);
        if self.disabled {
            el = el.opacity(0.5);
        } else {
            el = el
                .tab_index(0)
                .cursor_pointer()
                .on_click(move |e, w, cx| pick(e, w, cx));
        }
        if let Some(t) = self.tooltip {
            el = crate::ui::tooltip::with_tooltip(el, t, p);
        }
        if self.disabled {
            return el;
        }
        let el = match group {
            Some((i, picks)) => el.on_key_down(radio_keys(i, picks)),
            None => el,
        };
        focus_ring_inside(el, &p)
    }
}

impl IntoElement for Seg {
    type Element = AnyElement;
    fn into_element(self) -> AnyElement {
        self.build(None).into_any_element()
    }
}

/// A row of mutually exclusive buttons, one tab stop with arrow keys (a radio group).
///
/// The bordered box hugs its segments: it is a flex item of an outer row, so it is never wider
/// than its segments (no empty space after the last one) and never cuts a label off. When the
/// column is narrower than all the segments, they wrap onto a second line inside the box.
pub fn segmented(id: impl Into<ElementId>, p: &Palette, segments: Vec<Seg>) -> Stateful<Div> {
    let mut boxed = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .min_w(px(0.0))
        .max_w_full()
        .rounded(px(R_CONTROL))
        .border_1()
        .border_color(hsla(p.border))
        .overflow_hidden()
        .debug_selector(|| "segmented-box".to_string());
    let picks: Rc<Vec<PickFn>> = Rc::new(segments.iter().map(|s| s.pick.clone()).collect());
    let grouped = segments.iter().all(|s| !s.disabled);
    for (i, s) in segments.into_iter().enumerate() {
        boxed = boxed.child(s.build(grouped.then(|| (i, picks.clone()))));
    }
    let id: ElementId = id.into();
    #[cfg(feature = "layout-probe")]
    let probe_id = id.clone();
    #[cfg(feature = "layout-probe")]
    let mine = std::cell::Cell::new(None);
    let wrap = div().id(id).flex().flex_row();
    #[cfg(feature = "layout-probe")]
    let wrap = wrap.debug_selector(|| {
        let n = probe_number(&PROBE_SEGMENTED, &mine);
        note_probe_text("segmented", n, probe_id.to_string());
        format!("segmented-wrap-{}-{n}", probe_epoch())
    });
    wrap.child(boxed)
}

/// [`segmented`] for a flex row: it keeps the width of its segments and never shrinks or wraps
/// (the row is the caller's to size). Use [`segmented`] itself in a form row, where the column's
/// width is the limit and the control wraps inside it.
pub fn segmented_fit(id: impl Into<ElementId>, p: &Palette, segments: Vec<Seg>) -> Stateful<Div> {
    segmented(id, p, segments).flex_none()
}

/// What a click on a segment of [`segment_bar`] does.
pub type SegPick = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// The compact segmented switch of a bar (the left panel's Show and Browse switches). The
/// selected segment has a check mark, the accent fill and the accent label; the room for the
/// check is kept on every segment and the weight never changes, so no segment changes width when
/// the selection moves (the bar does not jump). `items`: label, selected, what a click does.
pub fn segment_bar(
    id: &'static str,
    p: &Palette,
    items: Vec<(SharedString, bool, SegPick)>,
) -> Div {
    segment_bar_tips(id, p, items, |_| None)
}

/// [`segment_bar`] with a tooltip on the segments `tip` gives one for (by position).
pub fn segment_bar_tips(
    id: &'static str,
    p: &Palette,
    items: Vec<(SharedString, bool, SegPick)>,
    tip: impl Fn(usize) -> Option<SharedString>,
) -> Div {
    let last = items.len().saturating_sub(1);
    let mut bar = div().flex().flex_row().items_center().flex_none();
    for (ix, (label, selected, pick)) in items.into_iter().enumerate() {
        let hover = p.hover;
        let mut seg = div()
            .id((id, ix))
            .debug_selector(move || format!("{id}-seg-{ix}"))
            .h(px(22.0))
            .pl(px(4.0))
            .pr(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .whitespace_nowrap()
            .border_1()
            .border_color(hsla(p.border))
            .text_size(srem(T_SMALL))
            .cursor_pointer()
            // The check's place: the same width whether it holds the check or not.
            .child(
                div()
                    .w(px(12.0))
                    .flex_none()
                    .child(if selected { "\u{2713}" } else { "" }),
            )
            .child(label)
            .on_click(move |e, w, cx| pick(e, w, cx));
        if let Some(t) = tip(ix) {
            seg = seg.tooltip(crate::ui::tooltip::tooltip(t, *p));
        }
        if ix == 0 {
            seg = seg.rounded_l(px(4.0));
        }
        if ix == last {
            seg = seg.rounded_r(px(4.0));
        }
        seg = if selected {
            seg.bg(hsla(p.accent)).text_color(hsla(p.accent_text))
        } else {
            seg.bg(hsla(p.raised))
                .text_color(hsla(p.text))
                .hover(move |s| s.bg(hsla(hover)))
        };
        bar = bar.child(seg);
    }
    bar
}

/// One segment of [`segmented`].
pub fn segment(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    p: &Palette,
    on_pick: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Seg {
    Seg {
        id: id.into(),
        label: label.into(),
        selected,
        pick: Rc::new(on_pick),
        palette: *p,
        tooltip: None,
        disabled: false,
    }
}

/// Text that acts as a link: in the accent text colour (`accent_fg`, 4.5:1 on every ground),
/// underlined, with a focus ring.
pub fn link(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    p: &Palette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let colour = p.accent_fg;
    focus_ring(
        div()
            .id(id)
            .px(px(4.0))
            .py(px(1.0))
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(gpui::transparent_black())
            .text_size(srem(T_BODY))
            .text_color(hsla(colour))
            .underline()
            .tab_index(0)
            .cursor_pointer()
            .on_click(on_click)
            .child(label.into()),
        p,
    )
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
    #[cfg(feature = "layout-probe")]
    let mine = std::cell::Cell::new(None);
    #[cfg(feature = "layout-probe")]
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
        left.w(px(LABEL_COLUMN))
    };
    #[cfg(feature = "layout-probe")]
    {
        left = left.debug_selector(|| probe("left"));
    }
    let label_el = div().text_size(srem(T_BODY)).text_color(hsla(p.text));
    #[cfg(feature = "layout-probe")]
    let label_el = label_el.debug_selector(|| {
        let name = probe("label");
        note_probe_text("row", probe_number(&PROBE_ROWS, &mine), label.to_string());
        name
    });
    left = left.child(label_el.child(label));
    if let Some(h) = hint {
        let hint_el = div()
            .text_size(srem(T_CAPTION))
            .text_color(hsla(p.text_dim));
        #[cfg(feature = "layout-probe")]
        let hint_el = hint_el.debug_selector(|| probe("hint"));
        left = left.child(hint_el.child(h));
    }
    let row = div().flex().gap(px(12.0)).py(px(4.0));
    #[cfg(feature = "layout-probe")]
    let row = row.debug_selector(|| probe("row"));
    let row = row.child(left);
    let control_wrap = div().min_w(px(0.0));
    #[cfg(feature = "layout-probe")]
    let control_wrap = control_wrap.debug_selector(|| probe("control"));
    let control = control_wrap.child(control);
    let row = if stacked {
        row.flex_col()
            .gap(px(2.0))
            .child(control.w_full().pb(px(2.0)))
    } else {
        row.flex_row().child(control.flex_1())
    };
    scroll_on_focus(row)
}

/// A section heading: larger, semibold, in the text colour, with a rule under it. Control labels
/// (`form_row`) are regular weight and smaller, so the two never look alike.
pub fn section_title(text: impl Into<SharedString>, p: &Palette) -> Div {
    let text: SharedString = text.into();
    let probe = text.clone();
    div()
        .debug_selector(move || format!("section-title:{probe}"))
        .mt(px(12.0))
        .mb(px(4.0))
        .pb(px(3.0))
        .border_b_1()
        .border_color(hsla(p.border))
        .text_size(srem(T_HEADING))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(hsla(p.text))
        .child(text)
}

/// A row whose control sits in the control column, under no label: for a check box that carries
/// its own text. Same two columns as [`form_row`], so the controls line up.
pub fn control_row(control: impl IntoElement, p: &Palette) -> Div {
    let _ = p;
    div()
        .flex()
        .flex_row()
        .gap(px(12.0))
        .py(px(4.0))
        .child(div().w(px(LABEL_COLUMN)).flex_none())
        .child(div().min_w(px(0.0)).flex_1().child(control))
}

/// Width of the label column of every form row.
pub const LABEL_COLUMN: f32 = 190.0;

/// A collapsible section's header: a focusable bar with an arrow, the title and, when closed,
/// a short summary of what is inside. `open` is the owner's state; the click handler flips it.
pub fn collapsible_header(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    summary: Option<SharedString>,
    open: bool,
    p: &Palette,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let mut bar = div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(4.0))
        .py(px(3.0))
        .min_w(px(0.0))
        .overflow_hidden()
        .rounded(px(R_CONTROL))
        .border_1()
        .border_color(gpui::transparent_black())
        .text_size(srem(T_BODY))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(hsla(p.text))
        .tab_index(0)
        .cursor_pointer()
        .on_click(on_toggle)
        .child(
            div()
                .w(px(12.0))
                .flex_none()
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .child(if open { "\u{25be}" } else { "\u{25b8}" }),
        )
        .child(div().flex_none().child(title.into()));
    if let (false, Some(s)) = (open, summary) {
        // The summary shrinks and ends in an ellipsis rather than running past the row.
        bar = bar.child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(srem(T_SMALL))
                .font_weight(gpui::FontWeight::NORMAL)
                .text_color(hsla(p.text_dim))
                .child(s),
        );
    }
    div()
        .mt(px(12.0))
        .mb(px(4.0))
        .pb(px(3.0))
        .border_b_1()
        .border_color(hsla(p.border))
        .child(focus_ring(bar, p))
}

// ------------------------------------------------------------------ scroll to the focus

/// What a scrolling form needs to keep the focused row in view while the user tabs: one
/// non-tab-stop focus handle per row (it reports "focus is inside this row"), the scroll area,
/// and the row that was last scrolled to. Installed by the owner for the time it builds its
/// rows; `form_row` and [`scroll_on_focus`] take the handles in order.
struct RowFocus {
    handles: Vec<FocusHandle>,
    next: usize,
    scroll: ScrollHandle,
    last: Rc<std::cell::Cell<Option<usize>>>,
}

thread_local! {
    static ROW_FOCUS: std::cell::RefCell<Option<RowFocus>> = const { std::cell::RefCell::new(None) };
}

/// The owner's persistent part: handles that survive between frames, and the last row.
#[derive(Default)]
pub struct RowFocusPool {
    handles: Vec<FocusHandle>,
    last: Rc<std::cell::Cell<Option<usize>>>,
    /// Rows built in the previous frame (the pool is grown to cover them plus a margin).
    used: usize,
}

impl RowFocusPool {
    /// Start building rows: the rows built until [`RowFocusPool::finish`] scroll `scroll` to
    /// themselves when focus enters them.
    pub fn begin(&mut self, scroll: &ScrollHandle, cx: &mut App) {
        let want = self.used + 24;
        while self.handles.len() < want {
            self.handles.push(cx.focus_handle());
        }
        ROW_FOCUS.with(|r| {
            *r.borrow_mut() = Some(RowFocus {
                handles: self.handles.clone(),
                next: 0,
                scroll: scroll.clone(),
                last: self.last.clone(),
            })
        });
    }

    /// Stop; remembers how many rows were built.
    pub fn finish(&mut self) {
        ROW_FOCUS.with(|r| {
            if let Some(rf) = r.borrow_mut().take() {
                self.used = rf.next;
            }
        });
    }
}

/// Make `row` scroll into view when focus moves into it (a no-op outside an installed pool).
pub fn scroll_on_focus(row: Div) -> Div {
    let taken = ROW_FOCUS.with(|r| {
        let mut r = r.borrow_mut();
        let rf = r.as_mut()?;
        let i = rf.next;
        let h = rf.handles.get(i)?.clone();
        rf.next += 1;
        Some((i, h, rf.scroll.clone(), rf.last.clone()))
    });
    let Some((i, handle, scroll, last)) = taken else {
        return row;
    };
    let h2 = handle.clone();
    row.track_focus(&handle)
        // The handle only reports "the focus is inside this row": a press on the row must not move
        // the keyboard to it (this runs before gpui's own focus-on-press of the handle).
        .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
            window.prevent_default()
        })
        .relative()
        .child(
            canvas(
                move |bounds, window, cx| {
                    if h2.contains_focused(window, cx) {
                        if last.get() != Some(i) {
                            last.set(Some(i));
                            crate::ui::scroll::ensure_visible(&scroll, bounds);
                            crate::ui::scroll::redraw_after_this_frame(window);
                        }
                    } else if last.get() == Some(i) {
                        last.set(None);
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full(),
        )
}

/// Inline validation / status message under a field.
pub fn message(text: impl Into<SharedString>, color: nekoterm_store::Color) -> Div {
    div()
        .text_size(srem(T_SMALL))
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
        .rounded(px(R_CONTROL))
        .bg(hsla(bg))
        .text_color(hsla(fg))
        .text_size(srem(T_SMALL))
        .child(text.into())
}

/// Clamp a progress fraction to `0.0..=1.0`, mapping non-finite values (`NaN`, `±inf`) to `0.0`.
pub fn clamp_progress(frac: f32) -> f32 {
    if frac.is_finite() {
        frac.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Horizontal progress bar with track and filled portion. Non-finite or out-of-range fractions are
/// clamped to `0.0..=1.0`.
pub fn progress_bar(
    frac: f32,
    height: f32,
    track: nekoterm_store::Color,
    fill: nekoterm_store::Color,
) -> Div {
    let frac = clamp_progress(frac);
    let height = if height.is_finite() {
        height.max(0.0)
    } else {
        0.0
    };
    let radius = (height * 0.5).min(R_CONTROL);
    div()
        .w_full()
        .h(px(height))
        .rounded(px(radius))
        .bg(hsla(track))
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(gpui::relative(frac))
                .rounded(px(radius))
                .bg(hsla(fill)),
        )
}

/// Header bar shell for side/bottom panels (`flex_none`, horizontal row, space-between, bottom border).
pub fn panel_header_bar(p: &Palette) -> Div {
    div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(hsla(p.border))
}

/// Standard panel header with a title on the left; callers can append trailing controls with `.child(...)`.
pub fn panel_header(title: impl Into<SharedString>, p: &Palette) -> Div {
    panel_header_bar(p).child(
        div()
            .text_size(srem(T_BODY))
            .text_color(hsla(p.text))
            .child(title.into()),
    )
}

/// Standard bordered card box (`p(8)`, rounded control radius, `border`, `input_bg` fill).
pub fn card_box(p: &Palette) -> Div {
    div()
        .p(px(8.0))
        .rounded(px(R_CONTROL))
        .border_1()
        .border_color(hsla(p.border))
        .bg(hsla(p.input_bg))
}

/// Ghost close ("×") icon button with an optional tooltip, for panel headers and compact bars.
pub fn close_icon_btn(
    id: impl Into<ElementId>,
    tip: &'static str,
    p: &Palette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let btn = Btn::ghost(id, "\u{00d7}", p).on(on_click);
    if tip.is_empty() {
        btn
    } else {
        crate::ui::tooltip::with_tooltip(btn, tip, *p)
    }
}

/// Visual shape of a swatch in [`color_swatch_strip`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwatchShape {
    /// Rounded 18 px squares with a `"None"` text pill when a clear option is included.
    Square,
    /// 22 px circles with a `"×"` circle when a clear option is included.
    Circle,
}

/// One option in [`color_swatch_strip`].
pub struct SwatchItem {
    pub id: ElementId,
    /// `None` renders the "clear / no colour" swatch; `Some(c)` paints a colour fill.
    pub color: Option<nekoterm_store::Color>,
    pub selected: bool,
    pub tooltip: Option<SharedString>,
    pub on_pick: PickFn,
}

/// A keyboard-accessible row of colour swatches: one Tab stop with arrow keys moving and choosing
/// ([`radio_keys`]) and a visible [`focus_ring`].
pub fn color_swatch_strip(shape: SwatchShape, items: Vec<SwatchItem>, p: &Palette) -> Div {
    let picks: Rc<Vec<PickFn>> = Rc::new(items.iter().map(|it| it.on_pick.clone()).collect());
    let gap = match shape {
        SwatchShape::Square => px(4.0),
        SwatchShape::Circle => px(6.0),
    };
    let mut row = div().flex().flex_row().flex_wrap().items_center().gap(gap);
    for (i, item) in items.into_iter().enumerate() {
        let pick = item.on_pick;
        let unselected_border = match shape {
            SwatchShape::Square => p.border,
            SwatchShape::Circle => p.raised,
        };
        let mut base = div()
            .id(item.id)
            .flex_none()
            .border_2()
            .border_color(hsla(if item.selected {
                p.text
            } else {
                unselected_border
            }))
            .tab_index(0)
            .cursor_pointer()
            .on_click(move |e, w, app| pick(e, w, app))
            .on_key_down(radio_keys(i, picks.clone()));
        base = match (shape, item.color) {
            (SwatchShape::Square, None) => base
                .h(px(18.0))
                .px(px(6.0))
                .rounded(px(3.0))
                .flex()
                .items_center()
                .justify_center()
                .bg(hsla(p.input_bg))
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .child("None"),
            (SwatchShape::Square, Some(c)) => base.size(px(18.0)).rounded(px(3.0)).bg(hsla(c)),
            (SwatchShape::Circle, None) => base
                .size(px(22.0))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(hsla(p.input_bg))
                .text_size(px(12.0))
                .text_color(hsla(p.text_dim))
                .child("\u{00d7}"),
            (SwatchShape::Circle, Some(c)) => base.size(px(22.0)).rounded_full().bg(hsla(c)),
        };
        if let Some(tip) = item.tooltip {
            base = crate::ui::tooltip::with_tooltip(base, tip, *p);
        }
        // After the fill is set: `focus_ring` chooses outside shadow vs border based on own fill.
        row = row.child(focus_ring(base, p));
    }
    row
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

    /// The left panel's switch: three segments, the selected one given by the cell.
    struct BarProbe {
        sel: Rc<std::cell::Cell<usize>>,
    }

    impl Render for BarProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            let items = ["Bookmarks", "Files", "Both"]
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    let pick: SegPick = Rc::new(|_, _, _| {});
                    (SharedString::from(*l), i == self.sel.get(), pick)
                })
                .collect();
            div().size_full().child(segment_bar("bar-test", &p, items))
        }
    }

    /// Before the fix the selected segment's label gained "✓ " (and a heavier weight): the
    /// segment grew and the ones after it moved.
    #[gpui::test]
    fn a_segment_keeps_its_width_when_the_selection_moves(cx: &mut TestAppContext) {
        let sel = Rc::new(std::cell::Cell::new(0));
        let s2 = sel.clone();
        let (_, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(move |_, _| BarProbe { sel: s2 });
        cx.simulate_resize(size(px(400.0), px(100.0)));
        let measure = |cx: &mut VisualTestContext| -> Vec<Bounds<Pixels>> {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            (0..3)
                .map(|i| {
                    let name: &'static str =
                        Box::leak(format!("bar-test-seg-{i}").into_boxed_str());
                    cx.debug_bounds(name).expect("segment laid out")
                })
                .collect()
        };
        let before = measure(cx);
        for to in [1, 2, 0] {
            sel.set(to);
            let after = measure(cx);
            for (a, b) in before.iter().zip(&after) {
                assert_eq!(
                    a.size.width, b.size.width,
                    "selection {to}: {before:?} {after:?}"
                );
                assert_eq!(a.origin.x, b.origin.x, "selection {to}: a segment moved");
            }
        }
    }

    /// Three segments (a radio group) followed by a button; what each one did is recorded.
    struct RadioProbe {
        picked: Rc<std::cell::Cell<Option<usize>>>,
        after: Rc<std::cell::Cell<bool>>,
    }

    impl Render for RadioProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            let segs = ["One", "Two", "Three"]
                .iter()
                .enumerate()
                .map(|(i, l)| {
                    let picked = self.picked.clone();
                    segment(("radio-seg", i), *l, false, &p, move |_, _, _| {
                        picked.set(Some(i))
                    })
                })
                .collect();
            let after = self.after.clone();
            div()
                .size_full()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(segmented("radio-test", &p, segs))
                .child(button(
                    "radio-after",
                    "After",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    move |_, _, _| after.set(true),
                ))
        }
    }

    #[gpui::test]
    fn a_segmented_control_is_one_tab_stop_and_the_arrows_move_inside_it(cx: &mut TestAppContext) {
        let picked = Rc::new(std::cell::Cell::new(None));
        let after = Rc::new(std::cell::Cell::new(false));
        let (p2, a2) = (picked.clone(), after.clone());
        let (_, cx): (_, &mut VisualTestContext) = cx.add_window_view(move |_, _| RadioProbe {
            picked: p2,
            after: a2,
        });
        cx.simulate_resize(size(px(400.0), px(200.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        // The first Tab stop is the first segment.
        cx.update(|window, _| window.focus_next());
        cx.simulate_keystrokes("right");
        assert_eq!(picked.get(), Some(1), "right moved to and chose the second");
        cx.simulate_keystrokes("right");
        assert_eq!(picked.get(), Some(2));
        cx.simulate_keystrokes("right");
        assert_eq!(
            picked.get(),
            Some(2),
            "the last one stays: no wrap, no leaving"
        );
        cx.simulate_keystrokes("left");
        assert_eq!(picked.get(), Some(1));
        assert!(!after.get());
        // One Tab leaves the whole group, from whichever segment has the keyboard: the arrow that
        // follows finds no segment to move in (the keyboard is on the button after the group).
        picked.set(None);
        cx.simulate_keystrokes("tab");
        cx.simulate_keystrokes("right");
        assert_eq!(
            picked.get(),
            None,
            "a single Tab went past all three segments"
        );
        assert!(!after.get());
    }

    /// Two form rows with text fields, built the way the bookmark editor builds its rows (with
    /// the scroll-to-focus pool installed).
    struct FieldRowsProbe {
        pool: RowFocusPool,
        scroll: ScrollHandle,
        a: gpui::Entity<crate::ui::text_field::TextField>,
        b: gpui::Entity<crate::ui::text_field::TextField>,
    }

    impl Render for FieldRowsProbe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            self.pool.begin(&self.scroll, cx);
            let el = div()
                .size_full()
                .flex()
                .flex_col()
                .child(form_row("First", None, self.a.clone(), &p))
                .child(form_row("Second", None, self.b.clone(), &p));
            self.pool.finish();
            el
        }
    }

    fn field_rows(
        cx: &mut TestAppContext,
    ) -> (
        gpui::Entity<crate::ui::text_field::TextField>,
        gpui::Entity<crate::ui::text_field::TextField>,
        &mut VisualTestContext,
    ) {
        use gpui::AppContext as _;
        let (a, b) = cx.update(|cx| {
            (
                cx.new(|cx| crate::ui::text_field::TextField::new("probe-a", cx)),
                cx.new(|cx| crate::ui::text_field::TextField::new("probe-b", cx)),
            )
        });
        let (a2, b2) = (a.clone(), b.clone());
        let (_, cx): (_, &mut VisualTestContext) = cx.add_window_view(move |_, _| FieldRowsProbe {
            pool: RowFocusPool::default(),
            scroll: ScrollHandle::new(),
            a: a2,
            b: b2,
        });
        cx.simulate_resize(size(px(600.0), px(200.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        (a, b, cx)
    }

    fn focused(
        cx: &mut VisualTestContext,
        f: &gpui::Entity<crate::ui::text_field::TextField>,
    ) -> bool {
        use gpui::Focusable as _;
        cx.update(|window, app| f.read(app).focus_handle(app).is_focused(window))
    }

    #[gpui::test]
    fn a_click_in_a_field_keeps_the_keyboard_in_that_field(cx: &mut TestAppContext) {
        let (a, b, cx) = field_rows(cx);
        cx.simulate_click(gpui::point(px(300.0), px(20.0)), gpui::Modifiers::none());
        assert!(focused(cx, &a), "the first field took the click");
        assert!(!focused(cx, &b));
    }

    #[gpui::test]
    fn a_click_on_a_rows_label_does_not_take_the_keyboard_from_the_field(cx: &mut TestAppContext) {
        let (a, _b, cx) = field_rows(cx);
        cx.simulate_click(gpui::point(px(300.0), px(20.0)), gpui::Modifiers::none());
        assert!(focused(cx, &a));
        // The label of the first row: nothing there takes the keyboard, and neither may the row.
        cx.simulate_click(gpui::point(px(40.0), px(20.0)), gpui::Modifiers::none());
        assert!(focused(cx, &a), "the field lost the keyboard to the row");
    }

    struct SwatchProbe {
        picked: Rc<std::cell::Cell<Option<usize>>>,
    }

    impl Render for SwatchProbe {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            let colors = [
                None,
                Some(nekoterm_store::Color::new(0xe5, 0x48, 0x4d)),
                Some(nekoterm_store::Color::new(0x00, 0x91, 0xff)),
            ];
            let items = colors
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let picked = self.picked.clone();
                    SwatchItem {
                        id: ElementId::Name(format!("sw-{i}").into()),
                        color: *c,
                        selected: i == 0,
                        tooltip: None,
                        on_pick: Rc::new(move |_, _, _| picked.set(Some(i))),
                    }
                })
                .collect();
            div()
                .size_full()
                .child(color_swatch_strip(SwatchShape::Square, items, &p))
        }
    }

    #[gpui::test]
    fn color_swatch_strip_moves_and_picks_with_arrow_keys(cx: &mut TestAppContext) {
        let picked = Rc::new(std::cell::Cell::new(None));
        let p2 = picked.clone();
        let (_, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(move |_, _| SwatchProbe { picked: p2 });
        cx.simulate_resize(size(px(300.0), px(100.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.update(|window, _| window.focus_next());
        cx.simulate_keystrokes("right");
        assert_eq!(picked.get(), Some(1));
        cx.simulate_keystrokes("right");
        assert_eq!(picked.get(), Some(2));
        cx.simulate_keystrokes("left");
        assert_eq!(picked.get(), Some(1));
    }
}

#[cfg(test)]
mod ring_tests {
    use super::*;

    #[test]
    fn the_focus_ring_shadow_is_one_the_renderer_draws() {
        // rc.4 on-screen item 6: no focus ring on the paste dialog's buttons and check box (or
        // anywhere else). gpui's shadow shader samples over plus or minus 3 x blur: with a blur of
        // 0 every sample is at one point, the step is 0, and the shadow's alpha is 0.
        let s = ring_shadow(gpui::black(), RING_WIDTH);
        assert!(f32::from(s.blur_radius) > 0.0, "a 0 px blur is never drawn");
        // The solid part (spread less blur) is still the ring's full width.
        assert!(f32::from(s.spread_radius) - f32::from(s.blur_radius) >= RING_WIDTH);
    }

    fn palettes() -> Vec<Palette> {
        nekoterm_store::theme::builtin_themes()
            .iter()
            .map(Palette::from_theme)
            .collect()
    }

    /// The focused look of `el`: its base style and what focus adds over it.
    fn focused_look(
        mut el: Stateful<Div>,
        p: &Palette,
    ) -> (gpui::StyleRefinement, gpui::StyleRefinement) {
        let base = el.style().clone();
        let f = ring_refinement(&base, hsla(p.focus_ring), hsla(p.raised), false);
        (base, f)
    }

    fn assert_ring_on_own_border(
        what: &str,
        base: &gpui::StyleRefinement,
        f: &gpui::StyleRefinement,
        p: &Palette,
    ) {
        // rc.4 second on-screen check, item 1: the outside ring is a shadow drawn under the
        // element; with no fill of its own it filled the whole row with the ring colour.
        assert!(
            !has_own_fill(base),
            "{what}: expected a row without its own fill"
        );
        assert!(
            f.box_shadow.as_ref().is_none_or(|v| v.is_empty()),
            "{what}: a ring shadow under an unfilled element floods it with the ring colour"
        );
        assert!(
            f.background.is_none(),
            "{what}: focus must not fill the row"
        );
        assert!(
            f.text.as_ref().is_none_or(|t| t.color.is_none()),
            "{what}: focus must not change the label colour"
        );
        assert_eq!(
            f.border_color,
            Some(hsla(p.focus_ring)),
            "{what}: the ring is its border"
        );
        let w = gpui::AbsoluteLength::Pixels(px(RING_WIDTH));
        let b = &base.border_widths;
        for side in [b.top, b.right, b.bottom, b.left] {
            assert_eq!(side, Some(w), "{what}: the border is the ring's width");
        }
        assert_eq!(
            base.border_color,
            Some(gpui::transparent_black()),
            "{what}: unfocused, the border is invisible on any ground"
        );
    }

    #[test]
    fn a_focused_check_box_row_shows_a_ring_and_keeps_its_label_readable() {
        for p in palettes() {
            for (checked, enabled) in [(false, true), (true, true), (false, false), (true, false)] {
                let (base, f) = focused_look(
                    checkbox("cb", "Label", checked, enabled, &p, |_, _, _| {}),
                    &p,
                );
                assert_ring_on_own_border(&format!("check box {checked}/{enabled}"), &base, &f, &p);
            }
            let (base, f) = focused_look(radio("r", "Label", true, &p, |_, _, _| {}), &p);
            assert_ring_on_own_border("radio", &base, &f, &p);
        }
    }

    #[test]
    fn a_filled_element_keeps_the_ring_outside() {
        for p in palettes() {
            let (base, f) = focused_look(
                button("b", "OK", ButtonKind::Secondary, true, &p, |_, _, _| {}),
                &p,
            );
            assert!(has_own_fill(&base));
            // The ring, then the gap painted over its inner part.
            let shadows = f.box_shadow.clone().unwrap_or_default();
            assert_eq!(shadows.len(), 2);
            assert_eq!(shadows[0].color, hsla(p.focus_ring));
            assert_eq!(shadows[1].color, hsla(p.raised));
            assert!(shadows[0].spread_radius > shadows[1].spread_radius);
            assert!(f.border_color.is_none(), "the button's own edge stays");
        }
    }

    #[test]
    fn clamp_progress_handles_bounds_and_non_finite() {
        assert_eq!(clamp_progress(0.0), 0.0);
        assert_eq!(clamp_progress(0.5), 0.5);
        assert_eq!(clamp_progress(1.0), 1.0);
        assert_eq!(clamp_progress(-0.25), 0.0);
        assert_eq!(clamp_progress(1.75), 1.0);
        assert_eq!(clamp_progress(f32::NAN), 0.0);
        assert_eq!(clamp_progress(f32::INFINITY), 0.0);
        assert_eq!(clamp_progress(f32::NEG_INFINITY), 0.0);
    }

    #[test]
    fn progress_bar_builds_for_edge_fractions() {
        let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        for height in [6.0, 0.0, -4.0, f32::NAN] {
            for frac in [-1.0, 0.0, 0.42, 1.0, 2.5, f32::NAN, f32::INFINITY] {
                let _bar = progress_bar(frac, height, p.border, p.accent);
            }
        }
    }
}
