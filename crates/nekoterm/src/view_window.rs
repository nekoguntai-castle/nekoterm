//! A view in a window of its own (step 3 of the movable views).
//!
//! Which views are in windows is one app-wide list ([`FloatsState`], saved on its own as
//! `ui.view_windows`). Terminal windows keep a copy that is only set from it and change it only
//! through [`change`] (their change applied to the list, never their whole copy, which may lag
//! behind); a settings read updates it only when newer than its last write. This module keeps
//! the OS windows in line with it: [`reconcile`] opens a window for each view in the list and
//! closes the others. There is one window per view in the whole app. The floating toolbar's
//! window (`rail_window`) is kept in the same list ([`Kind::Toolbar`]), so it is owned, re-owned
//! and handed on by the same code; the list's state code is generic ([`Shared`]) and also keeps
//! where the toolbar is.
//! * Dialogs and menus asked for from a view window are made in the terminal window
//!   (`Root::foreign`, `Root::in_own_window`), never bound to the view window.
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
//!   opens again, if that place is still on a screen ([`opening_bounds`]); also when it closes
//!   and, at once, when the app quits ([`save_all_bounds_now`]).

use crate::left_panel::{Floats, View, keys};
use crate::ui::flex::LayoutExt;
use crate::window_hub;
use gpui::{
    AnyWindowHandle, App, AppContext, Bounds, Context, FocusHandle, Global, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, Styled, Task, TitlebarOptions, Window,
    WindowBounds, WindowId, WindowKind, WindowOptions, div, point, px, size,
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

    pub(crate) fn meets(self, o: Rect) -> bool {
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

impl Shareable for Remembered {
    const KEY: &'static str = keys::VIEW_WINDOW_BOUNDS;
    const UNSAVED: &'static str = "Where the view windows are could not be saved:";

    fn rebase(mut self, before: Remembered, after: Remembered) -> Remembered {
        for i in 0..self.0.len() {
            if after.0[i] != before.0[i] {
                self.0[i] = after.0[i];
            }
        }
        self
    }

    fn to_text(self) -> String {
        Remembered::to_text(self)
    }

    fn state(cx: &App) -> Shared<Remembered> {
        cx.try_global::<RememberedGlobal>()
            .map(|g| g.0)
            .unwrap_or_default()
    }

    fn set_state(s: Shared<Remembered>, cx: &mut App) {
        cx.set_global(RememberedGlobal(s));
    }

    /// Read only when a view window opens: nothing to follow.
    fn follow(_: &mut App) {}
}

#[derive(Default)]
struct RememberedGlobal(Shared<Remembered>);

impl Global for RememberedGlobal {}

/// A terminal window read the settings: the remembered view window bounds in them are taken
/// when they are newer than what is held ([`Shared::on_read`]).
pub fn on_bounds_settings(stored: Remembered, read_gen: Option<u64>, cx: &mut App) {
    on_settings_of(stored, read_gen, cx);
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

/// A point `p` in the window at `from` (screen rectangles), as a point in the window at `to`:
/// the same place on screen, kept inside `to` (a menu asked for in a view window opens in the
/// terminal window, as near to where it was asked for as that window allows). Both rectangles
/// are drawing areas as `Window::bounds` gives them (on Windows the client area, from
/// `WM_MOVE`), the origin mouse positions count from. Logical pixels: two windows on screens with
/// different scales are off by the difference (not handled).
pub fn map_point(p: (f32, f32), from: Rect, to: Rect) -> (f32, f32) {
    let x = from.x + p.0 - to.x;
    let y = from.y + p.1 - to.y;
    let keep = |v: f32, most: f32| {
        if v.is_finite() {
            v.clamp(0.0, most.max(0.0))
        } else {
            0.0
        }
    };
    (keep(x, to.w), keep(y, to.h))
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

/// A value every terminal window shares and that is saved under one key of its own: which views
/// are in windows (`ui.view_windows`, [`FloatsState`]) and where the toolbar is
/// (`ui.rail_place`, `rail_window`). Terminal windows keep a copy that is only ever set from it,
/// and change it only through [`change_of`], which applies their change to the value (never their
/// whole copy, which may lag behind). It has one writer ([`pump`]): one write at a time, always
/// of the latest value, so writes never land out of order; while the value in memory is not on
/// disk yet (`dirty`, or a write in flight) it is the newer word, and a settings read never
/// replaces it.
pub trait Shareable: Copy + PartialEq + Default + Send + 'static {
    /// The settings key it is saved under (in `extra`).
    const KEY: &'static str;
    /// What the user is told when it could not be saved, before the reason.
    const UNSAVED: &'static str;
    /// The change a terminal window made from `before` to `after` in its copy, applied to the
    /// value held.
    fn rebase(self, before: Self, after: Self) -> Self;
    fn to_text(self) -> String;
    fn state(cx: &App) -> Shared<Self>;
    fn set_state(s: Shared<Self>, cx: &mut App);
    /// The value changed: every terminal window's copy and the windows follow it (on a later
    /// turn: this may run inside a window's update).
    fn follow(cx: &mut App);
}

/// The app-wide state of a [`Shareable`] value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Shared<T> {
    pub value: T,
    /// A settings read was taken.
    loaded: bool,
    /// A write of the value is in flight.
    writing: bool,
    /// The value in memory differs from what was last written (changed since, or a write failed).
    dirty: bool,
    /// The settings generation current when the last write landed: reads up to it are older.
    written_gen: u64,
    /// Writes that failed in a row.
    failures: u8,
}

/// Which views are in windows, app-wide: the one list (`ui.view_windows`), a [`Shared`] value.
pub type FloatsState = Shared<Floats>;

/// Writes retried after a failure before the user is told it is not saved (the value stays in
/// memory and is written with the next change).
const WRITE_TRIES: u8 = 3;

impl<T: Shareable> Shared<T> {
    /// A settings read (`read_gen` None: one that is not older than anything) carrying the value
    /// `stored`: the state after it, or None when it changes nothing. The first read is merged
    /// with changes made before it (they are kept, and written). Later reads are taken only when
    /// nothing is waiting to be written and they are newer than the last write.
    pub fn on_read(self, stored: T, read_gen: Option<u64>) -> Option<Shared<T>> {
        if !self.loaded {
            let value = stored.rebase(T::default(), self.value);
            return Some(Shared {
                value,
                loaded: true,
                dirty: self.dirty && value != stored,
                ..self
            });
        }
        if self.unsaved() || read_gen.is_some_and(|g| g <= self.written_gen) {
            return None;
        }
        (stored != self.value).then_some(Shared {
            value: stored,
            ..self
        })
    }

    /// The change a terminal window made from `before` to `after` in its copy, applied.
    pub fn change(self, before: T, after: T) -> Shared<T> {
        let value = self.value.rebase(before, after);
        Shared {
            value,
            dirty: self.dirty || value != self.value,
            ..self
        }
    }

    /// The value in memory is not on disk yet (a read then carries an older one).
    fn unsaved(self) -> bool {
        self.loaded && (self.writing || self.dirty)
    }

    /// The value a settings read should be taken with: the one in memory while it is not on disk
    /// yet, else `disk` (a panel reload then never strips or keeps a view by an old list).
    pub fn list_for_read(self, disk: T) -> T {
        if self.unsaved() { self.value } else { disk }
    }

    /// Start a write: the state with it in flight and the value to write; None when a write is
    /// in flight already (the next one starts when it lands), nothing waits, or the stored value
    /// was not read yet (writing first would drop what it holds).
    pub fn start_write(self) -> Option<(Shared<T>, T)> {
        if self.writing || !self.dirty || !self.loaded {
            return None;
        }
        Some((
            Shared {
                writing: true,
                dirty: false,
                ..self
            },
            self.value,
        ))
    }

    /// The write in flight landed (`ok`) at settings generation `read_gen`, or failed: then the
    /// value waits to be written again, and the generation is not moved on.
    pub fn write_done(self, ok: bool, read_gen: u64) -> Shared<T> {
        if ok {
            Shared {
                writing: false,
                written_gen: self.written_gen.max(read_gen),
                failures: 0,
                ..self
            }
        } else {
            Shared {
                writing: false,
                dirty: true,
                failures: self.failures.saturating_add(1),
                ..self
            }
        }
    }
}

impl Shareable for Floats {
    const KEY: &'static str = keys::VIEW_WINDOWS;
    const UNSAVED: &'static str = "Which views are in their own windows could not be saved:";

    fn rebase(self, before: Floats, after: Floats) -> Floats {
        Floats::rebase(self, before, after)
    }

    fn to_text(self) -> String {
        self.to_list()
    }

    fn state(cx: &App) -> FloatsState {
        floats_state(cx)
    }

    fn set_state(s: FloatsState, cx: &mut App) {
        set_floats_state(s, cx)
    }

    fn follow(cx: &mut App) {
        later(apply, cx);
    }
}

#[derive(Default)]
struct FloatsGlobal(FloatsState);

impl Global for FloatsGlobal {}

fn floats_state(cx: &App) -> FloatsState {
    cx.try_global::<FloatsGlobal>()
        .map(|g| g.0)
        .unwrap_or_default()
}

fn set_floats_state(s: FloatsState, cx: &mut App) {
    cx.set_global(FloatsGlobal(s));
}

/// The views in windows now (the app-wide list).
pub fn floats(cx: &App) -> Floats {
    floats_state(cx).value
}

/// The list a settings read is taken with ([`Shared::list_for_read`]).
pub fn list_for_read(disk: Floats, cx: &App) -> Floats {
    floats_state(cx).list_for_read(disk)
}

/// A terminal window read the settings: the list in them is taken when it is newer than the one
/// held; the windows and every terminal window's copy then follow it.
pub fn on_settings(stored: Floats, read_gen: Option<u64>, cx: &mut App) {
    on_settings_of(stored, read_gen, cx);
}

/// A terminal window changed its copy from `before` to `after` (a rail click, drop or menu
/// choice, or a view docked): the change is applied to the app-wide list, which is saved; the
/// windows and every terminal window's copy follow (deferred: this may run inside a window's
/// update).
pub fn change(before: Floats, after: Floats, cx: &mut App) {
    change_of(before, after, cx);
}

/// [`on_settings`] for any shared value.
pub fn on_settings_of<T: Shareable>(stored: T, read_gen: Option<u64>, cx: &mut App) {
    let cur = T::state(cx);
    if let Some(next) = cur.on_read(stored, read_gen) {
        T::set_state(next, cx);
        if next.value != cur.value {
            T::follow(cx);
        }
        pump::<T>(cx);
    }
}

/// [`change`] for any shared value.
pub fn change_of<T: Shareable>(before: T, after: T, cx: &mut App) {
    let next = T::state(cx).change(before, after);
    T::set_state(next, cx);
    T::follow(cx);
    pump::<T>(cx);
}

/// The one writer of a shared value: start a write of the latest value when none is in flight;
/// when it lands, the next one (a change made meanwhile) starts. A failed write is tried again a
/// few times; then the user is told, and the value waits for the next change.
fn pump<T: Shareable>(cx: &mut App) {
    let Some(svc) = crate::app::services(cx) else {
        return;
    };
    let Some((next, value)) = T::state(cx).start_write() else {
        return;
    };
    T::set_state(next, cx);
    let text = value.to_text();
    let write = cx.background_executor().spawn(async move {
        svc.store()
            .update_settings(|st| {
                st.extra.insert(T::KEY.to_string(), text.into());
            })
            .map(|_| ())
            .map_err(|e| crate::app::describe_store_error(&e))
    });
    cx.spawn(async move |cx| {
        let res = write.await;
        let _ = cx.update(|cx| {
            let s = T::state(cx).write_done(res.is_ok(), window_hub::current_read_gen(cx));
            T::set_state(s, cx);
            match res {
                Ok(()) => pump::<T>(cx),
                Err(why) if s.failures < WRITE_TRIES => {
                    eprintln!("nekoterm: could not save {}: {why}", T::KEY);
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(Duration::from_secs(2)).await;
                        let _ = cx.update(pump::<T>);
                    })
                    .detach();
                }
                Err(why) => window_hub::toast_active(
                    crate::ui::toast::ToastLevel::Warning,
                    format!("{} {why} It is saved with the next change.", T::UNSAVED),
                    cx,
                ),
            }
        });
    })
    .detach();
}

