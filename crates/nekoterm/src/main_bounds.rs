//! Pure parsing, serialization, display-intersection placement, and single-writer state for
//! persistent main terminal window bounds (`ui.main_window_bounds`).

use crate::view_window::{Rect, rect_of};
use crate::window_hub::{MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH};
use gpui::{Bounds, Window, WindowBounds, point, px, size};

/// Settings key (in `AppSettings::extra`, machine-local and page-less). One app-wide value that
/// means only "where a brand-new first window opens" (the active window's place at quit). The
/// windows of a restored session open at their own places, kept in the session snapshot
/// (`session_restore::SessionWindow::bounds`).
pub const KEY: &str = "ui.main_window_bounds";

/// Maximum accepted width or height in logical pixels.
pub const MAX_SIDE: f32 = 100_000.0;

/// Height of the top grab strip that must intersect at least one live display when restoring.
pub const GRAB_STRIP: f32 = 32.0;

/// Coordinate threshold below which Windows reports a minimized window at 100% DPI (`-32000`);
/// scaled DPI minimization is caught by `IsIconic` (`minimized`) and zero-sized `drawn` bounds.
const MINIMIZED_COORD_SENTINEL: f32 = -30_000.0;

/// Persisted geometry and maximized state of the main terminal window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MainWindowBounds {
    pub rect: Rect,
    pub maximized: bool,
}

fn all_finite(r: Rect) -> bool {
    r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite()
}

/// Validate and clamp a rectangle for the main window.
///
/// Rejects non-finite coordinates or non-positive (`<= 0.0`) dimensions; clamps positive sizes to
/// `[MIN_WINDOW_WIDTH, MAX_SIDE]` by `[MIN_WINDOW_HEIGHT, MAX_SIDE]`.
pub fn sanitize_rect(r: Rect) -> Option<Rect> {
    if !all_finite(r) || r.w <= 0.0 || r.h <= 0.0 {
        return None;
    }
    Some(Rect {
        x: r.x,
        y: r.y,
        w: r.w.clamp(MIN_WINDOW_WIDTH, MAX_SIDE),
        h: r.h.clamp(MIN_WINDOW_HEIGHT, MAX_SIDE),
    })
}

impl MainWindowBounds {
    /// Construct sanitized bounds, or `None` if the rectangle is non-finite or non-positive.
    pub fn new(rect: Rect, maximized: bool) -> Option<Self> {
        Some(Self {
            rect: sanitize_rect(rect)?,
            maximized,
        })
    }

    /// Parse stored `ui.main_window_bounds` text (`"x,y,w,h"` or `"x,y,w,h,maximized"`).
    ///
    /// Returns `None` on empty, malformed, non-finite, zero/negative size, or unknown state text.
    pub fn parse(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        let parts: Vec<&str> = trimmed.split(',').collect();
        let (x, y, w, h, maximized) = match parts.as_slice() {
            [x, y, w, h] => (x, y, w, h, false),
            [x, y, w, h, state] if state.trim().eq_ignore_ascii_case("maximized") => {
                (x, y, w, h, true)
            }
            _ => return None,
        };
        let x = x.trim().parse::<f32>().ok()?;
        let y = y.trim().parse::<f32>().ok()?;
        let w = w.trim().parse::<f32>().ok()?;
        let h = h.trim().parse::<f32>().ok()?;
        Self::new(Rect { x, y, w, h }, maximized)
    }

    /// Serialize to the text format stored under `ui.main_window_bounds`.
    pub fn to_text(self) -> String {
        let r = self.rect;
        if self.maximized {
            format!("{},{},{},{},maximized", r.x, r.y, r.w, r.h)
        } else {
            format!("{},{},{},{}", r.x, r.y, r.w, r.h)
        }
    }

    /// Convert to gpui `WindowBounds` for `WindowOptions::window_bounds`.
    pub fn to_gpui(self) -> WindowBounds {
        let bounds = Bounds::new(
            point(px(self.rect.x), px(self.rect.y)),
            size(px(self.rect.w), px(self.rect.h)),
        );
        if self.maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        }
    }
}

/// Extract persistable bounds from a window's `WindowBounds`, live drawing rect (`window.bounds()`),
/// platform minimized state, and explicit fullscreen state (`window.is_fullscreen()`).
///
/// Never persists fullscreen windows (checked both via `WindowBounds::Fullscreen` and `fullscreen`,
/// since X11's `window_bounds()` reports `Windowed` while fullscreen), minimized windows,
/// zero-sized rects, or non-finite rects. Preserves the normal restore rectangle when
/// `WindowBounds::Maximized`.
pub fn from_window_state(
    window_bounds: WindowBounds,
    drawn: Rect,
    minimized: bool,
    fullscreen: bool,
) -> Option<MainWindowBounds> {
    if minimized || fullscreen {
        return None;
    }
    if !all_finite(drawn)
        || drawn.w <= 0.0
        || drawn.h <= 0.0
        || drawn.x <= MINIMIZED_COORD_SENTINEL
        || drawn.y <= MINIMIZED_COORD_SENTINEL
    {
        return None;
    }
    let (raw_rect, maximized) = match window_bounds {
        WindowBounds::Fullscreen(_) => return None,
        WindowBounds::Windowed(b) => (rect_of(b), false),
        WindowBounds::Maximized(b) => (rect_of(b), true),
    };
    if raw_rect.x <= MINIMIZED_COORD_SENTINEL || raw_rect.y <= MINIMIZED_COORD_SENTINEL {
        return None;
    }
    MainWindowBounds::new(raw_rect, maximized)
}

