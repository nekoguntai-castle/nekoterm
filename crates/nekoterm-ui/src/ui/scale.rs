//! The radius and type scales: one small set of named steps used by every screen.
//!
//! Pills and circles use `rounded_full()`; tiny marks (scrollbar thumbs, progress bars, colour
//! swatches, dots) keep their own tiny radius.

/// Buttons, fields, chips and other small controls.
pub const R_CONTROL: f32 = 4.0;
/// Cards, list rows, panels inside a pane and sheets.
pub const R_CARD: f32 = 6.0;
/// Floating surfaces: toasts, menus, dialogs.
pub const R_FLOAT: f32 = 8.0;

/// Badges, hints and secondary captions.
pub const T_CAPTION: f32 = 11.0;
/// Secondary text and dense rows.
pub const T_SMALL: f32 = 12.0;
/// Body text and controls.
pub const T_BODY: f32 = 13.0;
/// Section headings and dialog titles.
pub const T_HEADING: f32 = 15.0;
/// Page titles.
pub const T_TITLE: f32 = 20.0;
/// Hero text.
pub const T_HERO: f32 = 24.0;
