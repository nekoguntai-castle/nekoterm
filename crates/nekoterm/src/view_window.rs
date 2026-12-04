//! A view in a window of its own (step 3 of the movable views).
//!
//! Which views are in windows is part of the panel state every terminal window keeps
//! (`left_panel::Floats`, saved as `ui.view_windows` with the sides). This module keeps the OS
//! windows in line with it: [`reconcile`] opens a window for each view in the list and closes the
//! others. There is one window per view in the whole app.
//!
//! * What it shows: the view of the terminal window used last ([`window_hub::active_root`]),
//!   drawn by that window's root with the same code the docked side uses
//!   (`Root::view_window_content`). Each terminal window keeps its own copy of the view's state
//!   (its bookmark list, browsers, drawer), as when docked; the window switches to the other copy
//!   when another terminal window is used ([`follow_active`]).
//! * Above the terminal: on Windows the window is *owned* by the terminal window used last
//!   (`nekoterm_core::platform::owned_window`, set after it opens and again whenever another
//!   terminal window is used), so it stays above NekoTerm's windows and not above other apps.
//!   Elsewhere it is a `WindowKind::Floating` window: X11 and Wayland make it transient for the
//!   focused window (Wayland places it where the compositor wants), macOS gives it the normal
//!   window level (a normal window).
//! * The keyboard: it opens without taking the keyboard; a click into it takes it, Esc gives it
//!   back to the terminal window ([`back_to_terminal`]).
//! * Closing it (its close button, the header's ×, or the rail menu) puts the view back on the
//!   rail, hidden ([`close_by_user`]). A terminal window that closes first hands the ownership
//!   to another one ([`owner_closing`]); when none is left the app is quitting, and the windows
//!   close keeping their place for the next start.
//! * Where it was is saved per view (`ui.view_window_bounds`, [`Remembered`]) and used when it
//!   opens again, if that place is still on a screen ([`opening_bounds`]).

use crate::left_panel::{Floats, View, keys};
use crate::window_hub;
use gpui::{
    AnyWindowHandle, App, AppContext, Bounds, Context, FocusHandle, Global, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, Styled, Task, TitlebarOptions, Window,
    WindowBounds, WindowHandle, WindowId, WindowKind, WindowOptions, div, point, px, size,
};
use std::time::Duration;

/// A new view window's size (as wide as a docked side, taller than wide).
pub const DEFAULT_W: f32 = 320.0;
pub const DEFAULT_H: f32 = 520.0;
/// The least size a view window can be made.
pub const MIN_W: f32 = 240.0;
pub const MIN_H: f32 = 200.0;
const MAX_SIDE: f32 = 100_000.0;
/// The height of the strip at a window's top that must be on a screen for a remembered place
/// to be used (where the window is grabbed to move it).
const GRAB_STRIP: f32 = 32.0;
/// A new window's distance from the terminal window's top right corner.
const INSET: f32 = 24.0;
const TOP_INSET: f32 = 72.0;

// ---------------------------------------------------------------- pure parts

/// A window's place and size in screen coordinates (logical pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    /// A stored or measured rectangle made usable: None when a value is not a number, else the
    /// size kept between the least size and a sane most.
    fn sane(self) -> Option<Rect> {
        if ![self.x, self.y, self.w, self.h]
            .iter()
            .all(|v| v.is_finite())
        {
            return None;
        }
        Some(Rect {
            w: self.w.clamp(MIN_W, MAX_SIDE),
            h: self.h.clamp(MIN_H, MAX_SIDE),
            ..self
        })
    }

    fn meets(self, o: Rect) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }
}

/// Where each view's window was last (`ui.view_window_bounds`: "files=x,y,w,h;transfers=...").
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Remembered([Option<Rect>; 6]);

impl Remembered {
    /// The stored text read back; an entry that is not a known view and four numbers is skipped.
    pub fn parse(s: &str) -> Remembered {
        let mut out = Remembered::default();
        for entry in s.split(';') {
            let Some((name, nums)) = entry.split_once('=') else {
                continue;
            };
            let Some(v) = View::parse_key(name.trim()) else {
                continue;
            };
            let n: Vec<f32> = nums
                .split(',')
                .filter_map(|x| x.trim().parse::<f32>().ok())
                .collect();
            if let [x, y, w, h] = n[..]
                && let Some(r) = (Rect { x, y, w, h }).sane()
            {
                out.0[v.index()] = Some(r);
            }
        }
        out
    }

