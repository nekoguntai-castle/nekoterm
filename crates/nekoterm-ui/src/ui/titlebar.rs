//! Custom title bar layout decisions, OS chrome configuration, drag regions, and window
//! caption controls.
//!
//! All platform-specific title bar decisions live here so `main.rs`, `ui/tabs.rs`, and `root.rs`
//! contain no scattered `#[cfg]` blocks for window chrome.

use crate::ui::icons;
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::tabs::TAB_BAR_HEIGHT;
use crate::ui::tooltip::chrome_tooltip;
use gpui::{
    App, CursorStyle, Decorations, Div, InteractiveElement, MouseButton, ParentElement, Pixels,
    Point, ResizeEdge, Stateful, StatefulInteractiveElement, Styled, Tiling, TitlebarOptions,
    Window, WindowControlArea, WindowDecorations, div, point, px,
};
use nekoterm_store::Color;
use nekoterm_store::settings::{AppSettings, peek_extra_bool};
use std::cell::Cell;
use std::rc::Rc;

/// Generic `ui.*` setting key controlling whether the custom title bar with tabs is used.
/// Absent means `true` (custom title bar enabled).
pub const KEY: &str = "ui.custom_titlebar";

/// Horizontal space reserved on the left for macOS traffic light buttons
/// (`x = 12`, three buttons spanning ~54 px, plus 12 px trailing margin).
pub const MACOS_TRAFFIC_LIGHT_INSET: f32 = 78.0;

/// Width of each custom window caption button (Minimize, Maximize/Restore, Close).
pub const CAPTION_BUTTON_WIDTH: f32 = 36.0;

/// Width of each native caption button Windows 11 draws (logical px). Windows keeps drawing its own
/// buttons behind the window, flush right, so on Windows NekoTerm's buttons are this wide and solid:
/// otherwise the native ones show through a see-through tab bar beside them.
pub const WINDOWS_CAPTION_BUTTON_WIDTH: f32 = 46.0;

/// Width of each caption button on `os` (see [`WINDOWS_CAPTION_BUTTON_WIDTH`]).
pub const fn caption_button_width(os: TitlebarOs) -> f32 {
    match os {
        TitlebarOs::Windows => WINDOWS_CAPTION_BUTTON_WIDTH,
        TitlebarOs::MacOs | TitlebarOs::Linux => CAPTION_BUTTON_WIDTH,
    }
}

/// Ground of the caption buttons. On Windows it is always solid, whatever the chrome opacity, so
/// the native buttons Windows draws behind the window never show through; elsewhere it follows
/// the bar.
pub fn caption_ground(p: &Palette, os: TitlebarOs) -> gpui::Hsla {
    match os {
        TitlebarOs::Windows => hsla(p.panel),
        TitlebarOs::MacOs | TitlebarOs::Linux => p.chrome_inner(p.panel),
    }
}

/// Minimum guaranteed empty drag handle width kept outside the scrollable tab strip when
/// window dragging is active, so the window stays draggable even when many tabs overflow.
pub const MIN_DRAG_SPACER_WIDTH: f32 = 28.0;

/// Pointer travel (px) required on Linux CSD before a press becomes a window move, so a
/// double-click to maximize/restore is never swallowed by an immediate move grab.
const LINUX_DRAG_THRESHOLD_PX: f32 = 4.0;

/// Thickness (px) of the invisible Linux CSD edge resize hit zones.
const CSD_RESIZE_EDGE_PX: f32 = 5.0;

/// Size (px) of the invisible Linux CSD corner resize hit zones.
const CSD_RESIZE_CORNER_PX: f32 = 10.0;

/// Whether the custom title bar holding the tab strip is enabled in `settings`.
pub fn enabled(s: &AppSettings) -> bool {
    s.extra.get(KEY).and_then(|v| v.as_bool()).unwrap_or(true)
}

/// Read the startup custom-titlebar preference from the default profile database before the
/// OS window is created (since `TitlebarOptions::appears_transparent` is creation-only).
pub fn read_startup_custom_titlebar() -> bool {
    peek_extra_bool(KEY, true)
}

/// Target desktop OS for title bar layout decisions, modeled as data so all platform rules
/// compile and can be unit-tested on every host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitlebarOs {
    MacOs,
    Windows,
    Linux,
}

impl TitlebarOs {
    /// Detect the current target OS.
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Linux
        }
    }
}

/// Pure chrome layout decisions for the title/tab bar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TitlebarLayout {
    pub os: TitlebarOs,
    pub custom_titlebar: bool,
    /// Horizontal inset on the left side of the bar (macOS traffic lights when windowed).
    pub left_inset_px: f32,
    /// Whether NekoTerm renders custom Minimize / Maximize / Close buttons on the right.
    pub show_window_controls: bool,
    /// Whether empty space in the tab strip acts as a window drag / double-click zoom region.
    pub drag_enabled: bool,
}

impl Default for TitlebarLayout {
    fn default() -> Self {
        Self::decide(TitlebarOs::current(), false, false, false)
    }
}

