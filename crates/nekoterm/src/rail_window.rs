//! Where the toolbar is, app-wide, and the floating toolbar's window (step 4 of the movable
//! toolbar and panel views; the rules are `rail_place`).
//!
//! * The place is one app-wide value (`ui.rail_place`), kept and written like the list of views
//!   in windows: a [`view_window::Shared`] value with one writer, which a settings read replaces
//!   only when it is newer than the last write. Terminal windows keep a copy (`Root::rail`) that
//!   is only set from it ([`apply`] calls `Root::rail_moved` in each), and change it only through
//!   [`set`]. Every terminal window draws an attached toolbar on that edge.
//! * Floating: one window for the app, opened and closed by `view_window::reconcile` with the view
//!   windows, owned (Windows) by the terminal window used last and handed on before that one
//!   closes by the same code as the view windows (`view_window::Kind::Toolbar`). Elsewhere it is a
//!   `WindowKind::Floating` window; Wayland places it where the compositor wants. It shows the
//!   toolbar of the terminal window used last, drawn by that window's root
//!   (`Root::rail_window_content`).
//! * Its window's close button puts the toolbar back on the left edge ([`back_to_edge`]): the
//!   toolbar never disappears.
//! * Its grip, and a rail icon, can be dragged out of it: the mouse stays with the window while
//!   the button is held, so the release is seen here even outside it ([`let_go`]). Let go over a
//!   terminal window: the grip attaches the toolbar to the edge it is near (else the toolbar
//!   window moves there), an icon lands where that window's drop zones are. Let go elsewhere:
//!   the toolbar window moves there; an icon's view gets its own window.
//! * Where the window was is saved on its own (`ui.rail_window_bounds`, its top left corner) when
//!   it stops moving, when it closes and when the app quits.

use crate::left_panel::{Icon, Zone};
use crate::rail_place::{self, Orientation, Place, keys};
use crate::view_window::{self, Kind, Rect, Shareable, Shared};
use crate::window_hub;
use gpui::{
    App, AppContext, Bounds, Context, Global, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Task, TitlebarOptions, Window, WindowBounds, WindowKind, WindowOptions, div,
    point, px, size,
};
use std::time::Duration;

impl Shareable for Place {
    const KEY: &'static str = keys::PLACE;
    const UNSAVED: &'static str = "Where the side toolbar is could not be saved:";

    fn rebase(self, before: Place, after: Place) -> Place {
        Place::rebase(self, before, after)
    }

    fn to_text(self) -> String {
        self.as_str().to_string()
    }

    fn state(cx: &App) -> Shared<Place> {
        cx.try_global::<PlaceGlobal>()
            .map(|g| g.0)
            .unwrap_or_default()
    }

    fn set_state(s: Shared<Place>, cx: &mut App) {
        cx.set_global(PlaceGlobal(s));
    }

    fn follow(cx: &mut App) {
        view_window::later(apply, cx);
    }
}

#[derive(Default)]
struct PlaceGlobal(Shared<Place>);

impl Global for PlaceGlobal {}

/// Where the floating window was last (`ui.rail_window_bounds`): its top left corner as
/// `open_window` takes it (`view_window::saved_rect`), None when never saved. A [`Shared`] value
/// like the place: one writer, so an older corner never lands after a newer one, and a newer
/// settings read (an import, an edit of the file) replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Origin(pub Option<(f32, f32)>);

impl Shareable for Origin {
    const KEY: &'static str = keys::WINDOW_BOUNDS;
    const UNSAVED: &'static str = "Where the side toolbar's window is could not be saved:";

    fn rebase(self, before: Origin, after: Origin) -> Origin {
        if before == after { self } else { after }
    }

    fn to_text(self) -> String {
        self.0
            .map_or_else(String::new, |(x, y)| rail_place::origin_text(x, y))
    }

    fn state(cx: &App) -> Shared<Origin> {
        cx.try_global::<OriginGlobal>()
            .map(|g| g.0)
            .unwrap_or_default()
    }

    fn set_state(s: Shared<Origin>, cx: &mut App) {
        cx.set_global(OriginGlobal(s));
    }

    /// Read only when the window opens: nothing to follow.
    fn follow(_: &mut App) {}
}

#[derive(Default)]
struct OriginGlobal(Shared<Origin>);

impl Global for OriginGlobal {}

/// The floating window's frame, as last measured on it (`rail_place::frame_of`): turns a place
/// under the pointer into the origin the window is opened with. Measured on the toolbar's own
/// window only (a terminal window may have a title bar of its own drawing, so another frame).
#[derive(Default)]
struct FrameGlobal(Option<(f32, f32)>);