/// The list changed: every terminal window's copy and the windows follow it.
fn apply(cx: &mut App) {
    if window_hub::is_quitting(cx) {
        return;
    }
    for (_, h, root) in window_hub::live_roots(cx) {
        let _ = h.update(cx, |_, window, cx| {
            if let Some(r) = root.upgrade() {
                r.update(cx, |r, cx| r.floats_moved(window, cx));
            }
        });
    }
    // Followed by every window: the closes are taken.
    cx.set_global(ClosedByUser::default());
    reconcile(cx);
}

// ---------------------------------------------------------------- the windows

/// What one of these windows holds: a view, or the floating toolbar (`rail_window`). Both kinds
/// are owned, re-owned and handed on by the same code ([`follow_active`], [`owner_closing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A view's window (Bookmarks or Recent: the bookmark list's window).
    View(View),
    Toolbar,
}

impl Kind {
    fn view(self) -> Option<View> {
        match self {
            Kind::View(v) => Some(v),
            Kind::Toolbar => None,
        }
    }

    /// Is this the window that draws `v`?
    fn draws(self, v: View) -> bool {
        self.view().is_some_and(|w| Floats::NONE.with(w).holds(v))
    }
}

struct Entry {
    kind: Kind,
    handle: AnyWindowHandle,
    /// The terminal window that owns it (Windows), or None while it has none.
    owner: Option<WindowId>,
    /// Where it is on screen (kept as it moves).
    rect: Rect,
}