    pub fn to_text(self) -> String {
        View::RAIL
            .into_iter()
            .filter_map(|v| {
                self.get(v)
                    .map(|r| format!("{}={},{},{},{}", v.key(), r.x, r.y, r.w, r.h))
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    pub fn get(self, v: View) -> Option<Rect> {
        self.0[v.index()]
    }

    /// `r` remembered for `v` (a rectangle that is not usable is not kept).
    pub fn set(mut self, v: View, r: Rect) -> Remembered {
        if let Some(r) = r.sane() {
            self.0[v.index()] = Some(r);
        }
        self
    }
}

/// Where a view window opens: where it was last if its top strip is still on one of `displays`
/// (no display known: taken as it is); else at the top right of `owner`, inside it; else at a
/// fixed place near the screen's corner (the system may move it).
pub fn opening_bounds(stored: Option<Rect>, owner: Option<Rect>, displays: &[Rect]) -> Rect {
    if let Some(r) = stored.and_then(Rect::sane) {
        let strip = Rect {
            h: GRAB_STRIP.min(r.h),
            ..r
        };
        if displays.is_empty() || displays.iter().any(|d| strip.meets(*d)) {
            return r;
        }
    }
    let (w, h) = (DEFAULT_W, DEFAULT_H);
    match owner.and_then(Rect::sane) {
        Some(o) => Rect {
            x: (o.x + o.w - w - INSET).max(o.x),
            y: o.y + TOP_INSET,
            w,
            h,
        },
        None => Rect {
            x: 80.0,
            y: 80.0,
            w,
            h,
        },
    }
}

/// The terminal window that owns the view windows once `closing` closes (None: none closes):
/// the one used last if it stays, else the last opened of those that stay; None when no
/// terminal window stays.
pub fn next_owner<T: Copy + PartialEq>(
    closing: Option<T>,
    active: Option<T>,
    open: &[T],
) -> Option<T> {
    let stays = |t: &T| Some(*t) != closing && open.contains(t);
    active
        .filter(stays)
        .or_else(|| open.iter().rev().copied().find(|t| stays(t)))
}

// ---------------------------------------------------------------- the windows

struct Entry {
    /// The view the window is for (Bookmarks or Recent: the bookmark list's window).
    view: View,
    handle: WindowHandle<ViewWindow>,
    /// The terminal window that owns it (Windows), or None while it has none.
    owner: Option<WindowId>,
}

/// The open view windows (app-global).
#[derive(Default)]
struct ViewWindows {
    open: Vec<Entry>,
}

impl Global for ViewWindows {}

fn entries(cx: &mut App) -> &mut ViewWindows {
    if cx.try_global::<ViewWindows>().is_none() {
        cx.set_global(ViewWindows::default());
    }
    cx.global_mut::<ViewWindows>()
}

/// The window of `v` (Bookmarks and Recent share the list's window).
fn find(v: View, cx: &App) -> Option<WindowHandle<ViewWindow>> {
    cx.try_global::<ViewWindows>()?
        .open
        .iter()
        .find(|e| Floats::NONE.with(e.view).holds(v))
        .map(|e| e.handle)
}

/// Forget entries whose OS window is gone; returns their views.
fn drop_stale(cx: &mut App) -> Vec<View> {
    let live: Vec<gpui::WindowId> = cx.windows().iter().map(|h| h.window_id()).collect();
    let all = entries(cx);
    let (keep, gone): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut all.open)
        .into_iter()
        .partition(|e| live.contains(&e.handle.window_id()));
    all.open = keep;
    gone.into_iter().map(|e| e.view).collect()
}

/// Open a window for each view in `floats` that has none and, unless `open_only`, close the
/// windows of views that are no longer in it. Call it outside any window's update (deferred).
pub fn reconcile(floats: Floats, open_only: bool, cx: &mut App) {
    if window_hub::is_quitting(cx) {
        return;
    }
    drop_stale(cx);
    if !open_only {
        let all = entries(cx);
        let (keep, gone): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut all.open)
            .into_iter()
            .partition(|e| floats.views().any(|v| v == e.view));
        all.open = keep;
        for e in gone {
            let _ = e.handle.update(cx, |_, w, _| w.remove_window());
        }
    }
    for v in floats.views() {
        if find(v, cx).is_none() {
            open(v, cx);
        }
    }
}

/// The name a view's window goes by: Bookmarks and Recent share the bookmark list's window.
pub fn title_of(v: View) -> &'static str {
    match v {
        View::Bookmarks | View::Recent => "Bookmarks",
        other => other.label(),
    }
}

