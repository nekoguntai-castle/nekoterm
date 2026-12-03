//! Size of the Settings dialog. The dialog sits in the main window, centred; by default it takes
//! most of the window (wider in a wide window, 780 px at the 1000 px window the end-to-end scripts
//! use), and the person can drag its corner or its right and bottom edges to make it larger or
//! smaller. A dragged size is kept in `ui.settings_width` / `ui.settings_height` and used the next
//! time Settings opens; it is always fitted to the window it is drawn in, so a size chosen in a
//! large window never runs off a small one. Double-clicking the corner forgets it.

use nekoterm_store::settings::AppSettings;

/// Stored width of a dragged dialog (logical pixels).
pub const WIDTH_KEY: &str = "ui.settings_width";
/// Stored height of a dragged dialog (logical pixels).
pub const HEIGHT_KEY: &str = "ui.settings_height";

/// Default width at a narrow window (and the width before this change).
pub const DEFAULT_MIN_WIDTH: f32 = 780.0;
/// Default width is this share of the window width...
const DEFAULT_WIDTH_SHARE: f32 = 0.78;
/// ...up to this.
pub const DEFAULT_MAX_WIDTH: f32 = 1120.0;
/// Smallest the person can drag it to (less when the window itself is smaller).
pub const MIN_WIDTH: f32 = 600.0;
pub const MIN_HEIGHT: f32 = 420.0;
/// Space kept between the dialog and the sides of the window.
pub const SIDE_MARGIN: f32 = 16.0;
/// Height of everything in the dialog that is not the page area: title, search row, footer,
/// padding. `pane_height` is the dialog height minus this.
pub const CHROME_HEIGHT: f32 = 188.8;
/// The page area never gets shorter than this (a tiny window: the dialog itself shrinks).
const MIN_PANE_HEIGHT: f32 = 120.0;

/// Tallest the dialog may be in a window `vh` tall (same rule as every other dialog).
fn max_height(vh: f32) -> f32 {
    crate::ui::modal::max_height_for(vh)
}

/// Widest the dialog may be. Falls back like `max_height` when the window has not been laid out.
fn max_width(vw: f32) -> f32 {
    if vw < 100.0 {
        return DEFAULT_MIN_WIDTH;
    }
    (vw - 2.0 * SIDE_MARGIN).max(0.0)
}

/// The size Settings opens at when the person has not dragged it: as tall as a dialog may be, and
/// 78% of the window width, at least 780 and at most 1120 pixels, fitted to the window.
pub fn default_size(vw: f32, vh: f32) -> (f32, f32) {
    let w = (vw * DEFAULT_WIDTH_SHARE).clamp(DEFAULT_MIN_WIDTH, DEFAULT_MAX_WIDTH);
    fit((w, max_height(vh)), vw, vh)
}

/// `size` made to fit a `vw` x `vh` window: never wider or taller than the window allows, and not
/// smaller than the minimum unless the window is.
pub fn fit(size: (f32, f32), vw: f32, vh: f32) -> (f32, f32) {
    let (mw, mh) = (max_width(vw), max_height(vh));
    let w = if size.0.is_finite() { size.0 } else { mw };
    let h = if size.1.is_finite() { size.1 } else { mh };
    (
        w.max(MIN_WIDTH.min(mw)).min(mw),
        h.max(MIN_HEIGHT.min(mh)).min(mh),
    )
}

/// The width and height the person dragged the dialog to, each if set (finite and positive). An
/// edge grip sets one of them; the other keeps following the window.
pub fn chosen(s: &AppSettings) -> (Option<f32>, Option<f32>) {
    let get = |k: &str| {
        s.extra
            .get(k)
            .and_then(|v| v.as_f64())
            .map(|v| v as f32)
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    (get(WIDTH_KEY), get(HEIGHT_KEY))
}

/// The size to draw: per axis the dragged value or the default, fitted to the window.
pub fn effective(chosen: (Option<f32>, Option<f32>), vw: f32, vh: f32) -> (f32, f32) {
    let d = default_size(vw, vh);
    fit((chosen.0.unwrap_or(d.0), chosen.1.unwrap_or(d.1)), vw, vh)
}

/// Height of the page area (section list and page) in a dialog `dialog_h` tall.
pub fn pane_height(dialog_h: f32) -> f32 {
    (dialog_h - CHROME_HEIGHT).max(MIN_PANE_HEIGHT)
}

/// Which edges a grip moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grip {
    Right,
    Bottom,
    Corner,
}

impl Grip {
    fn moves_width(self) -> bool {
        matches!(self, Grip::Right | Grip::Corner)
    }
    fn moves_height(self) -> bool {
        matches!(self, Grip::Bottom | Grip::Corner)
    }
}

/// A drag in progress: where the pointer went down and the dialog's size then.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drag {
    pub grip: Grip,
    pub start: (f32, f32),
    pub size: (f32, f32),
}