impl Global for FrameGlobal {}

/// A float asked for before the frame was known: where the window was meant to draw. Taken once
/// when the window opens; if it draws elsewhere it opens once more, corrected.
#[derive(Default)]
struct AimGlobal(Option<(f32, f32)>);

impl Global for AimGlobal {}

fn frame(cx: &App) -> Option<(f32, f32)> {
    cx.try_global::<FrameGlobal>().and_then(|g| g.0)
}

/// Measure the floating window's frame (it opened or moved).
fn measure_frame(window: &Window, cx: &mut App) {
    let drawn = window.bounds().origin;
    let at = view_window::saved_rect(window);
    if let Some(f) = rail_place::frame_of((f32::from(drawn.x), f32::from(drawn.y)), (at.x, at.y)) {
        cx.set_global(FrameGlobal(Some(f)));
    }
}

/// Where the toolbar is now (the app-wide place).
pub fn place(cx: &App) -> Place {
    <Place as Shareable>::state(cx).value
}

/// Is the toolbar in a window of its own?
pub fn floating(cx: &App) -> bool {
    place(cx) == Place::Floating
}

/// A terminal window read the settings: the place in them is taken when it is newer than the one
/// held ([`Shared::on_read`]); every terminal window and the floating window then follow it.
pub fn on_settings(stored: Place, read_gen: Option<u64>, cx: &mut App) {
    view_window::on_settings_of(stored, read_gen, cx);
}

/// Put the toolbar at `to` (a drop of its grip or a choice from its menu): applied to the
/// app-wide place, which is saved; every terminal window and the floating window follow on a
/// later turn.
pub fn set(to: Place, cx: &mut App) {
    let cur = place(cx);
    if cur != to {
        view_window::change_of(cur, to, cx);
    }
}

/// The toolbar back on the left edge, its first place (its window was closed, or could not be
/// kept).
pub fn back_to_edge(cx: &mut App) {
    set(Place::default(), cx);
}

/// Float the toolbar with its window's drawing area starting at `drawn` (screen coordinates, as
/// pointer points count; None: where it was last). It is turned into the origin the window opens
/// with by the window's frame ([`FrameGlobal`]; not measured yet: the window is measured when it
/// opens and, if it draws elsewhere, opens once more). A toolbar floating already moves there:
/// its window closes and opens again at the new place (gpui has no call that moves a window).
pub fn float_at(drawn: Option<(f32, f32)>, cx: &mut App) {
    if let Some(d) = drawn {
        let f = frame(cx);
        cx.set_global(AimGlobal(f.is_none().then_some(d)));
        let (x, y) = rail_place::windowed_origin(d, f);
        remember_origin(x, y, cx);
    }
    if floating(cx) {
        if drawn.is_some() {
            view_window::close_toolbar_window(cx);
            view_window::later(view_window::reconcile, cx);
        }
    } else {
        set(Place::Floating, cx);
    }
}