/// The open view windows and the floating toolbar's window (app-global).
#[derive(Default)]
struct ViewWindows {
    open: Vec<Entry>,
    /// The view window (or the toolbar window) that is the active OS window, as its own
    /// activation events said ([`note_activation`]). Never asked of the platform
    /// (`App::active_window`): that re-enters the X11 client, which is borrowed while gpui runs a
    /// window's close handler.
    active: Option<WindowId>,
}

impl Global for ViewWindows {}

fn entries(cx: &mut App) -> &mut ViewWindows {
    if cx.try_global::<ViewWindows>().is_none() {
        cx.set_global(ViewWindows::default());
    }
    cx.global_mut::<ViewWindows>()
}

/// The window of `v` (Bookmarks and Recent share the list's window).
fn find(v: View, cx: &App) -> Option<AnyWindowHandle> {
    cx.try_global::<ViewWindows>()?
        .open
        .iter()
        .find(|e| e.kind.draws(v))
        .map(|e| e.handle)
}

/// The floating toolbar's window, while it is open.
pub(crate) fn toolbar_window(cx: &App) -> Option<AnyWindowHandle> {
    cx.try_global::<ViewWindows>()?
        .open
        .iter()
        .find(|e| e.kind == Kind::Toolbar)
        .map(|e| e.handle)
}

/// Forget entries whose OS window is gone; returns what they held.
fn drop_stale(cx: &mut App) -> Vec<Kind> {
    let live: Vec<gpui::WindowId> = cx.windows().iter().map(|h| h.window_id()).collect();
    let all = entries(cx);
    let (keep, gone): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut all.open)
        .into_iter()
        .partition(|e| live.contains(&e.handle.window_id()));
    all.open = keep;
    gone.into_iter().map(|e| e.kind).collect()
}

/// Open a window for each view in the app-wide list ([`floats`]) that has none and close the
/// windows of views that are no longer in it (saving where they were); the same for the floating
/// toolbar (`rail_window::floating`). Call it outside any window's update (deferred).
pub fn reconcile(cx: &mut App) {
    if window_hub::is_quitting(cx) {
        return;
    }
    let floats = floats(cx);
    let toolbar = crate::rail_window::floating(cx);
    drop_stale(cx);
    let all = entries(cx);
    let (keep, gone): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut all.open)
        .into_iter()
        .partition(|e| match e.kind {
            Kind::View(v) => floats.views().any(|w| w == v),
            Kind::Toolbar => toolbar,
        });
    all.open = keep;
    for e in gone {
        remove_saving_place(e, cx);
    }
    for v in floats.views() {
        if find(v, cx).is_none() {
            open(v, cx);
        }
    }
    if toolbar && toolbar_window(cx).is_none() {
        crate::rail_window::open(cx);
    }
}