impl Drag {
    /// The size for the pointer at `pos`. The dialog stays centred, so it grows on both sides:
    /// twice the pointer's movement keeps the grabbed edge under the pointer. Fitted to the window.
    pub fn size_at(&self, pos: (f32, f32), vw: f32, vh: f32) -> (f32, f32) {
        let mut s = self.size;
        if self.grip.moves_width() {
            s.0 += 2.0 * (pos.0 - self.start.0);
        }
        if self.grip.moves_height() {
            s.1 += 2.0 * (pos.1 - self.start.1);
        }
        fit(s, vw, vh)
    }
}

/// Store the axes `grip` moves as the person's choice (rounded to whole pixels).
pub fn store(s: &mut AppSettings, grip: Grip, size: (f32, f32)) {
    if grip.moves_width() {
        s.extra
            .insert(WIDTH_KEY.into(), serde_json::json!(size.0.round() as f64));
    }
    if grip.moves_height() {
        s.extra
            .insert(HEIGHT_KEY.into(), serde_json::json!(size.1.round() as f64));
    }
}

/// Forget the person's choice: Settings opens at the default size again.
pub fn forget(s: &mut AppSettings) {
    s.extra.remove(WIDTH_KEY);
    s.extra.remove(HEIGHT_KEY);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01
    }

    #[test]
    fn the_default_keeps_780_at_the_scripted_window_and_grows_in_a_larger_one() {
        // The end-to-end scripts click positions in a 1000 x 640 window: unchanged there.
        assert!(close(default_size(1000.0, 640.0), (780.0, 588.8)));
        // A larger window gives a larger dialog, up to the cap.
        let (w, h) = default_size(1300.0, 820.0);
        assert!(w > 1000.0 && h > 750.0, "{w} x {h}");
        assert_eq!(default_size(2560.0, 1400.0).0, DEFAULT_MAX_WIDTH);
        // The page area of the scripted window is the 400 px it always was.
        assert!((pane_height(default_size(1000.0, 640.0).1) - 400.0).abs() < 0.01);
    }

    #[test]
    fn a_size_never_runs_off_the_window_and_never_goes_below_the_minimum() {
        assert!(close(fit((5000.0, 5000.0), 1000.0, 640.0), (968.0, 588.8)));
        assert!(close(
            fit((10.0, 10.0), 1000.0, 640.0),
            (MIN_WIDTH, MIN_HEIGHT)
        ));
        // A window smaller than the minimum: the dialog takes what there is.
        let (w, h) = fit((900.0, 900.0), 500.0, 400.0);
        assert!(w <= 500.0 - 2.0 * SIDE_MARGIN + 0.01 && h <= 400.0 * 0.92 + 0.01);
        // The smallest window the app allows still fits the default.
        let (w, h) = default_size(640.0, 480.0);
        assert!(w <= 640.0 && h <= 480.0);
        // Not-a-number from a broken store value does not reach the layout.
        let (w, h) = fit((f32::NAN, f32::INFINITY), 1000.0, 640.0);
        assert!(w.is_finite() && h.is_finite());
    }

    #[test]
    fn a_dragged_size_is_kept_forgotten_and_ignored_when_broken() {
        let mut s = AppSettings::default();
        assert_eq!(chosen(&s), (None, None));
        store(&mut s, Grip::Corner, (901.4, 700.6));
        assert_eq!(chosen(&s), (Some(901.0), Some(701.0)));
        // Used next time, fitted to the window it opens in.
        assert!(close(effective(chosen(&s), 1600.0, 1000.0), (901.0, 701.0)));
        assert!(close(effective(chosen(&s), 1000.0, 640.0), (901.0, 588.8)));
        forget(&mut s);
        assert_eq!(chosen(&s), (None, None));
        // An edge grip keeps only its axis; the other one keeps following the window.
        store(&mut s, Grip::Right, (900.0, 500.0));
        assert_eq!(chosen(&s), (Some(900.0), None));
        assert!(close(effective(chosen(&s), 1600.0, 1000.0), (900.0, 920.0)));
        forget(&mut s);
        store(&mut s, Grip::Bottom, (900.0, 500.0));
        assert_eq!(chosen(&s), (None, Some(500.0)));
        // A string or a negative number counts as no choice.
        s.extra.insert(WIDTH_KEY.into(), serde_json::json!("wide"));
        s.extra.insert(HEIGHT_KEY.into(), serde_json::json!(-5));
        assert_eq!(chosen(&s), (None, None));
        // A window not laid out yet (zero size) still gets a usable dialog.
        let (w, h) = effective((None, None), 0.0, 0.0);
        assert!(w >= DEFAULT_MIN_WIDTH && h > 0.0, "{w} x {h}");
    }

    #[test]
    fn dragging_moves_the_grabbed_edges_only_and_keeps_them_under_the_pointer() {
        let d = |grip| Drag {
            grip,
            start: (900.0, 700.0),
            size: (800.0, 600.0),
        };
        // 50 px right and 30 px down: the centred dialog grows 100 and 60.
        assert!(close(
            d(Grip::Corner).size_at((950.0, 730.0), 1600.0, 1000.0),
            (900.0, 660.0)
        ));
        assert!(close(
            d(Grip::Right).size_at((950.0, 730.0), 1600.0, 1000.0),
            (900.0, 600.0)
        ));
        assert!(close(
            d(Grip::Bottom).size_at((950.0, 730.0), 1600.0, 1000.0),
            (800.0, 660.0)
        ));
        // Dragging inwards stops at the minimum, outwards at the window.
        assert!(close(
            d(Grip::Corner).size_at((0.0, 0.0), 1600.0, 1000.0),
            (MIN_WIDTH, MIN_HEIGHT)
        ));
        assert!(close(
            d(Grip::Corner).size_at((5000.0, 5000.0), 1600.0, 1000.0),
            (1568.0, 920.0)
        ));
    }
}