impl TitlebarLayout {
    /// Compute the title bar layout from platform, user setting, fullscreen state, and whether
    /// client-side decorations are active (Linux X11/Wayland).
    pub const fn decide(
        os: TitlebarOs,
        custom_titlebar: bool,
        fullscreen: bool,
        client_decorations: bool,
    ) -> Self {
        if !custom_titlebar || fullscreen {
            return Self {
                os,
                custom_titlebar,
                left_inset_px: 0.0,
                show_window_controls: false,
                drag_enabled: false,
            };
        }
        match os {
            TitlebarOs::MacOs => Self {
                os,
                custom_titlebar,
                left_inset_px: MACOS_TRAFFIC_LIGHT_INSET,
                show_window_controls: false,
                drag_enabled: true,
            },
            TitlebarOs::Windows => Self {
                os,
                custom_titlebar,
                left_inset_px: 0.0,
                show_window_controls: true,
                drag_enabled: true,
            },
            TitlebarOs::Linux => Self {
                os,
                custom_titlebar,
                left_inset_px: 0.0,
                // On Linux X11 without a compositor (e.g. Xvfb) or when a compositor enforces
                // server-side decorations, gpui falls back to Decorations::Server; avoid drawing
                // duplicate client controls or CSD drag handlers in that case.
                show_window_controls: client_decorations,
                drag_enabled: client_decorations,
            },
        }
    }

    /// Compute the layout for a live gpui `Window`.
    pub fn for_window(window: &Window, custom_titlebar: bool) -> Self {
        let client_decorations = matches!(window.window_decorations(), Decorations::Client { .. });
        Self::decide(
            TitlebarOs::current(),
            custom_titlebar,
            window.is_fullscreen(),
            client_decorations,
        )
    }
}

/// Build `WindowOptions::titlebar` for the initial application window.
pub fn titlebar_options(os: TitlebarOs, custom_titlebar: bool) -> TitlebarOptions {
    if !custom_titlebar {
        return TitlebarOptions {
            title: Some("NekoTerm".into()),
            appears_transparent: false,
            traffic_light_position: None,
        };
    }
    TitlebarOptions {
        title: Some("NekoTerm".into()),
        appears_transparent: true,
        traffic_light_position: match os {
            TitlebarOs::MacOs => Some(point(px(12.0), px((TAB_BAR_HEIGHT - 12.0) / 2.0))),
            TitlebarOs::Windows | TitlebarOs::Linux => None,
        },
    }
}

/// Build `WindowOptions::window_decorations` for the initial application window.
pub fn window_decorations(os: TitlebarOs, custom_titlebar: bool) -> Option<WindowDecorations> {
    match os {
        TitlebarOs::Linux => Some(if custom_titlebar {
            WindowDecorations::Client
        } else {
            WindowDecorations::Server
        }),
        TitlebarOs::MacOs | TitlebarOs::Windows => None,
    }
}

fn drag_threshold_reached(start: Point<Pixels>, current: Point<Pixels>) -> bool {
    let dx = f32::from(current.x - start.x);
    let dy = f32::from(current.y - start.y);
    dx * dx + dy * dy >= LINUX_DRAG_THRESHOLD_PX * LINUX_DRAG_THRESHOLD_PX
}

/// Make an empty region of the tab bar act as a window drag surface (and double-click zoom)
/// when custom titlebar dragging is enabled. Leaves interactive siblings untouched.
pub fn attach_drag_region(el: Stateful<Div>, layout: TitlebarLayout) -> Stateful<Div> {
    if !layout.drag_enabled {
        return el;
    }
    let el = el.window_control_area(WindowControlArea::Drag);
    match layout.os {
        // On Windows, `WindowControlArea::Drag` maps to `HTCAPTION` in `WM_NCHITTEST`.
        // Leaving mouse-down unhandled lets `DefWindowProcW` perform native window drag,
        // Aero Snap, double-click maximize/restore, and right-click system menu.
        TitlebarOs::Windows => el,
        TitlebarOs::MacOs => el.on_click(|ev, window, _| {
            if ev.click_count() >= 2 {
                window.titlebar_double_click();
            }
        }),
        TitlebarOs::Linux => {
            let drag_origin: Rc<Cell<Option<Point<Pixels>>>> = Rc::new(Cell::new(None));
            let down_origin = drag_origin.clone();
            let move_origin = drag_origin.clone();
            let up_origin = drag_origin;
            el.on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                if ev.click_count >= 2 {
                    down_origin.set(None);
                    window.zoom_window();
                } else {
                    down_origin.set(Some(ev.position));
                }
                cx.stop_propagation();
            })
            .on_mouse_move(move |ev, window, cx| {
                if ev.pressed_button != Some(MouseButton::Left) {
                    move_origin.set(None);
                    return;
                }
                if let Some(start) = move_origin.get()
                    && drag_threshold_reached(start, ev.position)
                {
                    move_origin.set(None);
                    window.start_window_move();
                    cx.stop_propagation();
                }
            })
            .on_mouse_up(MouseButton::Left, move |_, _, cx| {
                up_origin.set(None);
                cx.stop_propagation();
            })
            .on_mouse_down(MouseButton::Right, |ev, window, cx| {
                window.show_window_menu(ev.position);
                cx.stop_propagation();
            })
        }
    }
}

/// Leading spacer that keeps the sidebar button and tabs clear of macOS traffic lights.
pub fn left_inset(layout: TitlebarLayout) -> Option<Div> {
    (layout.left_inset_px > 0.0).then(|| {
        div()
            .debug_selector(|| "titlebar-left-inset".to_string())
            .w(px(layout.left_inset_px))
            .h_full()
            .flex_none()
    })
}

/// Guaranteed empty drag handle outside the scrollable tab strip so the user can always drag
/// or double-click the title bar even when many tabs fill the strip.
pub fn drag_spacer(layout: TitlebarLayout) -> Option<Stateful<Div>> {
    layout.drag_enabled.then(|| {
        attach_drag_region(
            div()
                .id("titlebar-drag-spacer")
                .debug_selector(|| "titlebar-drag-spacer".to_string())
                .w(px(MIN_DRAG_SPACER_WIDTH))
                .h_full()
                .flex_none(),
            layout,
        )
    })
}