/// The name a view's window goes by: Bookmarks and Recent share the bookmark list's window.
pub fn title_of(v: View) -> &'static str {
    match v {
        View::Bookmarks | View::Recent => "Bookmarks",
        other => other.label(),
    }
}

/// Where a window is, as gpui opens a window with it (`Window::window_bounds`, the restore
/// bounds): saved and given back to `open_window`, so a window opens where it was. On Windows
/// `Window::bounds` counts from the client area's origin instead, which would move the window by
/// part of its title bar at each reopen.
pub(crate) fn saved_rect(w: &Window) -> Rect {
    rect_of(w.window_bounds().get_bounds())
}

pub fn rect_of(b: Bounds<gpui::Pixels>) -> Rect {
    Rect {
        x: f32::from(b.origin.x),
        y: f32::from(b.origin.y),
        w: f32::from(b.size.width),
        h: f32::from(b.size.height),
    }
}

fn remembered(cx: &App) -> Remembered {
    let s = <Remembered as Shareable>::state(cx);
    if s.loaded {
        return s.value;
    }
    let disk = cx
        .try_global::<crate::app::SettingsGlobal>()
        .and_then(|g| {
            g.0.extra
                .get(keys::VIEW_WINDOW_BOUNDS)
                .and_then(|v| v.as_str())
                .map(Remembered::parse)
        })
        .unwrap_or_default();
    disk.rebase(Remembered::default(), s.value)
}

/// The terminal window that owns a window opened now (the one used last), with where it is.
pub(crate) fn opening_owner(cx: &mut App) -> (Option<(WindowId, AnyWindowHandle)>, Option<Rect>) {
    let owner = window_hub::active_root(cx).map(|(id, h, _)| (id, h));
    let owner_rect = owner.and_then(|(_, h)| h.update(cx, |_, w, _| rect_of(w.bounds())).ok());
    (owner, owner_rect)
}

/// The screens, as rectangles.
pub(crate) fn display_rects(cx: &App) -> Vec<Rect> {
    cx.displays().iter().map(|d| rect_of(d.bounds())).collect()
}

/// A window just opened for `kind`: owned by `owner` (Windows) and kept in the list, so it is
/// re-owned and handed on with the others.
pub(crate) fn register(
    kind: Kind,
    handle: AnyWindowHandle,
    asked: Rect,
    owner: Option<(WindowId, AnyWindowHandle)>,
    cx: &mut App,
) {
    let mut e = Entry {
        kind,
        handle,
        owner: None,
        // Its drawing area (where its points count from), kept as it moves.
        rect: handle
            .update(cx, |_, w, _| rect_of(w.bounds()))
            .unwrap_or(asked),
    };
    if let Some((id, oh)) = owner
        && own(handle, oh, cx)
    {
        e.owner = Some(id);
    }
    entries(cx).open.push(e);
}

fn open(v: View, cx: &mut App) {
    let (owner, owner_rect) = opening_owner(cx);
    let displays = display_rects(cx);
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
        Ok(handle) => register(Kind::View(v), handle.into(), r, owner, cx),
        Err(err) => {
            eprintln!("nekoterm: could not open a window for {}: {err}", v.label());
            // Never a view that is "in a window" with no window: back to the rail.
            cx.defer(move |cx| back_to_rail(v, cx));
        }
    }
}

/// Make the terminal window `owner` the owner of the window `view` (a view's or the toolbar's;
/// Windows; elsewhere nothing to do). False when it could not be done.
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
/// them and the floating toolbar (so they stay above the window in use). One path for both.
pub fn follow_active(cx: &mut App) {
    drop_stale(cx);
    let Some((id, oh, _)) = window_hub::active_root(cx) else {
        return;
    };
    let list: Vec<(usize, AnyWindowHandle, Option<WindowId>)> = entries(cx)
        .open
        .iter()
        .enumerate()
        .map(|(i, e)| (i, e.handle, e.owner))
        .collect();
    for (i, h, owner) in list {
        if owner != Some(id)
            && own(h, oh, cx)
            && let Some(e) = entries(cx).open.get_mut(i)
        {
            e.owner = Some(id);
        }
        let _ = h.update(cx, |_, w, _| w.refresh());
    }
}

/// A window of `kind` could not be kept (its owner is going and it could not be moved, or the
/// system closed it): a view goes back to the rail, the toolbar back to the window's edge.
fn give_up(kind: Kind, cx: &mut App) {
    match kind {
        Kind::View(v) => back_to_rail(v, cx),
        Kind::Toolbar => crate::rail_window::back_to_edge(cx),
    }
}

/// The terminal window `closing` is about to close (called before its OS window goes, which
/// on Windows would take the windows it owns with it): its view windows and the floating toolbar
/// move to the terminal window that stays ([`next_owner`]). With none staying, the app is
/// quitting: the windows close and keep their place for the next start.
pub fn owner_closing(closing: WindowId, cx: &mut App) {
    drop_stale(cx);
    let ids = window_hub::terminal_window_ids(cx);
    let next = next_owner(Some(closing), window_hub::active_window_id(cx), &ids)
        .and_then(|id| window_hub::handle_of(id, cx).map(|h| (id, h)));
    let list: Vec<(usize, AnyWindowHandle, Kind, Option<WindowId>)> = entries(cx)
        .open
        .iter()
        .enumerate()
        .map(|(i, e)| (i, e.handle, e.kind, e.owner))
        .collect();
    if next.is_none() {
        // The app is going: saved now, a write in the background could be cut off.
        let _ = save_all_bounds_now(cx);
    }
    for (i, h, kind, owner) in list {
        match next {
            None => close_keeping_place(kind, cx),
            Some(_) if owner != Some(closing) => {}
            Some((id, nh)) if own(h, nh, cx) => {
                if let Some(e) = entries(cx).open.get_mut(i) {
                    e.owner = Some(id);
                }
                let _ = h.update(cx, |_, w, _| w.refresh());
            }
            // Could not move it: it would go with the closing window.
            Some(_) => cx.defer(move |cx| give_up(kind, cx)),
        }
    }
}