/// Capture persistable bounds from a live gpui `Window`.
pub fn capture_window(window: &Window) -> Option<MainWindowBounds> {
    from_window_state(
        window.window_bounds(),
        rect_of(window.bounds()),
        crate::native_window::is_minimized(window),
        window.is_fullscreen(),
    )
}

/// Pick the display index in `displays` that should host `rect` when restoring.
///
/// Prefers the display containing `rect`'s center (matching Windows gpui's `check_given_bounds`),
/// falling back to the first display intersecting the top grab strip. Returns `None` when
/// `displays` is empty or the top grab strip intersects no display.
pub fn resolve_opening_display_index(rect: Rect, displays: &[Rect]) -> Option<usize> {
    let rect = sanitize_rect(rect)?;
    let strip = Rect {
        h: GRAB_STRIP.min(rect.h),
        ..rect
    };
    let strip_hit = displays.iter().position(|d| strip.meets(*d))?;
    let cx = rect.x + rect.w * 0.5;
    let cy = rect.y + rect.h * 0.5;
    let center_hit = displays
        .iter()
        .position(|d| cx >= d.x && cx < d.x + d.w && cy >= d.y && cy < d.y + d.h);
    Some(center_hit.unwrap_or(strip_hit))
}

/// Decide whether `prune_closed_windows` should save a removed window's cached `last_valid_bounds`
/// as a fallback when a window closed externally without running `close_window_preserving_app`.
pub fn prune_fallback_bounds(
    quitting: bool,
    saved_on_close: bool,
    was_active: bool,
    remaining_windows: usize,
    last_valid_bounds: Option<MainWindowBounds>,
    current_saved: Option<MainWindowBounds>,
) -> Option<MainWindowBounds> {
    if quitting || saved_on_close {
        return None;
    }
    if !was_active && remaining_windows > 0 {
        return None;
    }
    let bounds = last_valid_bounds?;
    (current_saved != Some(bounds)).then_some(bounds)
}

/// Run `write` only if `seq` is newer than the last committed sequence, advancing `*commit_seq`
/// strictly after `write` succeeds so a failed transaction never poisons subsequent retries.
pub fn commit_if_newer<E>(
    commit_seq: &std::sync::Mutex<u64>,
    seq: u64,
    write: impl FnOnce() -> Result<(), E>,
) -> Result<bool, E> {
    let mut guard = commit_seq.lock().unwrap_or_else(|e| e.into_inner());
    if seq <= *guard {
        return Ok(false);
    }
    write()?;
    *guard = seq;
    Ok(true)
}

/// Bounds chosen for a window about to open, with the index in the `displays` slice of the display
/// that hosts them (`None` when no display information was available).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OpeningBounds {
    pub bounds: MainWindowBounds,
    pub display: Option<usize>,
    /// The sanitized rectangle as stored, before fitting. Differs from `bounds.rect` when the
    /// display was too small for it (see `FittedRestore`).
    pub stored: Rect,
}

/// A restored window whose stored rectangle did not fit its display. While the window still has
/// the fitted rectangle, saving writes the stored one back, so a launch on a small display does
/// not lose the size chosen on a big one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FittedRestore {
    pub stored: Rect,
    pub fitted: Rect,
}

impl FittedRestore {
    /// `Some` only when fitting changed the rectangle.
    pub fn of(opening: &OpeningBounds) -> Option<Self> {
        (opening.stored != opening.bounds.rect).then_some(Self {
            stored: opening.stored,
            fitted: opening.bounds.rect,
        })
    }

    /// The record after the window was seen at `captured`: kept while the window is still at
    /// the fitted rectangle, gone for good from its first move or resize (also when it is sized
    /// back to the fitted rectangle later).
    pub fn after_capture(restore: Option<Self>, captured: MainWindowBounds) -> Option<Self> {
        restore.filter(|f| f.fitted == captured.rect)
    }

    /// What to save for `captured`: the stored rectangle while the window is still at the fitted
    /// one (the maximized flag is the captured one), else `captured`. The second value is false
    /// once the person moved or resized the window, when the restore record should be dropped.
    pub fn to_save(restore: Option<Self>, captured: MainWindowBounds) -> (MainWindowBounds, bool) {
        match restore {
            Some(f) if f.fitted == captured.rect => (
                MainWindowBounds {
                    rect: f.stored,
                    maximized: captured.maximized,
                },
                true,
            ),
            _ => (captured, false),
        }
    }
}

/// Height reserved at the bottom of a display for a taskbar or dock, which gpui does not report
/// (it only gives the full display rectangle).
pub const SCREEN_SLACK: f32 = 48.0;

/// The part of `display` a window may use: all of it, less `SCREEN_SLACK` at the bottom when the
/// display is tall enough to keep the minimum height afterwards.
fn usable(display: Rect) -> Rect {
    let h = if display.h - SCREEN_SLACK >= MIN_WINDOW_HEIGHT {
        display.h - SCREEN_SLACK
    } else {
        display.h
    };
    Rect { h, ..display }
}