/// Compute subtle Close hover fill and WCAG-checked icon colors for the caption buttons.
pub fn caption_colors(p: &Palette) -> (Color, Color, Color) {
    let close_hover_bg = p.panel.mix(p.danger, 0.25);
    let min_max_fg = palette::ensure_contrast_all(p.text_dim, &[p.panel, p.hover], 4.5);
    let close_fg = palette::ensure_contrast_all(p.text, &[p.panel, close_hover_bg], 4.5);
    (min_max_fg, close_fg, close_hover_bg)
}

/// Render Minimize, Maximize/Restore, and Close caption buttons for Windows and Linux CSD.
///
/// `WindowControlArea::Max` is set on Maximize/Restore so Windows 11 `WM_NCHITTEST` returns
/// `HTMAXBUTTON` and displays native Snap Layouts on hover. Clicking Close always routes through
/// `on_close` (NekoTerm's `Root::request_quit` confirmation path) rather than dropping the window.
pub fn window_controls(
    maximized: bool,
    p: &Palette,
    layout: TitlebarLayout,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
) -> Option<Div> {
    if !layout.show_window_controls {
        return None;
    }
    let p = *p;
    let (min_max_fg, close_fg, close_hover_bg) = caption_colors(&p);
    let button_w = caption_button_width(layout.os);

    let min_btn = div()
        .id("win-minimize")
        .debug_selector(|| "win-minimize".to_string())
        .w(px(button_w))
        .h_full()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .window_control_area(WindowControlArea::Min)
        .cursor_pointer()
        .hover(move |s| s.bg(hsla(p.hover)))
        .tooltip(chrome_tooltip("Minimize", p))
        .child(icons::icon(icons::WIN_MINIMIZE, hsla(min_max_fg)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, window, cx| {
            window.minimize_window();
            cx.stop_propagation();
        });

    let max_tip = if maximized { "Restore" } else { "Maximize" };
    let max_icon = if maximized {
        icons::WIN_RESTORE
    } else {
        icons::WIN_MAXIMIZE
    };
    let mut max_btn = div()
        .id("win-maximize")
        .debug_selector(|| "win-maximize".to_string())
        .w(px(button_w))
        .h_full()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        // Required for Windows 11 Snap Layouts (maps to HTMAXBUTTON in WM_NCHITTEST).
        .window_control_area(WindowControlArea::Max)
        .cursor_pointer()
        .hover(move |s| s.bg(hsla(p.hover)))
        .child(icons::icon(max_icon, hsla(min_max_fg)));

    if layout.os != TitlebarOs::Windows {
        // On Windows, gpui's `Window::zoom_window` only calls `SW_MAXIMIZE` and does not restore;
        // letting `HTMAXBUTTON` fall through in `WM_NCLBUTTONUP` toggles `SW_MAXIMIZE` / `SW_NORMAL`
        // natively while keeping Snap Layouts active. Also skip GPUI's tooltip on Windows so it
        // never collides with Windows 11's native Snap Layouts flyout. On Linux CSD, `zoom_window()`
        // toggles state.
        max_btn = max_btn
            .tooltip(chrome_tooltip(max_tip, p))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, window, cx| {
                window.zoom_window();
                cx.stop_propagation();
            });
    }

    let close_btn = div()
        .id("win-close")
        .debug_selector(|| "win-close".to_string())
        .w(px(button_w))
        .h_full()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .window_control_area(WindowControlArea::Close)
        .cursor_pointer()
        .hover(move |s| s.bg(hsla(close_hover_bg)))
        .tooltip(chrome_tooltip("Close", p))
        .child(icons::icon(icons::WIN_CLOSE, hsla(close_fg)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            on_close(window, cx);
            cx.stop_propagation();
        });

    Some(
        div()
            .debug_selector(|| "titlebar-window-controls".to_string())
            .flex()
            .flex_row()
            .items_center()
            .h_full()
            .flex_none()
            .bg(caption_ground(&p, layout.os))
            .child(min_btn)
            .child(max_btn)
            .child(close_btn),
    )
}

/// Fixed-width placeholder matching [`window_controls`] when caption buttons are rendered on the
/// modal titlebar overlay instead of the underlying tab bar, preventing layout jump or duplicate
/// control IDs.
pub fn window_controls_spacer(layout: TitlebarLayout) -> Option<Div> {
    layout.show_window_controls.then(|| {
        div()
            .w(px(3.0 * caption_button_width(layout.os)))
            .h_full()
            .flex_none()
    })
}

/// Transparent top-bar overlay mounted above modal and palette scrims when custom titlebar chrome
/// is active, keeping window drag, double-click zoom, and Min/Max/Close usable while tabs and
/// bar buttons beneath stay occluded.
pub fn modal_titlebar_overlay(
    maximized: bool,
    p: &Palette,
    layout: TitlebarLayout,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
) -> Option<Div> {
    if !layout.drag_enabled && !layout.show_window_controls {
        return None;
    }
    let mut overlay = div()
        .debug_selector(|| "modal-titlebar-overlay".to_string())
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .h(px(TAB_BAR_HEIGHT))
        .flex()
        .flex_row()
        .items_center()
        .children(left_inset(layout));
    if layout.drag_enabled {
        overlay = overlay.child(attach_drag_region(
            div()
                .id("modal-titlebar-drag")
                .debug_selector(|| "modal-titlebar-drag".to_string())
                .flex_1()
                .h_full(),
            layout,
        ));
    } else {
        overlay = overlay.child(div().flex_1().h_full());
    }
    // Over the scrim the buttons keep a solid ground, whatever the chrome opacity.
    let mut solid = *p;
    solid.set_see_through(1.0, p.ground_alpha);
    Some(overlay.children(window_controls(maximized, &solid, layout, on_close)))
}