/// The window of `kind` closed without changing what is saved (the app is quitting, or no
/// terminal window is left): it opens again at the next start. Where it was is saved by the
/// caller first ([`save_all_bounds_now`]).
fn close_keeping_place(kind: Kind, cx: &mut App) {
    let all = entries(cx);
    let Some(i) = all.open.iter().position(|e| e.kind == kind) else {
        return;
    };
    let e = all.open.remove(i);
    let _ = e.handle.update(cx, |_, w, _| w.remove_window());
}

/// Close the floating toolbar's window without saving where it is (it is about to open again at
/// a place just saved: its grip was let go elsewhere).
pub(crate) fn close_toolbar_window(cx: &mut App) {
    close_keeping_place(Kind::Toolbar, cx);
}

/// Close the OS window of `e`, saving where it is first (a move less than the save delay ago
/// would be lost with the window).
fn remove_saving_place(e: Entry, cx: &mut App) {
    let kind = e.kind;
    let at = e
        .handle
        .update(cx, |_, w, _| {
            let r = saved_rect(w);
            w.remove_window();
            r
        })
        .ok();
    if let Some(r) = at {
        save_place(kind, r, cx);
    }
}

/// Save where the window of `kind` is now (its own key, read only when a window opens).
fn save_place(kind: Kind, r: Rect, cx: &mut App) {
    match kind {
        Kind::View(v) => save_bounds(v, r, cx),
        Kind::Toolbar => crate::rail_window::save_origin(r, cx),
    }
}

/// The user closed the window of `v`: the view goes back to the rail, hidden. Taken off the
/// app-wide list (not a terminal window's copy, which may lag behind), then [`reconcile`] closes
/// the window.
/// Every terminal window then counts it as closed by the user (the Files icon brings a file view
/// back, [`closed_by_user`]).
pub fn close_by_user(v: View, cx: &mut App) {
    let by_user = closed_by_user(cx).with(v);
    cx.set_global(ClosedByUser(by_user));
    back_to_rail(v, cx);
}

/// The window of `v` could not be opened or kept: the view goes back to the rail, hidden, as
/// [`close_by_user`] but not closed by the user.
fn back_to_rail(v: View, cx: &mut App) {
    let cur = floats(cx);
    change(cur, cur.without(v), cx);
}

/// The views whose windows the user closed since the list was last followed ([`apply`]):
/// only these count as closed by the user when they leave the list (not a view docked from its
/// window, or a window another view took).
#[derive(Default)]
struct ClosedByUser(Floats);

impl Global for ClosedByUser {}

/// The views whose windows the user closed, not yet followed by every terminal window.
pub fn closed_by_user(cx: &App) -> Floats {
    cx.try_global::<ClosedByUser>()
        .map(|g| g.0)
        .unwrap_or_default()
}

/// Put the keyboard in `target`, drawn in the window of `v`, and bring that window up (the
/// files key with a browser in its own window). False when `v` has no window.
pub fn focus_in(v: View, target: FocusHandle, cx: &mut App) -> bool {
    let Some(h) = find(v, cx) else {
        return false;
    };
    h.update(cx, |_, w, _| {
        w.activate_window();
        w.focus(&target);
        w.refresh();
    })
    .is_ok()
}

/// Is `id` the OS window of a view in its own window (or of the floating toolbar)?
pub fn is_view_window(id: WindowId, cx: &App) -> bool {
    cx.try_global::<ViewWindows>()
        .is_some_and(|w| w.open.iter().any(|e| e.handle.window_id() == id))
}

/// Draw every view window again (a question opened or closed in a terminal window changes what
/// they show: the "answer the question first" cover). Deferred: callers run inside an update.
pub fn redraw_all(cx: &mut App) {
    cx.defer(|cx| {
        let hs: Vec<_> = cx
            .try_global::<ViewWindows>()
            .map(|w| w.open.iter().map(|e| e.handle).collect())
            .unwrap_or_default();
        for h in hs {
            let _ = h.update(cx, |_, w, _| w.refresh());
        }
    });
}

/// Is a view window (or the floating toolbar) the active OS window (a dialog asked for now came
/// from it)? From the windows' own activation events, so it is safe inside any platform callback.
pub fn view_window_active(cx: &App) -> bool {
    cx.try_global::<ViewWindows>().is_some_and(|w| {
        w.active
            .is_some_and(|id| w.open.iter().any(|e| e.handle.window_id() == id))
    })
}

/// The active view window after window `id` became active (`active`) or stopped being so: a
/// window that stops being active clears the record only if it is the one recorded (the next
/// window's activation may come first).
pub fn note_activation<T: Copy + PartialEq>(cur: Option<T>, id: T, active: bool) -> Option<T> {
    if active {
        Some(id)
    } else if cur == Some(id) {
        None
    } else {
        cur
    }
}