/// Place `rect` inside `display`: size limited to the display (but never below the minimum window
/// size), origin moved so the whole window lies inside it.
///
/// When the display is smaller than the minimum size the window keeps the minimum and is aligned to
/// the display's origin. The bottom `SCREEN_SLACK` pixels are left free when the display is tall
/// enough to keep the minimum height afterwards.
pub fn fit_to_display(rect: Rect, display: Rect) -> Rect {
    let area = usable(display);
    let w = rect.w.min(area.w).max(MIN_WINDOW_WIDTH);
    let h = rect.h.min(area.h).max(MIN_WINDOW_HEIGHT);
    let place = |pos: f32, len: f32, start: f32, extent: f32| {
        let max = start + extent - len;
        if max <= start {
            start
        } else {
            pos.clamp(start, max)
        }
    };
    Rect {
        x: place(rect.x, w, area.x, area.w),
        y: place(rect.y, h, area.y, area.h),
        w,
        h,
    }
}

/// Validate `stored` bounds against live `displays` for startup restoration.
///
/// Checks that the top grab strip (`GRAB_STRIP`) intersects at least one live display (or trusts
/// `stored` when `displays` is empty, matching `view_window::opening_bounds`). Returns `None` when
/// missing, invalid, or off-screen so the caller falls back to `first_window_size()` centered.
/// Otherwise the rectangle is fitted to the display that hosts it (`fit_to_display`); `maximized`
/// is kept as stored, so the un-maximized rectangle that a later restore shows is fitted too.
pub fn resolve_opening_bounds(
    stored: Option<MainWindowBounds>,
    displays: &[Rect],
) -> Option<OpeningBounds> {
    let b = stored?;
    let rect = sanitize_rect(b.rect)?;
    if displays.is_empty() {
        return Some(OpeningBounds {
            bounds: MainWindowBounds {
                rect,
                maximized: b.maximized,
            },
            display: None,
            stored: rect,
        });
    }
    let index = resolve_opening_display_index(rect, displays)?;
    Some(OpeningBounds {
        bounds: MainWindowBounds {
            rect: fit_to_display(rect, displays[index]),
            maximized: b.maximized,
        },
        display: Some(index),
        stored: rect,
    })
}

/// Bounds for a window cascaded from `source` (an existing window's rectangle), on the display
/// that hosts `source` (else the one hosting the shifted window). The size is capped so that
/// `offset` still shows after fitting (a maximized source would otherwise land exactly on top),
/// then the rectangle is shifted by `offset` on both axes and fitted to the display. With no
/// display information the shifted rectangle is returned as is.
pub fn cascade_bounds(source: Rect, offset: f32, displays: &[Rect]) -> (Rect, Option<usize>) {
    let mut shifted = Rect {
        x: source.x + offset,
        y: source.y + offset,
        w: source.w.max(MIN_WINDOW_WIDTH),
        h: source.h.max(MIN_WINDOW_HEIGHT),
    };
    let index = resolve_opening_display_index(source, displays)
        .or_else(|| resolve_opening_display_index(shifted, displays));
    match index {
        Some(i) => {
            let area = usable(displays[i]);
            shifted.w = shifted.w.min(area.w - offset);
            shifted.h = shifted.h.min(area.h - offset);
            (fit_to_display(shifted, displays[i]), Some(i))
        }
        None => (shifted, None),
    }
}

/// Maximum consecutive async write failures before backing off until the next bounds change.
pub const MAX_WRITE_TRIES: u8 = 3;

/// Outcome of completing an in-flight async bounds write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    /// The write succeeded; pump again if a newer change arrived while writing.
    Succeeded,
    /// The write failed, but a newer local change already superseded it; pump the newer value now.
    Superseded,
    /// The write failed and can be retried after a backoff delay.
    RetryableFailure,
    /// The write failed and hit `MAX_WRITE_TRIES`; back off until the next user bounds change.
    BackedOff,
}

/// Single-writer and monotonic generation guard for `ui.main_window_bounds` so stale async reads
/// or out-of-order writes cannot clobber newer window bounds.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct MainBoundsState {
    pub value: Option<MainWindowBounds>,
    loaded: bool,
    writing: bool,
    dirty: bool,
    written_gen: u64,
    seq: u64,
    failures: u8,
}

impl MainBoundsState {
    /// Seed startup bounds peeked from disk before the store finishes opening.
    pub fn seed_startup_peek(&mut self, peeked: Option<MainWindowBounds>) {
        if !self.loaded && !self.dirty {
            self.value = peeked;
        }
    }

    /// Reconcile a settings snapshot (`read_gen == None` for initial store open, `Some(g)` for a
    /// reload). Ignores stale reads when a local change is unsaved or `g <= written_gen`.
    pub fn on_read(&mut self, stored: Option<MainWindowBounds>, read_gen: Option<u64>) {
        if !self.loaded {
            self.loaded = true;
            if !self.dirty {
                self.value = stored;
            }
            return;
        }
        if self.writing || self.dirty || read_gen.is_some_and(|g| g <= self.written_gen) {
            return;
        }
        self.value = stored;
    }

    /// Record a new valid local bounds observation. Returns `true` if the value changed.
    pub fn record_change(&mut self, bounds: MainWindowBounds) -> bool {
        if self.value == Some(bounds) {
            return false;
        }
        self.value = Some(bounds);
        self.dirty = true;
        self.failures = 0;
        self.seq = self.seq.wrapping_add(1);
        true
    }