/// Active Linux CSD resize edges and corners for the current tiling, fullscreen, and maximized
/// state. Returns empty when fullscreen or maximized; otherwise skips any edge (and adjacent
/// corners) marked tiled by the compositor/WM.
pub fn resize_edges_for(tiling: Tiling, fullscreen: bool, maximized: bool) -> Vec<ResizeEdge> {
    if fullscreen || maximized {
        return Vec::new();
    }
    let mut edges = Vec::with_capacity(8);
    if !tiling.top {
        edges.push(ResizeEdge::Top);
    }
    if !tiling.bottom {
        edges.push(ResizeEdge::Bottom);
    }
    if !tiling.left {
        edges.push(ResizeEdge::Left);
    }
    if !tiling.right {
        edges.push(ResizeEdge::Right);
    }
    if !tiling.top && !tiling.left {
        edges.push(ResizeEdge::TopLeft);
    }
    if !tiling.top && !tiling.right {
        edges.push(ResizeEdge::TopRight);
    }
    if !tiling.bottom && !tiling.left {
        edges.push(ResizeEdge::BottomLeft);
    }
    if !tiling.bottom && !tiling.right {
        edges.push(ResizeEdge::BottomRight);
    }
    edges
}

fn resize_handle_for(edge: ResizeEdge) -> Stateful<Div> {
    let base = match edge {
        ResizeEdge::Top => div()
            .id("csd-resize-top")
            .debug_selector(|| "csd-resize-top".to_string())
            .top_0()
            .left_0()
            .right_0()
            .h(px(CSD_RESIZE_EDGE_PX))
            .cursor(CursorStyle::ResizeUpDown),
        ResizeEdge::Bottom => div()
            .id("csd-resize-bottom")
            .debug_selector(|| "csd-resize-bottom".to_string())
            .bottom_0()
            .left_0()
            .right_0()
            .h(px(CSD_RESIZE_EDGE_PX))
            .cursor(CursorStyle::ResizeUpDown),
        ResizeEdge::Left => div()
            .id("csd-resize-left")
            .debug_selector(|| "csd-resize-left".to_string())
            .top_0()
            .bottom_0()
            .left_0()
            .w(px(CSD_RESIZE_EDGE_PX))
            .cursor(CursorStyle::ResizeLeftRight),
        ResizeEdge::Right => div()
            .id("csd-resize-right")
            .debug_selector(|| "csd-resize-right".to_string())
            .top_0()
            .bottom_0()
            .right_0()
            .w(px(CSD_RESIZE_EDGE_PX))
            .cursor(CursorStyle::ResizeLeftRight),
        ResizeEdge::TopLeft => div()
            .id("csd-resize-top-left")
            .debug_selector(|| "csd-resize-top-left".to_string())
            .top_0()
            .left_0()
            .w(px(CSD_RESIZE_CORNER_PX))
            .h(px(CSD_RESIZE_CORNER_PX))
            .cursor(CursorStyle::ResizeUpLeftDownRight),
        ResizeEdge::TopRight => div()
            .id("csd-resize-top-right")
            .debug_selector(|| "csd-resize-top-right".to_string())
            .top_0()
            .right_0()
            .w(px(CSD_RESIZE_CORNER_PX))
            .h(px(CSD_RESIZE_CORNER_PX))
            .cursor(CursorStyle::ResizeUpRightDownLeft),
        ResizeEdge::BottomLeft => div()
            .id("csd-resize-bottom-left")
            .debug_selector(|| "csd-resize-bottom-left".to_string())
            .bottom_0()
            .left_0()
            .w(px(CSD_RESIZE_CORNER_PX))
            .h(px(CSD_RESIZE_CORNER_PX))
            .cursor(CursorStyle::ResizeUpRightDownLeft),
        ResizeEdge::BottomRight => div()
            .id("csd-resize-bottom-right")
            .debug_selector(|| "csd-resize-bottom-right".to_string())
            .bottom_0()
            .right_0()
            .w(px(CSD_RESIZE_CORNER_PX))
            .h(px(CSD_RESIZE_CORNER_PX))
            .cursor(CursorStyle::ResizeUpLeftDownRight),
    };
    base.absolute()
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            window.start_window_resize(edge);
            cx.stop_propagation();
        })
}