/// Record an activation event of one of these windows (its `observe_window_activation`).
pub(crate) fn activation_changed(window: &Window, cx: &mut App) {
    let (id, on) = (
        window.window_handle().window_id(),
        window.is_window_active(),
    );
    let all = entries(cx);
    all.active = note_activation(all.active, id, on);
}

/// One of these windows moved: where it is drawn now is kept (for points mapped out of it).
pub(crate) fn note_moved(window: &Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    let drawn = rect_of(window.bounds());
    if let Some(e) = entries(cx)
        .open
        .iter_mut()
        .find(|e| e.handle.window_id() == id)
    {
        e.rect = drawn;
    }
}

/// Run `f` on a later turn of the main loop: never inside the update or platform callback that
/// asked for it (gpui's `defer` can still run inside a window's close handler, where opening a
/// window or asking for the screens re-enters the platform client).
pub(crate) fn later(f: fn(&mut App), cx: &mut App) {
    cx.spawn(async move |cx| {
        let _ = cx.update(f);
    })
    .detach();
}

/// Where the window that draws `v` is, its drawing area in screen coordinates (gpui's
/// `Window::bounds`: on Windows the client area's origin from `WM_MOVE`, the same origin the
/// points in its mouse events count from). A browser's menu request reaches the terminal window
/// through a subscription with a point in this window.
pub fn view_rect(v: View, cx: &App) -> Option<Rect> {
    cx.try_global::<ViewWindows>()?
        .open
        .iter()
        .find(|e| e.kind.draws(v))
        .map(|e| e.rect)
}

/// Where the floating toolbar's window is drawn (as [`view_rect`]).
pub(crate) fn toolbar_rect(cx: &App) -> Option<Rect> {
    cx.try_global::<ViewWindows>()?
        .open
        .iter()
        .find(|e| e.kind == Kind::Toolbar)
        .map(|e| e.rect)
}