    /// Start an async write when the store is loaded, dirty, and no write is already in flight.
    /// Bumps `seq` so every write attempt carries a strictly newer sequence than any prior attempt.
    pub fn start_write(&mut self) -> Option<(MainWindowBounds, u64)> {
        if !self.loaded || self.writing || !self.dirty {
            return None;
        }
        let value = self.value?;
        self.writing = true;
        self.dirty = false;
        self.seq = self.seq.wrapping_add(1);
        Some((value, self.seq))
    }

    /// Complete an in-flight async write.
    pub fn write_done(&mut self, ok: bool, write_seq: u64, read_gen: u64) -> WriteOutcome {
        self.writing = false;
        if ok {
            self.written_gen = self.written_gen.max(read_gen);
            self.failures = 0;
            WriteOutcome::Succeeded
        } else if self.seq != write_seq {
            // A newer local change superseded this failed write; do not penalise or strand it.
            self.dirty = true;
            WriteOutcome::Superseded
        } else {
            self.dirty = true;
            self.failures = self.failures.saturating_add(1);
            if self.failures < MAX_WRITE_TRIES {
                WriteOutcome::RetryableFailure
            } else {
                WriteOutcome::BackedOff
            }
        }
    }

    /// Record an immediate synchronous write (on window close or app quit): begins the write
    /// and returns its monotonic sequence number for transaction ordering.
    pub fn begin_sync_write(&mut self, bounds: MainWindowBounds) -> u64 {
        self.seq = self.seq.wrapping_add(1);
        self.value = Some(bounds);
        self.loaded = true;
        self.dirty = true;
        self.seq
    }

    /// Finish a synchronous write started with [`Self::begin_sync_write`].
    pub fn finish_sync_write(&mut self, sync_seq: u64, ok: bool, read_gen: u64) {
        if ok {
            if self.seq == sync_seq {
                self.dirty = false;
                self.failures = 0;
            }
            self.written_gen = self.written_gen.max(read_gen);
        } else if self.seq == sync_seq {
            self.dirty = true;
        }
    }

    /// Record an immediate synchronous write in one step (convenience for tests).
    #[cfg(test)]
    pub fn record_sync_write(&mut self, bounds: MainWindowBounds, ok: bool, read_gen: u64) -> u64 {
        let seq = self.begin_sync_write(bounds);
        self.finish_sync_write(seq, ok, read_gen);
        seq
    }

    pub fn is_dirty_or_writing(&self) -> bool {
        self.dirty || self.writing
    }

    #[cfg(test)]
    pub fn failures(&self) -> u8 {
        self.failures
    }

    #[cfg(test)]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[cfg(test)]
    pub fn is_writing(&self) -> bool {
        self.writing
    }