/// Is `ui.rail_labels` on (names with the icons)?
pub fn labels_in(settings: &nekoterm_store::AppSettings) -> bool {
    settings
        .extra
        .get(keys::LABELS)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn labels(cx: &App) -> bool {
    cx.try_global::<crate::app::SettingsGlobal>()
        .is_some_and(|s| labels_in(&s.0))
}

/// The names on the toolbar, in order.
pub fn names() -> [&'static str; 4] {
    Icon::RAIL.map(Icon::label)
}

/// The floating window's drawing area: the horizontal toolbar, as long as its buttons need.
pub fn window_size(labels: bool) -> (f32, f32) {
    let o = Orientation::Horizontal;
    (
        rail_place::length(o, labels, &names()),
        rail_place::thickness(o, labels),
    )
}

/// The app-wide place changed: every terminal window's copy follows it, and the floating window
/// opens or closes ([`view_window::reconcile`]).
fn apply(cx: &mut App) {
    if window_hub::is_quitting(cx) {
        return;
    }
    let now = place(cx);
    for (_, h, root) in window_hub::live_roots(cx) {
        let _ = h.update(cx, |_, window, cx| {
            if let Some(r) = root.upgrade() {
                r.update(cx, |r, cx| r.rail_moved(now, window, cx));
            }
        });
    }
    view_window::reconcile(cx);
}

/// The floating window's corner is now `(x, y)`: kept app-wide and written by the one writer of
/// [`Origin`] (the latest corner only, in order).
fn remember_origin(x: f32, y: f32, cx: &mut App) {
    let cur = <Origin as Shareable>::state(cx).value;
    let next = Origin(Some((x, y)));
    if cur != next {
        view_window::change_of(cur, next, cx);
    }
}

/// Save where the floating window is (`r` as `view_window::saved_rect` gives it).
pub(crate) fn save_origin(r: Rect, cx: &mut App) {
    remember_origin(r.x, r.y, cx);
}

/// A terminal window read the settings: the window's corner in them (None: absent or not two
/// numbers) is taken when it is newer than the one held ([`Shared::on_read`]).
pub fn on_origin_settings(stored: Option<(f32, f32)>, read_gen: Option<u64>, cx: &mut App) {
    view_window::on_settings_of(Origin(stored), read_gen, cx);
}

fn stored_origin(cx: &App) -> Option<(f32, f32)> {
    <Origin as Shareable>::state(cx).value.0
}

/// Open the floating toolbar's window (from `view_window::reconcile`, outside any update).
pub(crate) fn open(cx: &mut App) {
    let (owner, owner_rect) = view_window::opening_owner(cx);
    let (w, h) = window_size(labels(cx));
    let r = rail_place::floating_rect(
        stored_origin(cx),
        (w, h),
        owner_rect,
        &view_window::display_rects(cx),
    );
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(r.x), px(r.y)),
                size(px(r.w), px(r.h)),
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some("Side toolbar - NekoTerm".into()),
                ..Default::default()
            }),
            focus: false,
            show: true,
            kind: WindowKind::Floating,
            is_minimizable: false,
            is_resizable: false,
            window_min_size: Some(size(px(w.min(120.0)), px(h))),
            ..Default::default()
        },
        |window, cx| cx.new(|cx| RailWindow::new(window, cx)),
    );
    match opened {
        Ok(handle) => {
            let drawn = handle
                .update(cx, |_, window, cx| {
                    measure_frame(window, cx);
                    let b = window.bounds().origin;
                    (f32::from(b.x), f32::from(b.y))
                })
                .ok();
            view_window::register(Kind::Toolbar, handle.into(), r, owner, cx);
            // Floated before its frame was known: if it draws elsewhere than meant, once more
            // at the corrected place (the aim is taken, so never more than once).
            let aim = cx.try_global::<AimGlobal>().and_then(|g| g.0);
            cx.set_global(AimGlobal(None));
            if let (Some(aim), Some(drawn), Some(f)) = (aim, drawn, frame(cx))
                && rail_place::off_target(aim, drawn)
            {
                let (x, y) = rail_place::windowed_origin(aim, Some(f));
                remember_origin(x, y, cx);
                view_window::close_toolbar_window(cx);
                view_window::later(view_window::reconcile, cx);
            }
        }
        Err(err) => {
            eprintln!("nekoterm: could not open the side toolbar's window: {err}");
            // Never a floating toolbar with no window: back on the edge.
            crate::window_hub::after_platform_callback(cx, back_to_edge);
        }
    }
}

/// The payload of the toolbar's grip being dragged.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RailGrip;

/// What was being dragged when the button was let go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dragged {
    /// A rail icon (one view, or the Files icon) or a panel tab.
    Icon(Icon),
    /// The toolbar's grip.
    Grip,
}

/// A drag that started on a toolbar was let go at the screen point `at`, outside the window it
/// started in (`from`): over a terminal window it acts there (the grip attaches to the edge it is
/// near, or floats there; an icon lands in that window's drop zone), elsewhere the toolbar floats
/// there or the icon's view gets its own window. Run on a later turn (it updates other windows).
pub(crate) fn let_go(what: Dragged, at: (f32, f32), from: gpui::WindowId, cx: &mut App) {
    let pt = point(px(at.0), px(at.1));
    // A terminal window under the point (never the one it started in: the point is outside it).
    let over = window_hub::window_at_global_point(pt, from, cx)
        .and_then(|id| window_hub::handle_of(id, cx));
    let len_thick = window_size(labels(cx));
    match (what, over) {
        (_, Some(h)) => {
            let _ = h.update(cx, |view, window, cx| {
                let Ok(root) = view.downcast::<crate::root::Root>() else {
                    return;
                };
                let b = window.bounds();
                let local = (at.0 - f32::from(b.origin.x), at.1 - f32::from(b.origin.y));
                root.update(cx, |r, cx| match what {
                    Dragged::Icon(v) => r.icon_let_go_at(v, local, window, cx),
                    Dragged::Grip => r.grip_let_go_at(local, window, cx),
                });
            });
        }
        (Dragged::Grip, None) => {
            float_at(
                Some(rail_place::floating_at(at, len_thick.0, len_thick.1)),
                cx,
            );
        }
        (Dragged::Icon(v), None) => {
            // In the terminal window it started in (from the floating toolbar: the one used
            // last, whose toolbar it is).
            let home = window_hub::handle_of(from, cx)
                .or_else(|| window_hub::active_root(cx).map(|(_, h, _)| h));
            if let Some(h) = home {
                let _ = h.update(cx, |view, window, cx| {
                    if let Ok(root) = view.downcast::<crate::root::Root>() {
                        root.update(cx, |r, cx| r.rail_drop(v, Zone::OwnWindow, window, cx));
                    }
                });
            }
        }
    }
    // Whatever was dragged is let go in every window (zones drawn for it go).
    for (_, h, root) in window_hub::live_roots(cx) {
        let _ = h.update(cx, |_, _, cx| {
            if let Some(r) = root.upgrade() {
                r.update(cx, |r, cx| r.drag_ended(cx));
            }
        });
    }
}