fn rect_of(b: Bounds<gpui::Pixels>) -> Rect {
    Rect {
        x: f32::from(b.origin.x),
        y: f32::from(b.origin.y),
        w: f32::from(b.size.width),
        h: f32::from(b.size.height),
    }
}

fn remembered(cx: &App) -> Remembered {
    cx.try_global::<crate::app::SettingsGlobal>()
        .and_then(|s| {
            s.0.extra
                .get(keys::VIEW_WINDOW_BOUNDS)
                .and_then(|v| v.as_str())
                .map(Remembered::parse)
        })
        .unwrap_or_default()
}

fn open(v: View, cx: &mut App) {
    let owner = window_hub::active_root(cx).map(|(id, h, _)| (id, h));
    let owner_rect = owner.and_then(|(_, h)| h.update(cx, |_, w, _| rect_of(w.bounds())).ok());
    let displays: Vec<Rect> = cx.displays().iter().map(|d| rect_of(d.bounds())).collect();
    let r = opening_bounds(remembered(cx).get(v), owner_rect, &displays);
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(r.x), px(r.y)),
                size(px(r.w), px(r.h)),
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some(format!("{} - NekoTerm", title_of(v)).into()),
                ..Default::default()
            }),
            // It takes the keyboard only when clicked.
            focus: false,
            show: true,
            kind: WindowKind::Floating,
            // Owned windows go down and up with their owner (Windows).
            is_minimizable: false,
            window_min_size: Some(size(px(MIN_W), px(MIN_H))),
            ..Default::default()
        },
        move |window, cx| cx.new(|cx| ViewWindow::new(v, window, cx)),
    );
    match opened {
        Ok(handle) => {
            let mut e = Entry {
                view: v,
                handle,
                owner: None,
            };
            if let Some((id, oh)) = owner
                && own(handle.into(), oh, cx)
            {
                e.owner = Some(id);
            }
            entries(cx).open.push(e);
        }
        Err(err) => {
            eprintln!("nekoterm: could not open a window for {}: {err}", v.label());
            // Never a view that is "in a window" with no window: back to the rail.
            cx.defer(move |cx| close_by_user(v, cx));
        }
    }
}

/// Make the terminal window `owner` the owner of the view window `view` (Windows; elsewhere
/// nothing to do). False when it could not be done.
fn own(view: AnyWindowHandle, owner: AnyWindowHandle, cx: &mut App) -> bool {
    use nekoterm_core::platform::owned_window;
    if !owned_window::SUPPORTED {
        return true;
    }
    let child = view
        .update(cx, |_, w, _| crate::native_window::hwnd_of(w))
        .ok()
        .flatten();
    let parent = owner
        .update(cx, |_, w, _| crate::native_window::hwnd_of(w))
        .ok()
        .flatten();
    let (Some(c), Some(p)) = (child, parent) else {
        eprintln!("nekoterm: no window handle to keep a view window above the terminal");
        return false;
    };
    match owned_window::set_owner(c, p) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("nekoterm: could not keep a view window above the terminal: {e}");
            false
        }
    }
}

/// Another terminal window was used: the view windows show its views and, on Windows, it owns
/// them (so they stay above the window in use).
pub fn follow_active(cx: &mut App) {
    drop_stale(cx);
    let Some((id, oh, _)) = window_hub::active_root(cx) else {
        return;
    };
    let list: Vec<(usize, WindowHandle<ViewWindow>, Option<WindowId>)> = entries(cx)
        .open
        .iter()
        .enumerate()
        .map(|(i, e)| (i, e.handle, e.owner))
        .collect();
    for (i, h, owner) in list {
        if owner != Some(id)
            && own(h.into(), oh, cx)
            && let Some(e) = entries(cx).open.get_mut(i)
        {
            e.owner = Some(id);
        }
        let _ = h.update(cx, |_, _, cx| cx.notify());
    }
}

/// The terminal window `closing` is about to close (called before its OS window goes, which
/// on Windows would take the windows it owns with it): its view windows move to the terminal
/// window that stays ([`next_owner`]). With none staying, the app is quitting: the windows close
/// and keep their place for the next start.
pub fn owner_closing(closing: WindowId, cx: &mut App) {
    drop_stale(cx);
    let ids = window_hub::terminal_window_ids(cx);
    let next = next_owner(Some(closing), window_hub::active_window_id(cx), &ids)
        .and_then(|id| window_hub::handle_of(id, cx).map(|h| (id, h)));
    let list: Vec<(usize, WindowHandle<ViewWindow>, View, Option<WindowId>)> = entries(cx)
        .open
        .iter()
        .enumerate()
        .map(|(i, e)| (i, e.handle, e.view, e.owner))
        .collect();
    for (i, h, v, owner) in list {
        match next {
            None => close_keeping_place(v, cx),
            Some(_) if owner != Some(closing) => {}
            Some((id, nh)) if own(h.into(), nh, cx) => {
                if let Some(e) = entries(cx).open.get_mut(i) {
                    e.owner = Some(id);
                }
                let _ = h.update(cx, |_, _, cx| cx.notify());
            }
            // Could not move it: it would go with the closing window. Back to the rail.
            Some(_) => cx.defer(move |cx| close_by_user(v, cx)),
        }
    }
}