/// Save where every view window and the floating toolbar are now, at once (the app is quitting:
/// a move less than the save delay ago would be lost).
pub fn save_all_bounds_now(cx: &mut App) -> Result<(), String> {
    let Some(svc) = crate::app::services(cx) else {
        return Ok(());
    };
    let handles: Vec<(Kind, AnyWindowHandle)> =
        cx.try_global::<ViewWindows>().map_or_else(Vec::new, |w| {
            w.open.iter().map(|e| (e.kind, e.handle)).collect()
        });
    let mut at = Vec::new();
    let mut toolbar = None;
    for (kind, h) in handles {
        if let Ok(r) = h.update(cx, |_, w, _| saved_rect(w)) {
            match kind {
                Kind::View(v) => at.push((v, r)),
                Kind::Toolbar => toolbar = Some(r),
            }
        }
    }
    let rem_state = <Remembered as Shareable>::state(cx);
    if at.is_empty() && toolbar.is_none() && !rem_state.unsaved() {
        return Ok(());
    }
    let remembered_next = if !at.is_empty() || rem_state.unsaved() {
        let cur = rem_state.value;
        let next = at.iter().fold(cur, |m, (v, r)| m.set(*v, *r));
        if next != cur {
            <Remembered as Shareable>::set_state(rem_state.change(cur, next), cx);
        }
        Some(next)
    } else {
        None
    };
    let res = svc.store().update_settings(|st| {
        if let Some(in_mem) = remembered_next {
            let disk = st
                .extra
                .get(keys::VIEW_WINDOW_BOUNDS)
                .and_then(|v| v.as_str())
                .map(Remembered::parse)
                .unwrap_or_default();
            let merged = disk.rebase(Remembered::default(), in_mem);
            st.extra.insert(
                keys::VIEW_WINDOW_BOUNDS.to_string(),
                merged.to_text().into(),
            );
        }
        if let Some(r) = toolbar {
            st.extra.insert(
                crate::rail_place::keys::WINDOW_BOUNDS.to_string(),
                crate::rail_place::origin_text(r.x, r.y).into(),
            );
        }
    });
    res.map(|_| ()).map_err(|e| {
        let why = crate::app::describe_store_error(&e);
        eprintln!("nekoterm: could not save the view window places at quit: {why}");
        why
    })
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
/// [`reconcile`]) puts its view back on the rail (the toolbar's window: the toolbar back on the
/// edge); with no terminal window left the rest close keeping their place; else the rest follow
/// the terminal window used last of those left ([`follow_active`]).
pub fn prune(cx: &mut App) {
    let gone = drop_stale(cx);
    if window_hub::is_quitting(cx) {
        return;
    }
    if window_hub::terminal_window_ids(cx).is_empty() {
        let kinds: Vec<Kind> = cx
            .try_global::<ViewWindows>()
            .map_or_else(Vec::new, |w| w.open.iter().map(|e| e.kind).collect());
        cx.defer(move |cx| {
            let _ = save_all_bounds_now(cx);
            for k in kinds {
                close_keeping_place(k, cx);
            }
        });
        return;
    }
    if !gone.is_empty() {
        cx.defer(move |cx| {
            for k in gone {
                give_up(k, cx);
            }
        });
    }
    // A terminal window closed and no other may become active (its activation is what normally
    // moves them): the view windows and the floating toolbar follow the terminal window used last
    // of those left now, so none keeps drawing or acting on the closed one's root. On a later
    // turn: this runs from a window's close.
    later(follow_active, cx);
}

/// Esc in a view window: the keyboard goes back to the terminal window used last.
pub fn back_to_terminal(cx: &mut App) {
    if let Some((_, h, _)) = window_hub::active_root(cx) {
        let _ = h.update(cx, |_, w, _| w.activate_window());
    }
}

/// Save where the window of `v` is now (its own key, read only when a window opens): kept
/// app-wide and written by the one writer of [`Remembered`] (latest bounds only, in order).
fn save_bounds(v: View, r: Rect, cx: &mut App) {
    let cur = <Remembered as Shareable>::state(cx).value;
    let next = cur.set(v, r);
    if cur != next {
        change_of(cur, next, cx);
    }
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
        let subs = vec![
            cx.observe_window_bounds(window, |this, window, cx| this.moved(window, cx)),
            cx.observe_window_activation(window, |_, window, cx| activation_changed(window, cx)),
        ];
        // The system close button: the view goes back to the rail (the window is closed then).
        window.on_window_should_close(cx, move |_, cx| {
            crate::window_hub::after_platform_callback(cx, move |cx| close_by_user(view, cx));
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
        let (v, r) = (self.view, saved_rect(window));
        note_moved(window, cx);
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
        let mut blocked = false;
        let body = match window_hub::active_root(cx) {
            Some((_, _, root)) => root.update(cx, |r, cx| {
                blocked = r.has_modal();
                r.view_window_content(view, window, cx)
            }),
            None => div()
                .p(px(12.0))
                .child("No terminal window is open.")
                .into_any_element(),
        };
        // A question is open in the terminal window: the keyboard leaves the view (its keys, a
        // browser's Delete for one, must not act behind the question).
        if blocked && !self.focus.is_focused(window) {
            window.focus(&self.focus);
        }
        let mut el = div()
            .id("view-window")
            .key_context("ViewWindow")
            .track_focus(&self.focus)
            .size_full()
            .vbox()
            // Esc that nothing inside used: a key binding that took it (gpui runs bindings before
            // key-down listeners) or a view that handled it (an edit cancelled, a field cleared:
            // they stop it) never gets here. A browser's own Esc gives the keyboard back through
            // the root (`leave_dock`).
            .on_key_down(|ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    cx.stop_propagation();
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

    use crate::left_panel::View::{Files, QuickCommands, Transfers};

    fn loaded(f: Floats) -> FloatsState {
        FloatsState::default().on_read(f, Some(1)).unwrap()
    }

    #[test]
    fn the_first_read_is_taken_and_a_read_older_than_a_write_never_puts_an_old_list_back() {
        let a = Floats::NONE.with(Files);
        let s = loaded(a);
        assert_eq!(s.value, a);
        // Window A puts Transfers in a window: the list is written on its own.
        let s = s.change(a, a.with(Transfers));
        let newer = a.with(Transfers);
        assert_eq!(s.value, newer);
        // Not written yet: a read carries an older list, ignored.
        assert_eq!(s.on_read(a, None), None);
        let (s, list) = s.start_write().unwrap();
        assert_eq!(list, newer);
        // While the write is in flight, any read (another window's panel write landing) may be
        // older than it: ignored.
        assert_eq!(s.on_read(a, Some(7)), None);
        assert_eq!(s.on_read(a, None), None);
        // The write landed at generation 7: reads up to 7 are older, ignored.
        let s = s.write_done(true, 7);
        assert_eq!(s.start_write(), None);
        assert_eq!(s.on_read(a, Some(7)), None);
        assert_eq!(s.on_read(a, Some(5)), None);
        // The same list: nothing changes.
        assert_eq!(s.on_read(newer, Some(8)), None);
        // A newer read (an import, another process) is taken.
        assert_eq!(
            s.on_read(Floats::NONE, Some(8)).map(|s| s.value),
            Some(Floats::NONE)
        );
        assert_eq!(
            s.on_read(Floats::NONE, None).map(|s| s.value),
            Some(Floats::NONE)
        );
    }

    #[test]
    fn the_active_view_window_follows_its_own_activation_events() {
        // View window 1 comes up, then 2: the second one is recorded even when 1's "inactive"
        // arrives after it.
        let a = note_activation(None, 1, true);
        assert_eq!(a, Some(1));
        let a = note_activation(a, 2, true);
        let a = note_activation(a, 1, false);
        assert_eq!(a, Some(2));
        // The terminal window takes over: 2 goes inactive, none is in front.
        assert_eq!(note_activation(a, 2, false), None);
        assert_eq!(note_activation::<u8>(None, 3, false), None);
    }

    #[test]
    fn a_failed_write_keeps_the_list_and_a_later_reload_never_puts_the_old_one_back() {
        let a = Floats::NONE.with(Files);
        let s = loaded(a).change(a, a.with(Transfers));
        let (s, _) = s.start_write().unwrap();
        // The write failed (the database was busy): the generation does not move on, the list
        // waits to be written again, and a later unrelated reload (still the old list on disk)
        // is not taken.
        let s = s.write_done(false, 9);
        assert_eq!(s.written_gen, 0);
        assert_eq!(s.on_read(a, Some(12)), None);
        assert_eq!(s.value, a.with(Transfers));
        assert_eq!(s.list_for_read(a), a.with(Transfers));
        // Tried again: the same (latest) list.
        let (s, list) = s.start_write().unwrap();
        assert_eq!(list, a.with(Transfers));
        let s = s.write_done(true, 13);
        assert_eq!(s.failures, 0);
        // On disk now: reads are taken again when newer.
        assert_eq!(s.list_for_read(a), a);
        assert!(s.on_read(a, Some(14)).is_some());
    }

    #[test]
    fn one_write_at_a_time_and_always_the_latest_list() {
        let a = Floats::NONE.with(Files);
        let s = loaded(a).change(a, a.with(Transfers));
        let (s, first) = s.start_write().unwrap();
        // Two more changes while the first write is in flight: no second write starts (it could
        // land before the first).
        let s = s
            .change(s.value, s.value.without(Files))
            .change(Floats::NONE, Floats::NONE.with(QuickCommands));
        assert_eq!(s.start_write(), None);
        // The first one lands: the next write carries the latest list, once.
        let s = s.write_done(true, 4);
        let (s, second) = s.start_write().unwrap();
        assert_eq!(first, a.with(Transfers));
        assert_eq!(second, Floats::NONE.with(Transfers).with(QuickCommands));
        let s = s.write_done(true, 5);
        assert_eq!(s.start_write(), None);
    }

    #[test]
    fn a_change_made_before_the_first_read_is_merged_with_the_stored_list() {
        // A rail choice before the settings were read: nothing is written yet (it would drop
        // the stored windows) ...
        let s = FloatsState::default().change(Floats::NONE, Floats::NONE.with(QuickCommands));
        assert_eq!(s.start_write(), None);
        // ... and the first read keeps both: the stored windows and the change, then writes.
        let s = s.on_read(Floats::NONE.with(Files), Some(3)).unwrap();
        assert_eq!(s.value, Floats::NONE.with(Files).with(QuickCommands));
        let (_, list) = s.start_write().unwrap();
        assert_eq!(list, s.value);
        // With no change before it, the first read is taken as it is and nothing is written.
        let s = loaded(Floats::NONE.with(Files));
        assert_eq!(s.start_write(), None);
    }

    #[test]
    fn a_window_that_lags_behind_never_closes_windows_it_did_not_know() {
        // App-wide: Server and Transfers. A terminal window still holding only Server (it has not
        // seen Transfers yet) closes Server, or adds Quick commands: Transfers stays either way.
        let s = loaded(Floats::NONE.with(Files).with(Transfers));
        let stale = Floats::NONE.with(Files);
        assert_eq!(
            s.change(stale, Floats::NONE).value,
            Floats::NONE.with(Transfers)
        );
        assert_eq!(
            s.change(stale, stale.with(QuickCommands)).value,
            s.value.with(QuickCommands)
        );
        // Closing by the user works on the app-wide list (`close_by_user`), whatever a window's
        // copy holds.
        assert_eq!(
            s.change(s.value, s.value.without(Transfers)).value,
            Floats::NONE.with(Files)
        );
    }

    #[test]
    fn a_menu_asked_for_in_a_view_window_opens_at_the_same_place_inside_the_terminal() {
        let term = r(100.0, 100.0, 1000.0, 700.0);
        let view = r(900.0, 200.0, 320.0, 520.0);
        // The view window's point (10, 40) is (910, 240) on screen: (810, 140) in the terminal.
        assert_eq!(map_point((10.0, 40.0), view, term), (810.0, 140.0));
        // Off the terminal window (the view window is beside it): kept inside it.
        let beside = r(1200.0, 50.0, 320.0, 520.0);
        assert_eq!(map_point((10.0, 10.0), beside, term), (1000.0, 0.0));
        assert_eq!(map_point((f32::NAN, 5.0), view, term), (0.0, 105.0));
    }

    #[test]
    fn remembered_bounds_serialize_writes_and_merge_per_view() {
        let f1 = r(10.0, 20.0, 320.0, 520.0);
        let f2 = r(40.0, 50.0, 360.0, 540.0);
        let t1 = r(500.0, 100.0, 300.0, 400.0);

        // Early move before first read merges with stored bounds for other views.
        let early = Shared::<Remembered>::default()
            .change(Remembered::default(), Remembered::default().set(Files, f1));
        assert_eq!(early.start_write(), None);
        let s = early
            .on_read(Remembered::default().set(Transfers, t1), Some(1))
            .unwrap();
        assert_eq!(s.value.get(Files), Some(f1));
        assert_eq!(s.value.get(Transfers), Some(t1));

        // First write starts; a second move while writing waits instead of running concurrently.
        let (s, first_written) = s.start_write().unwrap();
        assert_eq!(first_written.get(Files), Some(f1));
        assert_eq!(first_written.get(Transfers), Some(t1));
        let s = s.change(s.value, s.value.set(Files, f2));
        assert_eq!(s.start_write(), None);
        // Stale read while write is in flight is ignored.
        assert_eq!(s.on_read(Remembered::default(), Some(5)), None);

        // First write finishes; next write carries the latest merged bounds.
        let s = s.write_done(true, 3);
        let (s, second_written) = s.start_write().unwrap();
        assert_eq!(second_written.get(Files), Some(f2));
        assert_eq!(second_written.get(Transfers), Some(t1));
        let s = s.write_done(true, 4);
        assert_eq!(s.start_write(), None);
        // Reads at or older than written_gen are ignored; newer reads apply.
        assert_eq!(s.on_read(Remembered::default(), Some(4)), None);
        assert_eq!(
            s.on_read(Remembered::default(), Some(5)).map(|n| n.value),
            Some(Remembered::default())
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn save_bounds_updates_remembered_in_memory_immediately(cx: &mut gpui::TestAppContext) {
        let f1 = r(120.0, 80.0, 340.0, 500.0);
        let f2 = r(220.0, 140.0, 380.0, 560.0);
        cx.update(|app| {
            on_bounds_settings(Remembered::default().set(Files, f1), Some(1), app);
            assert_eq!(remembered(app).get(Files), Some(f1));
            // Saving new bounds immediately updates in-memory remembered() without waiting for a reload.
            save_bounds(Files, f2, app);
            assert_eq!(remembered(app).get(Files), Some(f2));
        });
    }
}