    #[cfg(test)]
    pub fn written_gen(&self) -> u64 {
        self.written_gen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    fn gb(x: f32, y: f32, w: f32, h: f32) -> Bounds<gpui::Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    fn opened(stored: Option<MainWindowBounds>, displays: &[Rect]) -> Option<MainWindowBounds> {
        resolve_opening_bounds(stored, displays).map(|o| o.bounds)
    }

    /// True when `inner` lies completely inside `outer`.
    fn inside(inner: Rect, outer: Rect) -> bool {
        inner.x >= outer.x
            && inner.y >= outer.y
            && inner.x + inner.w <= outer.x + outer.w
            && inner.y + inner.h <= outer.y + outer.h
    }

    #[test]
    fn restore_on_smaller_display_is_fitted_inside_it() {
        let display = r(0.0, 0.0, 1920.0, 1080.0);
        let stored = MainWindowBounds::new(r(100.0, 80.0, 2400.0, 1400.0), true);
        let o = resolve_opening_bounds(stored, &[display]).expect("restores");
        assert_eq!(o.display, Some(0));
        assert!(inside(o.bounds.rect, display), "{:?}", o.bounds.rect);
        assert!(o.bounds.rect.w <= 1920.0 && o.bounds.rect.h <= 1080.0);
        assert!(o.bounds.maximized, "maximized is kept as stored");

        // A secondary display: fitted to that display, not the primary.
        let right = r(1920.0, 0.0, 1280.0, 720.0);
        let on_right = MainWindowBounds::new(r(2000.0, 50.0, 1800.0, 1000.0), false);
        let o = resolve_opening_bounds(on_right, &[display, right]).expect("restores");
        assert_eq!(o.display, Some(1));
        assert!(inside(o.bounds.rect, right), "{:?}", o.bounds.rect);
    }

    #[test]
    fn partly_off_the_right_edge_is_moved_inside() {
        let display = r(0.0, 0.0, 1920.0, 1080.0);
        let stored = MainWindowBounds::new(r(1500.0, 100.0, 1000.0, 700.0), false);
        let o = resolve_opening_bounds(stored, &[display]).expect("restores");
        assert_eq!(o.bounds.rect, r(920.0, 100.0, 1000.0, 700.0));
    }

    #[test]
    fn display_smaller_than_minimum_keeps_minimum_at_display_origin() {
        let tiny = r(100.0, 50.0, 500.0, 400.0);
        let stored = MainWindowBounds::new(r(120.0, 60.0, 900.0, 800.0), false);
        let o = resolve_opening_bounds(stored, &[tiny]).expect("restores");
        assert_eq!(
            o.bounds.rect,
            r(100.0, 50.0, MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        );
    }

    #[test]
    fn cascade_near_screen_edge_stays_on_screen() {
        let display = r(0.0, 0.0, 1920.0, 1080.0);
        let source = r(700.0, 350.0, 1200.0, 700.0);
        let (c, idx) = cascade_bounds(source, 28.0, &[display]);
        assert_eq!(idx, Some(0));
        assert!(inside(c, display), "{c:?}");
        assert_eq!((c.w, c.h), (1200.0, 700.0));

        // Away from the edge the cascade is a plain offset.
        let (c, _) = cascade_bounds(r(100.0, 100.0, 1000.0, 600.0), 28.0, &[display]);
        assert_eq!(c, r(128.0, 128.0, 1000.0, 600.0));

        // An oversized source window is fitted as well.
        let (c, _) = cascade_bounds(r(0.0, 0.0, 2400.0, 1400.0), 28.0, &[display]);
        assert!(inside(c, display), "{c:?}");

        // No display information: the shifted rectangle as is.
        let (c, idx) = cascade_bounds(r(100.0, 100.0, 1000.0, 600.0), 28.0, &[]);
        assert_eq!((c, idx), (r(128.0, 128.0, 1000.0, 600.0), None));
    }

    #[test]
    fn cascade_keeps_the_source_display_index_on_a_secondary_display() {
        let primary = r(0.0, 0.0, 1920.0, 1080.0);
        let right = r(1920.0, 0.0, 2560.0, 1440.0);
        let (c, idx) = cascade_bounds(r(2000.0, 100.0, 1200.0, 800.0), 28.0, &[primary, right]);
        assert_eq!(idx, Some(1));
        assert_eq!(c, r(2028.0, 128.0, 1200.0, 800.0));
        // Near the right edge of the secondary display: stays on it.
        let (c, idx) = cascade_bounds(r(3300.0, 100.0, 1100.0, 800.0), 28.0, &[primary, right]);
        assert_eq!(idx, Some(1));
        assert!(inside(c, right), "{c:?}");
    }

    #[test]
    fn cascade_from_a_full_display_window_keeps_the_offset() {
        let display = r(0.0, 0.0, 1920.0, 1080.0);
        let source = r(0.0, 0.0, 1920.0, 1080.0);
        let (c, _) = cascade_bounds(source, 28.0, &[display]);
        assert!(inside(c, display), "{c:?}");
        assert_eq!((c.x, c.y), (28.0, 28.0), "{c:?}");
    }

    #[test]
    fn fitted_restore_saves_the_stored_rect_until_the_window_changes() {
        let display = r(0.0, 0.0, 1920.0, 1080.0);
        let stored = MainWindowBounds::new(r(100.0, 80.0, 2400.0, 1400.0), false);
        let o = resolve_opening_bounds(stored, &[display]).expect("restores");
        let restore = FittedRestore::of(&o);
        assert!(restore.is_some());

        // Still at the fitted rectangle: the big stored size is kept (maximized is the captured one).
        let at_fitted = MainWindowBounds {
            rect: o.bounds.rect,
            maximized: true,
        };
        let (saved, keep) = FittedRestore::to_save(restore, at_fitted);
        assert_eq!(saved.rect, o.stored);
        assert!(saved.maximized && keep);

        // Moved by the person: saved as captured, record dropped.
        let moved = MainWindowBounds::new(r(10.0, 10.0, 800.0, 600.0), false).unwrap();
        assert_eq!(FittedRestore::to_save(restore, moved), (moved, false));

        // Nothing was fitted: no record.
        let fits = MainWindowBounds::new(r(100.0, 80.0, 1200.0, 750.0), false);
        let o = resolve_opening_bounds(fits, &[display]).expect("restores");
        assert_eq!(FittedRestore::of(&o), None);
    }

    #[test]
    fn parse_and_serialize_round_trip_windowed_and_maximized() {
        let windowed = MainWindowBounds::new(r(120.5, 64.0, 1280.0, 800.0), false).unwrap();
        let text = windowed.to_text();
        assert_eq!(text, "120.5,64,1280,800");
        assert_eq!(MainWindowBounds::parse(&text), Some(windowed));

        let maximized = MainWindowBounds::new(r(-1600.0, -40.0, 1100.0, 720.0), true).unwrap();
        let max_text = maximized.to_text();
        assert_eq!(max_text, "-1600,-40,1100,720,maximized");
        assert_eq!(MainWindowBounds::parse(&max_text), Some(maximized));

        // Whitespace and case-insensitivity on state token are accepted cleanly.
        assert_eq!(
            MainWindowBounds::parse(" 10 , 20 , 1000 , 640 , MAXIMIZED "),
            MainWindowBounds::new(r(10.0, 20.0, 1000.0, 640.0), true)
        );

        assert_eq!(
            windowed.to_gpui(),
            WindowBounds::Windowed(gb(120.5, 64.0, 1280.0, 800.0))
        );
        assert_eq!(
            maximized.to_gpui(),
            WindowBounds::Maximized(gb(-1600.0, -40.0, 1100.0, 720.0))
        );
    }

    #[test]
    fn invalid_garbage_nan_negative_and_zero_inputs_are_rejected() {
        for bad in [
            "",
            "   ",
            "garbage",
            "10,20,1000",
            "10,20,1000,640,fullscreen",
            "10,20,1000,640,windowed,extra",
            "10,20,1000,640,maximized,extra",
            "a,20,1000,640",
            "NaN,20,1000,640",
            "10,NaN,1000,640",
            "10,20,NaN,640",
            "10,20,1000,NaN",
            "inf,20,1000,640",
            "10,-inf,1000,640",
            "10,20,inf,640",
            "10,20,0,640",
            "10,20,1000,0",
            "10,20,-800,640",
            "10,20,1000,-640",
        ] {
            assert_eq!(MainWindowBounds::parse(bad), None, "input={bad:?}");
        }

        assert_eq!(sanitize_rect(r(f32::NAN, 0.0, 1000.0, 640.0)), None);
        assert_eq!(sanitize_rect(r(0.0, f32::INFINITY, 1000.0, 640.0)), None);
        assert_eq!(sanitize_rect(r(0.0, 0.0, 0.0, 640.0)), None);
        assert_eq!(sanitize_rect(r(0.0, 0.0, 1000.0, -1.0)), None);
    }

    #[test]
    fn sizes_are_clamped_to_min_and_max_bounds() {
        let too_small = MainWindowBounds::parse("50,60,200,150").unwrap();
        assert_eq!(
            too_small.rect,
            r(50.0, 60.0, MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        );

        let too_large = MainWindowBounds::parse("0,0,500000,250000,maximized").unwrap();
        assert_eq!(too_large.rect, r(0.0, 0.0, MAX_SIDE, MAX_SIDE));
        assert!(too_large.maximized);

        let exact_min = MainWindowBounds::parse("0,0,640,480").unwrap();
        assert_eq!(exact_min.rect, r(0.0, 0.0, 640.0, 480.0));
    }

    #[test]
    fn off_screen_and_disconnected_monitors_fall_back_and_live_monitors_restore() {
        let primary = r(0.0, 0.0, 1920.0, 1080.0);
        let secondary_right = r(1920.0, 0.0, 2560.0, 1440.0);
        let secondary_left = r(-1920.0, -120.0, 1920.0, 1080.0);

        // On primary display.
        let on_primary = MainWindowBounds::new(r(100.0, 80.0, 1200.0, 750.0), false);
        assert_eq!(opened(on_primary, &[primary]), on_primary);

        // Maximized window on secondary monitor (right) restores when connected.
        let on_right = MainWindowBounds::new(r(2000.0, 50.0, 1200.0, 800.0), true);
        assert_eq!(opened(on_right, &[primary, secondary_right]), on_right);

        // Secondary monitor disconnected: falls back to None (caller centers default).
        assert_eq!(opened(on_right, &[primary]), None);

        // Secondary monitor to the left (negative coordinates) restores when connected, falls back
        // when disconnected.
        let on_left = MainWindowBounds::new(r(-1500.0, -50.0, 1000.0, 640.0), false);
        assert_eq!(opened(on_left, &[primary, secondary_left]), on_left);
        assert_eq!(opened(on_left, &[primary]), None);

        // Window whose bottom is on-screen but whose top grab strip is completely above the screen
        // is rejected so the user never gets an un-grabbable titlebar.
        let title_above = MainWindowBounds::new(r(200.0, -40.0, 1000.0, 640.0), false);
        assert_eq!(opened(title_above, &[primary]), None);

        // Partially off the top by 10 px still leaves 22 px of grab strip on screen -> allowed,
        // and moved down so the whole window is on the display.
        let title_partial = MainWindowBounds::new(r(200.0, -10.0, 1000.0, 640.0), false);
        assert_eq!(
            opened(title_partial, &[primary]),
            MainWindowBounds::new(r(200.0, 0.0, 1000.0, 640.0), false)
        );

        // Completely below the display -> rejected.
        let below = MainWindowBounds::new(r(200.0, 1080.0, 1000.0, 640.0), false);
        assert_eq!(opened(below, &[primary]), None);

        // No display info available -> matches view_window::opening_bounds and trusts stored.
        assert_eq!(opened(on_right, &[]), on_right);
        assert_eq!(opened(None, &[primary]), None);
    }

    #[test]
    fn from_window_state_ignores_fullscreen_minimized_zero_and_non_finite() {
        let valid_drawn = r(100.0, 100.0, 1200.0, 800.0);

        // Windowed and Maximized are captured, preserving normal restore rect.
        assert_eq!(
            from_window_state(
                WindowBounds::Windowed(gb(92.0, 70.0, 1200.0, 800.0)),
                valid_drawn,
                false,
                false,
            ),
            MainWindowBounds::new(r(92.0, 70.0, 1200.0, 800.0), false)
        );
        assert_eq!(
            from_window_state(
                WindowBounds::Maximized(gb(92.0, 70.0, 1200.0, 800.0)),
                r(0.0, 0.0, 1920.0, 1040.0),
                false,
                false,
            ),
            MainWindowBounds::new(r(92.0, 70.0, 1200.0, 800.0), true)
        );

        // Fullscreen is never persisted, whether reported via WindowBounds::Fullscreen or
        // window.is_fullscreen() (X11 reports WindowBounds::Windowed while fullscreen).
        assert_eq!(
            from_window_state(
                WindowBounds::Fullscreen(gb(92.0, 70.0, 1200.0, 800.0)),
                r(0.0, 0.0, 1920.0, 1080.0),
                false,
                false,
            ),
            None
        );
        assert_eq!(
            from_window_state(
                WindowBounds::Windowed(gb(0.0, 0.0, 1920.0, 1080.0)),
                r(0.0, 0.0, 1920.0, 1080.0),
                false,
                true,
            ),
            None
        );

        // Minimized flag or Windows -32000 sentinel is never persisted.
        assert_eq!(
            from_window_state(
                WindowBounds::Windowed(gb(92.0, 70.0, 1200.0, 800.0)),
                valid_drawn,
                true,
                false,
            ),
            None
        );
        assert_eq!(
            from_window_state(
                WindowBounds::Windowed(gb(92.0, 70.0, 1200.0, 800.0)),
                r(-32000.0, -32000.0, 160.0, 28.0),
                false,
                false,
            ),
            None
        );
        assert_eq!(
            from_window_state(
                WindowBounds::Windowed(gb(-32000.0, -32000.0, 1200.0, 800.0)),
                valid_drawn,
                false,
                false,
            ),
            None
        );

        // Zero-sized or non-finite rects are ignored.
        assert_eq!(
            from_window_state(
                WindowBounds::Windowed(gb(100.0, 100.0, 0.0, 640.0)),
                valid_drawn,
                false,
                false,
            ),
            None
        );
        assert_eq!(
            from_window_state(
                WindowBounds::Windowed(gb(100.0, 100.0, 1000.0, 640.0)),
                r(100.0, 100.0, 0.0, 0.0),
                false,
                false,
            ),
            None
        );
        assert_eq!(
            from_window_state(
                WindowBounds::Windowed(gb(f32::NAN, 100.0, 1000.0, 640.0)),
                valid_drawn,
                false,
                false,
            ),
            None
        );
    }

    #[test]
    fn resolve_opening_display_index_selects_secondary_monitors_for_windows_restore() {
        let primary = r(0.0, 0.0, 1920.0, 1080.0);
        let right = r(1920.0, 0.0, 2560.0, 1440.0);
        let left = r(-1920.0, -120.0, 1920.0, 1080.0);
        let all = [primary, right, left];

        assert_eq!(
            resolve_opening_display_index(r(100.0, 80.0, 1200.0, 750.0), &all),
            Some(0)
        );
        assert_eq!(
            resolve_opening_display_index(r(2000.0, 50.0, 1200.0, 800.0), &all),
            Some(1)
        );
        assert_eq!(
            resolve_opening_display_index(r(-1500.0, -50.0, 1000.0, 640.0), &all),
            Some(2)
        );
        // Disconnected secondary -> None.
        assert_eq!(
            resolve_opening_display_index(r(2000.0, 50.0, 1200.0, 800.0), &[primary]),
            None
        );
        assert_eq!(
            resolve_opening_display_index(r(100.0, 80.0, 1200.0, 750.0), &[]),
            None
        );
    }

    #[test]
    fn prune_fallback_bounds_never_reverts_saved_close_or_quitting_or_inactive_window() {
        let a = MainWindowBounds::new(r(10.0, 20.0, 1000.0, 640.0), false).unwrap();
        let b = MainWindowBounds::new(r(50.0, 60.0, 1200.0, 750.0), false).unwrap();

        // Already saved on close: never revert to older cached bounds.
        assert_eq!(
            prune_fallback_bounds(false, true, true, 1, Some(a), Some(b)),
            None
        );
        // App quitting: save_all_main_bounds_now already persisted active window B.
        assert_eq!(
            prune_fallback_bounds(true, false, false, 1, Some(a), Some(b)),
            None
        );
        // Inactive background window closed externally while another window stays open.
        assert_eq!(
            prune_fallback_bounds(false, false, false, 1, Some(a), Some(b)),
            None
        );
        // Active window closed externally without running save_window_main_bounds_now: fallback applies.
        assert_eq!(
            prune_fallback_bounds(false, false, true, 1, Some(a), Some(b)),
            Some(a)
        );
        // Last remaining window closed externally: fallback applies even if not marked active.
        assert_eq!(
            prune_fallback_bounds(false, false, false, 0, Some(a), Some(b)),
            Some(a)
        );
        // Already equal to saved bounds: no redundant write.
        assert_eq!(
            prune_fallback_bounds(false, false, true, 0, Some(b), Some(b)),
            None
        );
    }

    #[test]
    fn commit_if_newer_does_not_advance_on_failed_write_so_retry_succeeds() {
        let commit_seq = std::sync::Mutex::new(0u64);
        let err: Result<bool, &str> = commit_if_newer(&commit_seq, 5, || Err("sqlite busy"));
        assert_eq!(err, Err("sqlite busy"));
        assert_eq!(*commit_seq.lock().unwrap(), 0);

        // Retry with the same sequence succeeds because commit_seq was not poisoned.
        let ok: Result<bool, &str> = commit_if_newer(&commit_seq, 5, || Ok(()));
        assert_eq!(ok, Ok(true));
        assert_eq!(*commit_seq.lock().unwrap(), 5);

        // Stale sequence is skipped.
        let stale: Result<bool, &str> = commit_if_newer(&commit_seq, 4, || Ok(()));
        assert_eq!(stale, Ok(false));
    }

    #[test]
    fn superseded_failure_does_not_strand_newer_bounds_and_new_change_resets_failures() {
        let a = MainWindowBounds::new(r(10.0, 20.0, 1000.0, 640.0), false).unwrap();
        let b = MainWindowBounds::new(r(50.0, 60.0, 1200.0, 750.0), false).unwrap();
        let c = MainWindowBounds::new(r(80.0, 90.0, 1400.0, 900.0), true).unwrap();

        let mut st = MainBoundsState::default();
        st.on_read(None, None);
        assert!(st.record_change(a));

        // Fail twice to reach MAX_WRITE_TRIES - 1.
        let (_, s1) = st.start_write().unwrap();
        assert_eq!(st.write_done(false, s1, 1), WriteOutcome::RetryableFailure);
        let (_, s2) = st.start_write().unwrap();
        assert_eq!(st.write_done(false, s2, 1), WriteOutcome::RetryableFailure);
        assert_eq!(st.failures(), 2);

        // Start 3rd attempt, then user moves to B before it fails.
        let (_, s3) = st.start_write().unwrap();
        assert!(st.record_change(b));
        assert_eq!(st.failures(), 0);
        assert_eq!(st.write_done(false, s3, 1), WriteOutcome::Superseded);
        assert_eq!(st.failures(), 0);
        assert!(st.is_dirty());
        let (next, s4) = st.start_write().expect("must immediately pump newer B");
        assert_eq!(next, b);
        assert!(s4 > s3);
        assert_eq!(st.write_done(true, s4, 2), WriteOutcome::Succeeded);

        // Hit BackedOff on B->C, then a fresh move resets failures to 0.
        assert!(st.record_change(c));
        for expected in [
            WriteOutcome::RetryableFailure,
            WriteOutcome::RetryableFailure,
            WriteOutcome::BackedOff,
        ] {
            let (_, seq) = st.start_write().unwrap();
            assert_eq!(st.write_done(false, seq, 2), expected);
        }
        assert_eq!(st.failures(), MAX_WRITE_TRIES);
        assert!(st.record_change(a));
        assert_eq!(st.failures(), 0);
    }

    #[test]
    fn main_bounds_state_prevents_stale_reads_and_serializes_writes() {
        let a = MainWindowBounds::new(r(10.0, 20.0, 1000.0, 640.0), false).unwrap();
        let b = MainWindowBounds::new(r(50.0, 60.0, 1200.0, 750.0), false).unwrap();
        let c = MainWindowBounds::new(r(80.0, 90.0, 1400.0, 900.0), true).unwrap();

        let mut st = MainBoundsState::default();
        st.seed_startup_peek(Some(a));
        assert_eq!(st.value, Some(a));

        // Initial store snapshot lands: accepted when not dirty.
        st.on_read(Some(a), None);
        assert_eq!(st.value, Some(a));
        assert_eq!(st.start_write(), None);

        // Identical change is a no-op.
        assert!(!st.record_change(a));
        assert!(!st.is_dirty());

        // Move to `b`: starts a single in-flight write.
        assert!(st.record_change(b));
        let (to_write, seq1) = st.start_write().expect("write b");
        assert_eq!(to_write, b);
        assert!(st.is_writing());

        // While write #1 is in flight, user moves again to `c`: second write waits.
        assert!(st.record_change(c));
        assert_eq!(st.start_write(), None);

        // Stale read arriving while write is in flight cannot clobber `c`.
        st.on_read(Some(a), Some(10));
        assert_eq!(st.value, Some(c));

        // First write lands at gen 5: stale read <= 5 is ignored, and write #2 starts for `c`.
        st.write_done(true, seq1, 5);
        assert!(!st.is_writing());
        st.on_read(Some(a), Some(5));
        assert_eq!(st.value, Some(c));
        let (to_write2, seq2) = st.start_write().expect("write c");
        assert_eq!(to_write2, c);
        st.write_done(true, seq2, 6);
        assert_eq!(st.written_gen(), 6);

        // Failed write marks dirty again and preserves value.
        assert!(st.record_change(b));
        let (_, seq3) = st.start_write().unwrap();
        st.write_done(false, seq3, 6);
        assert!(st.is_dirty());
        assert_eq!(st.failures(), 1);
        assert_eq!(st.value, Some(b));

        // Synchronous save on close/quit clears dirty and advances written_gen.
        let sync_seq = st.record_sync_write(c, true, 9);
        assert!(sync_seq > seq3);
        assert!(!st.is_dirty());
        assert_eq!(st.value, Some(c));
        assert_eq!(st.written_gen(), 9);
        st.on_read(Some(a), Some(9));
        assert_eq!(st.value, Some(c));
    }

    #[test]
    fn early_change_before_store_open_is_not_clobbered_by_initial_snapshot() {
        let disk = MainWindowBounds::new(r(10.0, 20.0, 1000.0, 640.0), false).unwrap();
        let user_moved = MainWindowBounds::new(r(300.0, 200.0, 1280.0, 800.0), false).unwrap();

        let mut st = MainBoundsState::default();
        st.seed_startup_peek(Some(disk));
        assert!(st.record_change(user_moved));
        assert_eq!(st.start_write(), None, "store not loaded yet");

        st.on_read(Some(disk), None);
        assert_eq!(st.value, Some(user_moved));
        assert!(st.is_dirty());
        let (w, _) = st.start_write().expect("flushes user's move once loaded");
        assert_eq!(w, user_moved);
    }
}