/// The window of `v` closed without changing the saved list (the app is quitting, or no
/// terminal window is left): it opens again at the next start.
fn close_keeping_place(v: View, cx: &mut App) {
    let all = entries(cx);
    let Some(i) = all.open.iter().position(|e| e.view == v) else {
        return;
    };
    let e = all.open.remove(i);
    let _ = e.handle.update(cx, |_, w, _| w.remove_window());
}

/// The user closed the window of `v`: the view goes back to the rail, hidden. The terminal
/// window used last records it (and saves it; the other windows read it back), then the window
/// is closed by [`reconcile`].
pub fn close_by_user(v: View, cx: &mut App) {
    match window_hub::active_root(cx) {
        Some((_, _, root)) => root.update(cx, |r, cx| r.view_window_closed(v, cx)),
        None => close_keeping_place(v, cx),
    }
}

/// Bring the window of `v` up (a click on its rail icon or its shortcut). False when it has no
/// window (any more).
pub fn focus(v: View, cx: &mut App) -> bool {
    let Some(h) = find(v, cx) else {
        return false;
    };
    let ok = h.update(cx, |_, w, _| w.activate_window()).is_ok();
    if !ok {
        drop_stale(cx);
    }
    ok
}

/// After windows closed: a view window the system closed (not through [`close_by_user`] or
/// [`reconcile`]) puts its view back on the rail; with no terminal window left the rest close
/// keeping their place.
pub fn prune(cx: &mut App) {
    let gone = drop_stale(cx);
    if window_hub::is_quitting(cx) {
        return;
    }
    if window_hub::terminal_window_ids(cx).is_empty() {
        let views: Vec<View> = cx
            .try_global::<ViewWindows>()
            .map_or_else(Vec::new, |w| w.open.iter().map(|e| e.view).collect());
        cx.defer(move |cx| {
            for v in views {
                close_keeping_place(v, cx);
            }
        });
        return;
    }
    if !gone.is_empty() {
        cx.defer(move |cx| {
            for v in gone {
                close_by_user(v, cx);
            }
        });
    }
}

/// Esc in a view window: the keyboard goes back to the terminal window used last.
pub fn back_to_terminal(cx: &mut App) {
    if let Some((_, h, _)) = window_hub::active_root(cx) {
        let _ = h.update(cx, |_, w, _| w.activate_window());
    }
}

/// Save where the window of `v` is now (its own key, read only when a window opens).
fn save_bounds(v: View, r: Rect, cx: &mut App) {
    let Some(svc) = crate::app::services(cx) else {
        return;
    };
    cx.background_executor()
        .spawn(async move {
            let _ = svc.store().update_settings(|st| {
                let cur = st
                    .extra
                    .get(keys::VIEW_WINDOW_BOUNDS)
                    .and_then(|v| v.as_str())
                    .map(Remembered::parse)
                    .unwrap_or_default();
                st.extra.insert(
                    keys::VIEW_WINDOW_BOUNDS.to_string(),
                    cur.set(v, r).to_text().into(),
                );
            });
        })
        .detach();
}

/// The root view of a view window: a small header (name and close) and the view, drawn by the
/// root of the terminal window used last.
pub struct ViewWindow {
    view: View,
    focus: FocusHandle,
    save: Option<Task<()>>,
    _subs: Vec<gpui::Subscription>,
}

impl ViewWindow {
    fn new(view: View, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs =
            vec![cx.observe_window_bounds(window, |this, window, cx| this.moved(window, cx))];
        // The system close button: the view goes back to the rail (the window is closed then).
        window.on_window_should_close(cx, move |_, cx| {
            cx.defer(move |cx| close_by_user(view, cx));
            false
        });
        ViewWindow {
            view,
            focus: cx.focus_handle(),
            save: None,
            _subs: subs,
        }
    }