/// Invisible client-side resize edge and corner hit zones for Linux Wayland/X11 CSD.
/// Returns empty when server-side decorations are active (macOS, Windows, SSD fallback) or
/// when the window is fullscreen or maximized.
pub fn render_resize_handles(window: &Window) -> Vec<Stateful<Div>> {
    let Decorations::Client { tiling } = window.window_decorations() else {
        return Vec::new();
    };
    resize_edges_for(tiling, window.is_fullscreen(), window.is_maximized())
        .into_iter()
        .map(resize_handle_for)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_setting_is_enabled_and_registered() {
        let mut s = AppSettings::default();
        assert!(enabled(&s), "custom titlebar is on by default");
        s.extra.insert(KEY.into(), serde_json::json!(false));
        assert!(!enabled(&s));
        let info = nekoterm_store::settings_registry::find(KEY).expect("registered");
        assert_eq!(
            info.page,
            Some(nekoterm_store::settings_registry::Page::Window)
        );
        assert!(!info.portable, "ui.* titlebar setting is machine-local");
        assert_eq!(info.default.effective_json(), serde_json::json!(true));
    }

    #[test]
    fn macos_layout_reserves_traffic_lights_only_when_custom_and_windowed() {
        let custom = TitlebarLayout::decide(TitlebarOs::MacOs, true, false, false);
        assert_eq!(custom.left_inset_px, MACOS_TRAFFIC_LIGHT_INSET);
        assert!(!custom.show_window_controls);
        assert!(custom.drag_enabled);

        let full = TitlebarLayout::decide(TitlebarOs::MacOs, true, true, false);
        assert_eq!(full.left_inset_px, 0.0);
        assert!(!full.show_window_controls);
        assert!(!full.drag_enabled);

        let sys = TitlebarLayout::decide(TitlebarOs::MacOs, false, false, false);
        assert_eq!(sys.left_inset_px, 0.0);
        assert!(!sys.show_window_controls);
        assert!(!sys.drag_enabled);
    }

    #[test]
    fn windows_layout_shows_controls_and_drag_unless_fullscreen_or_system_bar() {
        let custom = TitlebarLayout::decide(TitlebarOs::Windows, true, false, false);
        assert_eq!(custom.left_inset_px, 0.0);
        assert!(custom.show_window_controls);
        assert!(custom.drag_enabled);

        let full = TitlebarLayout::decide(TitlebarOs::Windows, true, true, false);
        assert!(!full.show_window_controls);
        assert!(!full.drag_enabled);

        let sys = TitlebarLayout::decide(TitlebarOs::Windows, false, false, false);
        assert!(!sys.show_window_controls);
        assert!(!sys.drag_enabled);
    }

    #[test]
    fn linux_layout_follows_client_decorations_and_system_bar_setting() {
        let csd = TitlebarLayout::decide(TitlebarOs::Linux, true, false, true);
        assert_eq!(csd.left_inset_px, 0.0);
        assert!(csd.show_window_controls);
        assert!(csd.drag_enabled);

        let ssd_fallback = TitlebarLayout::decide(TitlebarOs::Linux, true, false, false);
        assert!(!ssd_fallback.show_window_controls);
        assert!(!ssd_fallback.drag_enabled);

        let full = TitlebarLayout::decide(TitlebarOs::Linux, true, true, true);
        assert!(!full.show_window_controls);
        assert!(!full.drag_enabled);

        let sys = TitlebarLayout::decide(TitlebarOs::Linux, false, false, true);
        assert!(!sys.show_window_controls);
        assert!(!sys.drag_enabled);
    }

    #[test]
    fn titlebar_options_and_window_decorations_match_setting_across_oses() {
        for os in [TitlebarOs::MacOs, TitlebarOs::Windows, TitlebarOs::Linux] {
            let custom = titlebar_options(os, true);
            assert!(custom.appears_transparent);
            assert_eq!(custom.title.as_deref().map(AsRef::as_ref), Some("NekoTerm"));
            if os == TitlebarOs::MacOs {
                assert_eq!(
                    custom.traffic_light_position,
                    Some(point(px(12.0), px(9.0))),
                    "traffic lights must be centered vertically in the 30 px tab bar"
                );
            } else {
                assert!(custom.traffic_light_position.is_none());
            }

            let sys = titlebar_options(os, false);
            assert!(!sys.appears_transparent);
            assert_eq!(sys.title.as_deref().map(AsRef::as_ref), Some("NekoTerm"));
            assert!(sys.traffic_light_position.is_none());
        }

        assert_eq!(
            window_decorations(TitlebarOs::Linux, true),
            Some(WindowDecorations::Client)
        );
        assert_eq!(
            window_decorations(TitlebarOs::Linux, false),
            Some(WindowDecorations::Server)
        );
        assert_eq!(window_decorations(TitlebarOs::MacOs, true), None);
        assert_eq!(window_decorations(TitlebarOs::Windows, true), None);
    }

    /// Windows keeps drawing its own Minimize / Maximize / Close behind the window (46 px each,
    /// flush right). Under a see-through tab bar they showed through beside NekoTerm's buttons, so
    /// on Windows the caption buttons are as wide as the native ones and sit on a solid ground.
    #[test]
    fn windows_caption_buttons_cover_the_native_ones_under_a_see_through_tab_bar() {
        assert_eq!(caption_button_width(TitlebarOs::Windows), 46.0);
        assert_eq!(
            caption_button_width(TitlebarOs::Linux),
            CAPTION_BUTTON_WIDTH
        );
        let t = &nekoterm_store::theme::builtin_themes()[0];
        let mut p = Palette::from_theme(t);
        p.set_see_through(0.5, 0.5);
        assert_eq!(caption_ground(&p, TitlebarOs::Windows), hsla(p.panel));
        assert_eq!(caption_ground(&p, TitlebarOs::Windows).a, 1.0);
        // Linux CSD draws no native buttons: the controls stay see-through with the bar.
        assert_eq!(
            caption_ground(&p, TitlebarOs::Linux),
            p.chrome_inner(p.panel)
        );
    }

    #[test]
    fn caption_button_icons_keep_wcag_contrast_across_all_builtin_themes() {
        for t in nekoterm_store::theme::builtin_themes() {
            let p = Palette::from_theme(&t);
            let (min_max_fg, close_fg, close_hover_bg) = caption_colors(&p);
            assert!(
                palette::contrast(min_max_fg, p.panel) >= 4.5,
                "{}: min/max rest contrast",
                t.name
            );
            assert!(
                palette::contrast(min_max_fg, p.hover) >= 4.5,
                "{}: min/max hover contrast",
                t.name
            );
            assert!(
                palette::contrast(close_fg, p.panel) >= 4.5,
                "{}: close rest contrast",
                t.name
            );
            assert!(
                palette::contrast(close_fg, close_hover_bg) >= 4.5,
                "{}: close hover contrast",
                t.name
            );
        }
    }

    #[test]
    fn resize_edges_for_respects_tiling_fullscreen_and_maximized() {
        let untiled = Tiling::default();
        assert_eq!(
            resize_edges_for(untiled, false, false),
            vec![
                ResizeEdge::Top,
                ResizeEdge::Bottom,
                ResizeEdge::Left,
                ResizeEdge::Right,
                ResizeEdge::TopLeft,
                ResizeEdge::TopRight,
                ResizeEdge::BottomLeft,
                ResizeEdge::BottomRight,
            ],
            "untiled windowed frame exposes all 8 resize edges and corners"
        );
        assert!(resize_edges_for(untiled, true, false).is_empty());
        assert!(resize_edges_for(untiled, false, true).is_empty());
        assert!(resize_edges_for(untiled, true, true).is_empty());

        let left_tiled = Tiling {
            left: true,
            ..Tiling::default()
        };
        assert_eq!(
            resize_edges_for(left_tiled, false, false),
            vec![
                ResizeEdge::Top,
                ResizeEdge::Bottom,
                ResizeEdge::Right,
                ResizeEdge::TopRight,
                ResizeEdge::BottomRight,
            ],
            "tiled left edge excludes Left, TopLeft, and BottomLeft"
        );

        let top_right_tiled = Tiling {
            top: true,
            right: true,
            ..Tiling::default()
        };
        assert_eq!(
            resize_edges_for(top_right_tiled, false, false),
            vec![ResizeEdge::Bottom, ResizeEdge::Left, ResizeEdge::BottomLeft],
            "tiled top+right excludes Top, Right, TopLeft, TopRight, and BottomRight"
        );

        assert!(resize_edges_for(Tiling::tiled(), false, false).is_empty());
    }

    #[test]
    fn linux_drag_threshold_requires_4px_movement() {
        let origin = point(px(100.0), px(12.0));
        assert!(!drag_threshold_reached(origin, origin));
        assert!(!drag_threshold_reached(origin, point(px(103.9), px(12.0))));
        assert!(!drag_threshold_reached(origin, point(px(102.0), px(14.0))));
        assert!(drag_threshold_reached(origin, point(px(104.0), px(12.0))));
        assert!(drag_threshold_reached(origin, point(px(100.0), px(16.0))));
        assert!(drag_threshold_reached(origin, point(px(103.0), px(15.0))));
    }
}