/// The root view of the floating toolbar's window: the toolbar of the terminal window used last,
/// laid out horizontally.
pub struct RailWindow {
    save: Option<Task<()>>,
    /// The size last asked for (names shown or not), so the window follows the setting.
    sized_for: Option<bool>,
    _subs: Vec<gpui::Subscription>,
}

impl RailWindow {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![
            cx.observe_window_bounds(window, |this, window, cx| this.moved(window, cx)),
            cx.observe_window_activation(window, |_, window, cx| {
                view_window::activation_changed(window, cx)
            }),
        ];
        // The system close button: back on the left edge (the window is closed then).
        window.on_window_should_close(cx, |_, cx| {
            cx.defer(back_to_edge);
            false
        });
        RailWindow {
            save: None,
            sized_for: None,
            _subs: subs,
        }
    }

    /// Saved once it stops moving, not on every step of a drag.
    fn moved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let r = view_window::saved_rect(window);
        view_window::note_moved(window, cx);
        measure_frame(window, cx);
        self.save = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            let _ = cx.update(|cx| save_origin(r, cx));
        }));
    }
}

impl Render for RailWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = cx.try_global::<crate::ui::palette::Palette>().copied();
        // Names turned on or off in Settings: the window takes the toolbar's new size.
        let labels = labels(cx);
        if self.sized_for != Some(labels) {
            self.sized_for = Some(labels);
            let (w, h) = window_size(labels);
            let vp = window.viewport_size();
            if (f32::from(vp.width) - w).abs() > 0.5 || (f32::from(vp.height) - h).abs() > 0.5 {
                window.defer(cx, move |window, _| window.resize(size(px(w), px(h))));
            }
        }
        let body = match window_hub::active_root(cx) {
            Some((_, _, root)) => root.update(cx, |r, cx| r.rail_window_content(window, cx)),
            None => div()
                .p(px(8.0))
                .child("No terminal window is open.")
                .into_any_element(),
        };
        // A drag that started here and is let go outside this window: the mouse stays with the
        // window while the button is held, so the release still comes here.
        let catcher = gpui::canvas(
            |_, _, _| {},
            |_, _, window, _| {
                window.on_mouse_event(|ev: &gpui::MouseUpEvent, phase, window, cx| {
                    if phase != gpui::DispatchPhase::Capture || !cx.has_active_drag() {
                        return;
                    }
                    let vp = window.viewport_size();
                    let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                    if x >= 0.0 && y >= 0.0 && x < f32::from(vp.width) && y < f32::from(vp.height) {
                        // Inside: the drop targets here decide (nothing changes).
                        return;
                    }
                    let Some((_, _, root)) = window_hub::active_root(cx) else {
                        return;
                    };
                    let Some(what) = root.read(cx).dragging() else {
                        return;
                    };
                    let b = window.bounds();
                    let at = (f32::from(b.origin.x) + x, f32::from(b.origin.y) + y);
                    let from = window.window_handle().window_id();
                    cx.defer(move |cx| let_go(what, at, from, cx));
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_0();
        let mut el = div()
            .id("rail-window")
            .debug_selector(|| "rail-window".to_string())
            .size_full()
            .relative()
            // The grip let go on the floating toolbar itself: it stays where it is.
            .on_drop(|_: &RailGrip, _, cx| {
                if let Some((_, _, root)) = window_hub::active_root(cx) {
                    root.update(cx, |r, cx| r.drag_ended(cx));
                }
            })
            .child(body)
            .child(catcher);
        // Keys and clicks here show and hide the focus ring like in the terminal window.
        el = crate::ui::palette::track_focus_visible(el);
        if let Some(p) = p {
            el = el
                .bg(crate::ui::palette::hsla(p.panel))
                .text_color(crate::ui::palette::hsla(p.text));
        }
        el
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rail_place::Edge;

    fn loaded(p: Place) -> Shared<Place> {
        Shared::default().on_read(p, Some(1)).unwrap()
    }

    #[test]
    fn the_place_is_one_app_wide_value_and_an_old_read_never_puts_an_old_place_back() {
        let top = Place::Attached(Edge::Top);
        let s = loaded(top);
        assert_eq!(s.value, top);
        // One window floats it: written on its own.
        let s = s.change(top, Place::Floating);
        assert_eq!(s.value, Place::Floating);
        // A read carrying the old place before the write landed: ignored.
        assert_eq!(s.on_read(top, None), None);
        let (s, written) = s.start_write().unwrap();
        assert_eq!(written, Place::Floating);
        assert_eq!(s.on_read(top, Some(4)), None);
        let s = s.write_done(true, 4);
        assert_eq!(s.on_read(top, Some(4)), None);
        // A newer read (an import, another process) is taken.
        assert_eq!(
            s.on_read(Place::Attached(Edge::Bottom), Some(5))
                .map(|s| s.value),
            Some(Place::Attached(Edge::Bottom))
        );
    }

    #[test]
    fn a_window_whose_copy_lags_behind_changes_the_place_only_by_what_it_did() {
        // App-wide: floating. A window still showing the left edge (it has not caught up) that did
        // nothing: the place stays; one that chose the top: the top.
        let s = loaded(Place::Floating);
        assert_eq!(
            s.change(Place::default(), Place::default()).value,
            Place::Floating
        );
        let top = Place::Attached(Edge::Top);
        assert_eq!(s.change(Place::default(), top).value, top);
    }

    #[test]
    fn a_choice_before_the_first_read_is_kept_and_written() {
        let s = Shared::<Place>::default().change(Place::default(), Place::Floating);
        assert_eq!(s.start_write(), None);
        let s = s.on_read(Place::Attached(Edge::Right), Some(2)).unwrap();
        assert_eq!(s.value, Place::Floating);
        assert!(s.start_write().is_some());
        // No choice before it: the stored place as it is, nothing written.
        let s = loaded(Place::Attached(Edge::Right));
        assert_eq!(s.value, Place::Attached(Edge::Right));
        assert_eq!(s.start_write(), None);
    }

    #[test]
    fn the_window_corner_is_written_in_order_and_a_newer_read_replaces_it() {
        let a = Origin(Some((100.0, 50.0)));
        let s = Shared::<Origin>::default().on_read(a, Some(1)).unwrap();
        assert_eq!(s.value, a);
        // Moved twice while the first write is in flight: one write at a time, the latest last.
        let b = Origin(Some((300.0, 60.0)));
        let s = s.change(a, b);
        let (s, first) = s.start_write().unwrap();
        assert_eq!(first, b);
        let c = Origin(Some((500.0, 70.0)));
        let s = s.change(b, c);
        assert_eq!(s.start_write(), None, "the second waits for the first");
        let s = s.write_done(true, 3);
        let (s, second) = s.start_write().unwrap();
        assert_eq!(second, c);
        assert_eq!(c.to_text(), "500,70");
        // A read older than the last write never puts an old corner back.
        let s = s.write_done(true, 4);
        assert_eq!(s.on_read(a, Some(4)), None);
        // A newer read (an import, the file edited) is taken: the next open uses it.
        let d = Origin(Some((20.0, 30.0)));
        assert_eq!(s.on_read(d, Some(9)).map(|s| s.value), Some(d));
        // Removed from the settings: none, the window opens by the terminal window.
        assert_eq!(
            s.on_read(Origin(None), Some(9)).map(|s| s.value),
            Some(Origin(None))
        );
    }

    #[test]
    fn the_floating_window_is_as_long_as_its_buttons() {
        let (w, h) = window_size(false);
        assert_eq!(h, 38.0);
        assert_eq!(
            w,
            rail_place::length(Orientation::Horizontal, false, &names())
        );
        let (lw, lh) = window_size(true);
        assert!(lw > w);
        assert_eq!(lh, 38.0);
    }
}