    /// Saved once it stops moving, not on every step of a drag.
    fn moved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (v, r) = (self.view, rect_of(window.bounds()));
        self.save = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            let _ = cx.update(|cx| save_bounds(v, r, cx));
        }));
    }
}

impl Render for ViewWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.view;
        let p = cx.try_global::<crate::ui::palette::Palette>().copied();
        let body = match window_hub::active_root(cx) {
            Some((_, _, root)) => root.update(cx, |r, cx| r.view_window_content(view, window, cx)),
            None => div()
                .p(px(12.0))
                .child("No terminal window is open.")
                .into_any_element(),
        };
        let mut el = div()
            .id("view-window")
            .key_context("ViewWindow")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(|ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    back_to_terminal(cx);
                }
            })
            // A click where nothing takes the keyboard still gives it to this window (for Esc).
            .on_any_mouse_down(cx.listener(|this, _, window, cx| {
                if window.focused(cx).is_none() {
                    window.focus(&this.focus);
                }
            }))
            .child(body);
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

    fn r(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn remembered_places_round_trip_and_bad_entries_are_skipped() {
        let m = Remembered::default()
            .set(View::Files, r(10.0, 20.0, 320.0, 520.0))
            .set(View::Transfers, r(-5.5, 0.0, 400.0, 300.0));
        assert_eq!(Remembered::parse(&m.to_text()), m);
        let bad = Remembered::parse(
            "files=1,2,3;nonsense=1,2,3,4;transfers=a,b,c,d;recent=NaN,0,300,300;;=;bookmarks=1,2,300,400",
        );
        assert_eq!(bad.get(View::Files), None);
        assert_eq!(bad.get(View::Transfers), None);
        assert_eq!(bad.get(View::Recent), None);
        assert_eq!(bad.get(View::Bookmarks), Some(r(1.0, 2.0, 300.0, 400.0)));
        assert_eq!(Remembered::parse(""), Remembered::default());
        // Too small is made the least size; not a number is not kept.
        let small = Remembered::default().set(View::Files, r(0.0, 0.0, 10.0, 10.0));
        assert_eq!(small.get(View::Files), Some(r(0.0, 0.0, MIN_W, MIN_H)));
        let nan = Remembered::default().set(View::Files, r(f32::NAN, 0.0, 300.0, 300.0));
        assert_eq!(nan.get(View::Files), None);
    }

    #[test]
    fn a_window_opens_where_it_was_if_that_is_on_a_screen() {
        let screen = [r(0.0, 0.0, 1920.0, 1080.0)];
        let owner = Some(r(100.0, 100.0, 1000.0, 640.0));
        let was = r(1500.0, 200.0, 300.0, 500.0);
        assert_eq!(opening_bounds(Some(was), owner, &screen), was);
        // Its top strip off every screen (a monitor that is gone): beside the owner instead.
        let gone = r(2500.0, 200.0, 300.0, 500.0);
        let at = opening_bounds(Some(gone), owner, &screen);
        assert_eq!(
            at,
            r(
                100.0 + 1000.0 - DEFAULT_W - INSET,
                172.0,
                DEFAULT_W,
                DEFAULT_H
            )
        );
        // Only its bottom on a screen: the title strip is what counts.
        let above = r(100.0, -490.0, 300.0, 500.0);
        assert_ne!(opening_bounds(Some(above), owner, &screen), above);
        // No display known: taken as it is.
        assert_eq!(opening_bounds(Some(gone), owner, &[]), gone);
        // Nothing stored and no owner: a fixed place with the default size.
        let none = opening_bounds(None, None, &screen);
        assert_eq!((none.w, none.h), (DEFAULT_W, DEFAULT_H));
        // An owner narrower than the window: its left edge, not left of it.
        let narrow = opening_bounds(None, Some(r(50.0, 0.0, 100.0, 100.0)), &screen);
        assert_eq!(narrow.x, 50.0);
    }

    #[test]
    fn the_next_owner_is_the_window_used_last_that_stays() {
        let open = [1, 2, 3];
        assert_eq!(next_owner(Some(2), Some(1), &open), Some(1));
        // The one used last is the one closing: the last opened that stays.
        assert_eq!(next_owner(Some(3), Some(3), &open), Some(2));
        assert_eq!(next_owner(None, None, &open), Some(3));
        // A stale active id (already gone) is not used.
        assert_eq!(next_owner(Some(1), Some(9), &open), Some(3));
        // Nothing stays.
        assert_eq!(next_owner(Some(1), Some(1), &[1]), None);
        assert_eq!(next_owner::<u8>(None, None, &[]), None);
    }
}