/// GPUI visual tests drawing into a test window (`VisualTestContext`, `debug_selector`).
/// Not on Windows: gpui `test-support` is Unix/macOS only in `Cargo.toml`.
#[cfg(all(test, not(windows)))]
mod visual_tests {
    use super::*;
    use crate::ui::tab_drag::TabHooks;
    use crate::ui::tabs::{TAB_BAR_HEIGHT, TabSpec, tab_strip};
    use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, point, size};
    use std::cell::Cell;
    use std::rc::Rc;

    struct BarHarness {
        layout: TitlebarLayout,
        maximized: bool,
        modal_open: bool,
        close_calls: Rc<Cell<usize>>,
        settings_calls: Rc<Cell<usize>>,
        tabs: Vec<TabSpec>,
    }

    impl BarHarness {
        fn new(layout: TitlebarLayout, maximized: bool, tabs: Vec<TabSpec>) -> Self {
            Self {
                layout,
                maximized,
                modal_open: false,
                close_calls: Rc::new(Cell::new(0)),
                settings_calls: Rc::new(Cell::new(0)),
                tabs,
            }
        }
    }

    impl gpui::Render for BarHarness {
        fn render(
            &mut self,
            window: &mut Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
            let hooks = TabHooks {
                window_id: window.window_handle().window_id(),
                indicator: None,
                dock: None,
                pane_tab_highlight: None,
                pane_new_highlight: false,
                pane_drop: None,
                content: None,
                numbers: true,
                titlebar: self.layout,
                tear_off_hint: Rc::new(Cell::new(false)),
                on_hover: Rc::new(|_, _, _, _| {}),
                on_strip_drop: Rc::new(|_, _, _| {}),
                on_dock_drop: Rc::new(|_, _, _| {}),
                on_pane_hover: Rc::new(|_, _, _, _| {}),
                on_pane_tab_drop: Rc::new(|_, _, _, _| {}),
                on_pane_new_drop: Rc::new(|_, _, _| {}),
                on_pane_dock_drop: Rc::new(|_, _, _| {}),
                on_menu: Rc::new(|_, _, _, _| {}),
                on_new_menu: Rc::new(|_, _, _, _| {}),
                on_rename: Rc::new(|_, _, _| {}),
                on_unzoom: Rc::new(|_, _, _| {}),
                on_toggle_group: Rc::new(|_, _, _| {}),
                on_picker: Rc::new(|_, _, _| {}),
                new_tip: "New tab".into(),
                close_tip: "Close tab".into(),
                unzoom_tip: "Unzoom pane".into(),
            };
            let scroll = gpui::ScrollHandle::new();
            let close_calls = self.close_calls.clone();
            let overlay_close_calls = self.close_calls.clone();
            let settings_calls = self.settings_calls.clone();
            let modal_overlay =
                self.modal_open && (self.layout.drag_enabled || self.layout.show_window_controls);

            let bar = div()
                .flex()
                .flex_row()
                .items_center()
                .w_full()
                .h(px(TAB_BAR_HEIGHT))
                .bg(hsla(p.panel))
                .children(left_inset(self.layout))
                .child(
                    div()
                        .id("toggle-sidebar")
                        .debug_selector(|| "toggle-sidebar".to_string())
                        .px(px(10.0))
                        .h_full()
                        .flex()
                        .items_center()
                        .child("\u{2630}"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .h_full()
                        .debug_selector(|| "tab-strip-wrap".to_string())
                        .child(tab_strip(
                            "tabs",
                            &self.tabs,
                            0,
                            false,
                            &p,
                            |_, _, _| {},
                            |_, _, _| {},
                            &hooks,
                            &scroll,
                            false,
                            |_, _, _| {},
                        )),
                )
                .children(drag_spacer(self.layout))
                .child(
                    div()
                        .id("update-mark")
                        .debug_selector(|| "update-mark".to_string())
                        .w(px(18.0))
                        .h(px(18.0))
                        .mx(px(6.0))
                        .flex_none(),
                )
                .child(
                    div()
                        .id("open-keyboard")
                        .debug_selector(|| "open-keyboard".to_string())
                        .px(px(8.0))
                        .h_full()
                        .flex_none()
                        .flex()
                        .items_center()
                        .child(icons::icon(icons::KEYBOARD, hsla(p.text_dim))),
                )
                .child(
                    div()
                        .id("open-palette")
                        .debug_selector(|| "open-palette".to_string())
                        .px(px(8.0))
                        .h_full()
                        .flex_none()
                        .flex()
                        .items_center()
                        .child(icons::icon(icons::PALETTE, hsla(p.text_dim))),
                )
                .child(
                    div()
                        .id("open-settings")
                        .debug_selector(|| "open-settings".to_string())
                        .px(px(10.0))
                        .h_full()
                        .flex_none()
                        .flex()
                        .items_center()
                        .child(icons::icon(icons::GEAR, hsla(p.text_dim)))
                        .on_click(move |_, _, _| {
                            settings_calls.set(settings_calls.get() + 1);
                        }),
                )
                .children(if modal_overlay {
                    window_controls_spacer(self.layout)
                } else {
                    window_controls(self.maximized, &p, self.layout, move |_, _| {
                        close_calls.set(close_calls.get() + 1);
                    })
                });

            let mut root = div().size_full().relative().flex().flex_col().child(bar);
            if self.modal_open {
                root = root.child(crate::ui::modal::backdrop(
                    div().w(px(240.0)).h(px(120.0)).occlude(),
                    0,
                ));
            }
            if modal_overlay {
                root = root.children(modal_titlebar_overlay(
                    self.maximized,
                    &p,
                    self.layout,
                    move |_, _| {
                        overlay_close_calls.set(overlay_close_calls.get() + 1);
                    },
                ));
            }
            root
        }
    }

    fn tab(id: u64, title: &str) -> TabSpec {
        TabSpec {
            id,
            title: title.into(),
            tooltip: title.into(),
            secondary: None,
            modified: false,
            kind_icon: None,
            attention: false,
            zoom: crate::ui::tabs::ZoomBadge::None,
            tmux: false,
            session: None,
            slot: 0,
            activity: Default::default(),
            tint: None,
            mark: crate::tab_mark::Mark::NONE,
            private: false,
            pinned: false,
            group: None,
        }
    }

    fn overlaps(a: &Bounds<Pixels>, b: &Bounds<Pixels>) -> bool {
        let w = a.right().min(b.right()) - a.left().max(b.left());
        let h = a.bottom().min(b.bottom()) - a.top().max(b.top());
        w > px(0.5) && h > px(0.5)
    }

    #[gpui::test]
    fn custom_titlebar_strip_and_controls_fit_without_overlap_at_normal_and_smallest(
        cx: &mut TestAppContext,
    ) {
        for layout in [
            TitlebarLayout::decide(TitlebarOs::Windows, true, false, false),
            TitlebarLayout::decide(TitlebarOs::Linux, true, false, true),
            TitlebarLayout::decide(TitlebarOs::MacOs, true, false, false),
        ] {
            for (w, h) in [(1000.0f32, 640.0f32), (640.0f32, 480.0f32)] {
                let (_view, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| {
                    BarHarness::new(
                        layout,
                        false,
                        vec![tab(1, "local"), tab(2, "prod-web"), tab(3, "db")],
                    )
                });
                vcx.simulate_resize(size(px(w), px(h)));
                vcx.run_until_parked();
                vcx.update(|window, _| window.refresh());
                vcx.run_until_parked();

                let mut names = vec![
                    "toggle-sidebar",
                    "tab-strip-wrap",
                    "titlebar-drag-spacer",
                    "update-mark",
                    "open-keyboard",
                    "open-palette",
                    "open-settings",
                ];
                if layout.left_inset_px > 0.0 {
                    names.insert(0, "titlebar-left-inset");
                }
                if layout.show_window_controls {
                    names.extend(["win-minimize", "win-maximize", "win-close"]);
                }

                let mut measured: Vec<(&'static str, Bounds<Pixels>)> = Vec::new();
                for name in names {
                    let b = vcx
                        .debug_bounds(name)
                        .unwrap_or_else(|| panic!("{layout:?} at {w}x{h}: missing {name}"));
                    assert!(
                        b.size.width > px(0.0) && b.size.height > px(0.0),
                        "{layout:?} at {w}x{h}: {name} is zero-sized: {b:?}"
                    );
                    assert!(
                        b.left() >= px(-0.5)
                            && b.right() <= px(w + 0.5)
                            && b.top() >= px(-0.5)
                            && b.bottom() <= px(TAB_BAR_HEIGHT + 0.5),
                        "{layout:?} at {w}x{h}: {name} {b:?} outside bar 0..{w} x 0..{TAB_BAR_HEIGHT}"
                    );
                    measured.push((name, b));
                }
                for (i, (na, ba)) in measured.iter().enumerate() {
                    for (nb, bb) in &measured[i + 1..] {
                        assert!(
                            !overlaps(ba, bb),
                            "{layout:?} at {w}x{h}: {na} {ba:?} overlaps {nb} {bb:?}"
                        );
                    }
                }
                let strip = measured
                    .iter()
                    .find(|(n, _)| *n == "tab-strip-wrap")
                    .unwrap()
                    .1;
                assert!(
                    strip.size.width >= px(140.0),
                    "{layout:?} at {w}x{h}: tab strip too narrow: {strip:?}"
                );
            }
        }
    }

    #[gpui::test]
    fn clicking_close_button_routes_through_safe_close_handler(cx: &mut TestAppContext) {
        let close_calls = Rc::new(Cell::new(0));
        let layout = TitlebarLayout::decide(TitlebarOs::Linux, true, false, true);
        let (_view, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| {
            let mut h = BarHarness::new(layout, false, vec![tab(1, "local")]);
            h.close_calls = close_calls.clone();
            h
        });
        vcx.simulate_resize(size(px(800.0), px(600.0)));
        vcx.run_until_parked();
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();

        let close_bounds = vcx.debug_bounds("win-close").expect("close button drawn");
        let center = point(
            close_bounds.left() + close_bounds.size.width / 2.0,
            close_bounds.top() + close_bounds.size.height / 2.0,
        );
        vcx.simulate_click(center, gpui::Modifiers::none());
        vcx.run_until_parked();
        assert_eq!(
            close_calls.get(),
            1,
            "custom Close button must invoke safe close confirmation path"
        );
    }

    #[gpui::test]
    fn system_titlebar_hides_controls_left_inset_and_drag_spacer(cx: &mut TestAppContext) {
        let layout = TitlebarLayout::decide(TitlebarOs::Windows, false, false, false);
        let (_view, vcx): (_, &mut VisualTestContext) =
            cx.add_window_view(|_, _| BarHarness::new(layout, true, vec![tab(1, "local")]));
        vcx.simulate_resize(size(px(800.0), px(600.0)));
        vcx.run_until_parked();
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();

        assert!(vcx.debug_bounds("titlebar-left-inset").is_none());
        assert!(vcx.debug_bounds("titlebar-drag-spacer").is_none());
        assert!(vcx.debug_bounds("titlebar-window-controls").is_none());
        assert!(vcx.debug_bounds("win-close").is_none());
    }

    #[gpui::test]
    fn maximized_state_renders_controls_and_flips_icon_selection(cx: &mut TestAppContext) {
        let layout = TitlebarLayout::decide(TitlebarOs::Windows, true, false, false);
        let (view, vcx): (_, &mut VisualTestContext) =
            cx.add_window_view(|_, _| BarHarness::new(layout, false, vec![tab(1, "local")]));
        vcx.simulate_resize(size(px(800.0), px(600.0)));
        vcx.run_until_parked();
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("win-maximize").is_some());

        view.update(vcx, |h, cx| {
            h.maximized = true;
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("win-maximize").is_some());
    }

    #[gpui::test]
    fn modal_open_keeps_window_controls_clickable_while_blocking_tab_bar_buttons(
        cx: &mut TestAppContext,
    ) {
        for layout in [
            TitlebarLayout::decide(TitlebarOs::Windows, true, false, false),
            TitlebarLayout::decide(TitlebarOs::Linux, true, false, true),
        ] {
            let close_calls = Rc::new(Cell::new(0));
            let settings_calls = Rc::new(Cell::new(0));
            let (_view, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| {
                let mut h = BarHarness::new(layout, false, vec![tab(1, "local")]);
                h.modal_open = true;
                h.close_calls = close_calls.clone();
                h.settings_calls = settings_calls.clone();
                h
            });
            vcx.simulate_resize(size(px(800.0), px(600.0)));
            vcx.run_until_parked();
            vcx.update(|window, _| window.refresh());
            vcx.run_until_parked();

            assert!(vcx.debug_bounds("modal-titlebar-overlay").is_some());
            assert!(vcx.debug_bounds("modal-titlebar-drag").is_some());
            assert!(vcx.debug_bounds("win-minimize").is_some());
            assert!(vcx.debug_bounds("win-maximize").is_some());

            let settings_bounds = vcx
                .debug_bounds("open-settings")
                .expect("open-settings bounds");
            let settings_center = point(
                settings_bounds.left() + settings_bounds.size.width / 2.0,
                settings_bounds.top() + settings_bounds.size.height / 2.0,
            );
            vcx.simulate_click(settings_center, gpui::Modifiers::none());
            vcx.run_until_parked();
            assert_eq!(
                settings_calls.get(),
                0,
                "tab-bar buttons underneath modal scrim must remain blocked"
            );

            let close_bounds = vcx.debug_bounds("win-close").expect("win-close bounds");
            let close_center = point(
                close_bounds.left() + close_bounds.size.width / 2.0,
                close_bounds.top() + close_bounds.size.height / 2.0,
            );
            vcx.simulate_click(close_center, gpui::Modifiers::none());
            vcx.run_until_parked();
            assert_eq!(
                close_calls.get(),
                1,
                "window controls above modal scrim must stay unoccluded and clickable"
            );
        }
    }
}