// ============================================================================ grips

use super::SettingsDialog;
use crate::ui::palette::{Palette, hsla};
use gpui::{
    AnyElement, App, AppContext, Context, CursorStyle, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled, Window,
    div, px,
};

/// Payload of a resize drag (gpui needs one to report pointer moves outside the grip).
#[derive(Clone, Copy)]
struct ResizeDrag;

struct Ghost;
impl Render for Ghost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Thickness of the edge grips; they straddle the dialog's border.
const EDGE: f32 = 6.0;
/// Side of the corner grip.
const CORNER: f32 = 16.0;

impl SettingsDialog {
    /// The right edge, bottom edge and bottom-right corner grips, placed over the dialog frame
    /// (which must be `relative`). `size` is the size the dialog is drawn at.
    pub(super) fn resize_grips(
        &mut self,
        size: (f32, f32),
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let grip = |id: &'static str, g: Grip, cx: &mut Context<Self>| {
            div()
                .id(id)
                .debug_selector(move || id.to_string())
                .absolute()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _w, cx| {
                        cx.stop_propagation();
                        if ev.click_count >= 2 && g == Grip::Corner {
                            this.resize = None;
                            this.resize_to = None;
                            this.queue("settings-size", forget, cx);
                            this.flush(cx);
                            return;
                        }
                        let pos = (f32::from(ev.position.x), f32::from(ev.position.y));
                        this.resize = Some(Drag {
                            grip: g,
                            start: pos,
                            size,
                        });
                    }),
                )
                .on_drag(ResizeDrag, |_, _, _, cx| cx.new(|_| Ghost))
                .on_drag_move::<ResizeDrag>(cx.listener(
                    move |this, ev: &gpui::DragMoveEvent<ResizeDrag>, w, cx| {
                        let Some(d) = this.resize.filter(|d| d.grip == g) else {
                            return;
                        };
                        let vp = w.viewport_size();
                        let pos = (
                            f32::from(ev.event.position.x),
                            f32::from(ev.event.position.y),
                        );
                        let s = d.size_at(pos, f32::from(vp.width), f32::from(vp.height));
                        if this.resize_to != Some(s) {
                            this.resize_to = Some(s);
                            cx.notify();
                        }
                    },
                ))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.end_resize(cx)),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.end_resize(cx)),
                )
        };
        let right = grip("settings-grip-right", Grip::Right, cx)
            .top(px(0.0))
            .bottom(px(CORNER))
            .right(px(-EDGE / 2.0))
            .w(px(EDGE))
            .cursor(CursorStyle::ResizeLeftRight);
        let bottom = grip("settings-grip-bottom", Grip::Bottom, cx)
            .left(px(0.0))
            .right(px(CORNER))
            .bottom(px(-EDGE / 2.0))
            .h(px(EDGE))
            .cursor(CursorStyle::ResizeUpDown);
        // The corner shows a small bracket so the dialog reads as resizable.
        let mark = div()
            .absolute()
            .right(px(4.0))
            .bottom(px(4.0))
            .size(px(7.0))
            .border_r_2()
            .border_b_2()
            .border_color(hsla(p.text_dim));
        let corner = grip("settings-grip-corner", Grip::Corner, cx)
            .right(px(0.0))
            .bottom(px(0.0))
            .size(px(CORNER))
            .cursor(CursorStyle::ResizeUpLeftDownRight)
            .child(mark);
        vec![
            right.into_any_element(),
            bottom.into_any_element(),
            corner.into_any_element(),
        ]
    }

    /// The button was released: keep the size the dialog was dragged to.
    fn end_resize(&mut self, cx: &mut Context<Self>) {
        let drag = self.resize.take();
        let (Some(d), Some(s)) = (drag, self.resize_to.take()) else {
            return;
        };
        // A drag that ended where it started changes nothing: the size keeps following the window.
        if s == d.size {
            return;
        }
        self.queue("settings-size", move |st| store(st, d.grip, s), cx);
        self.flush(cx);
    }

    /// A resize whose button release never arrived (focus lost mid-drag): drop the unsaved size, so
    /// the dialog goes back to the kept or default size and follows the window again.
    pub(super) fn drop_stale_resize(&mut self, cx: &App) {
        if self.resize_to.is_some() && !cx.has_active_drag() {
            self.resize = None;
            self.resize_to = None;
        }
    }
}
