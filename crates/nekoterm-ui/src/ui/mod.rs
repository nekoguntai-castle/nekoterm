//! The in-house widget kit (gpui 0.2.2 ships few widgets). Every screen uses it.
//!
//! The kit is an API surface with its own unit tests: some widgets (radio, list navigation,
//! menu clamping, ...) are offered to screens that do not need them yet.
#![allow(dead_code)]
pub mod a11y;
pub mod arrange;
pub mod broadcast;
pub mod color_picker;
pub mod combo;
pub mod display;
pub mod dock;
pub mod ellipsis;
pub mod fleet_diff;
pub mod flex;
pub mod floating;
pub mod focus;
pub mod hsv;
pub mod icons;
pub mod in_flight;
pub mod list;
pub mod mark_bar;
pub mod menu;
pub mod modal;
pub mod motion;
pub mod number;
pub mod palette;
pub mod panes;
pub mod scale;
pub mod scroll;
pub mod select;
pub mod slider;
pub mod split;
pub mod tab_drag;
pub mod tab_number;
pub mod tabs;
pub mod text_buffer;
pub mod text_field;
pub mod tiles;
pub mod titlebar;
pub mod tmux_rows;
pub mod toast;
pub mod toolbar;
pub mod tooltip;
pub mod tree;
pub mod widgets;
