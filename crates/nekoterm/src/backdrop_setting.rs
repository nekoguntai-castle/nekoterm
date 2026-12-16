//! Putting a window effect on the window. What the effect is and when it is on (opacity, the
//! chosen effect, fallbacks) is decided in `bg_effect`; this module does the platform calls and
//! reports what is in force. The system material itself is `nekoterm_core::platform::backdrop`.

use nekoterm_core::platform::backdrop::{self, Backdrop};

/// The stored window effect (the one used below 100% opacity). A generic settings key; it is
/// part of a profile's values, so it travels with profile exports.
pub const KEY: &str = "ui.window_backdrop";

/// What a backdrop request came to: the backdrop in force and, when the request could not be
/// honoured, why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settled {
    pub in_force: Backdrop,
    pub failure: Option<String>,
    /// The material is in force but may not be visible (the system call that stops the window's
    /// own transparency policy hiding it was not available): said on the Background page,
    /// not only on stderr (audit 5 G4).
    pub caveat: Option<String>,
}

/// What the Background page says when `Outcome::AccentNotDisabled` came back.
pub const ACCENT_CAVEAT: &str =
    "The effect is set, but this version of Windows may not show it (a system call it needs was not available).";

/// Turn the result of trying to apply `b` into what is in force: on failure the window is
/// opaque (`None`) again and the reason is kept.
pub fn settle(b: Backdrop, result: Result<(), String>) -> Settled {
    settle_outcome(b, result.map(|()| backdrop::Outcome::Applied))
}

/// [`settle`] for the platform's own answer: an applied material that may not be visible is in
/// force, with a caveat.
pub fn settle_outcome(b: Backdrop, result: Result<backdrop::Outcome, String>) -> Settled {
    match result {
        Ok(outcome) => Settled {
            in_force: b,
            failure: None,
            caveat: (outcome == backdrop::Outcome::AccentNotDisabled)
                .then(|| ACCENT_CAVEAT.to_string()),
        },
        Err(why) => Settled {
            in_force: Backdrop::None,
            failure: Some(why),
            caveat: None,
        },
    }
}

/// Set by the root: the caveat of the backdrop in force, if it has one (settings page).
pub struct Caveat(pub Option<String>);
impl gpui::Global for Caveat {}

/// Set by the root: why the chosen backdrop is not in force, if it is not (settings page).
pub struct Failure(pub Option<String>);
impl gpui::Global for Failure {}

/// Switch `window` to a material `b`, or to a solid window for `Backdrop::None`: gpui's window
/// background first (Transparent for a material, Opaque for none), then the system backdrop,
/// which has to come after any background change. Returns what is in force afterwards; on any
/// failure the window is made opaque again.
pub fn apply_to_window(window: &mut gpui::Window, b: Backdrop) -> Settled {
    window.set_background_appearance(if b == Backdrop::None {
        gpui::WindowBackgroundAppearance::Opaque
    } else {
        gpui::WindowBackgroundAppearance::Transparent
    });
    finish(window, b)
}

/// A see-through window with no material and no blur ("Clear").
pub fn apply_clear(window: &mut gpui::Window) -> Settled {
    window.set_background_appearance(gpui::WindowBackgroundAppearance::Transparent);
    // `None` only resets the system backdrop type; the window stays transparent.
    finish(window, Backdrop::None)
}

/// Give the window frame back after a material extended it (the window went clear or solid).
/// A failure is logged and otherwise ignored: the window keeps working, only the frame differs.
pub fn reset_frame(window: &gpui::Window) {
    if let Some(hwnd) = hwnd_of(window)
        && let Err(e) = backdrop::reset_frame(hwnd)
    {
        eprintln!("nekoterm: could not reset the window frame: {e}");
    }
}

fn finish(window: &mut gpui::Window, b: Backdrop) -> Settled {
    let result = match hwnd_of(window) {
        None if cfg!(windows) => Err("could not get the window handle".to_string()),
        // Off Windows there is no system material: gpui's own background setting is all there is.
        None => Ok(backdrop::Outcome::Applied),
        Some(hwnd) => backdrop::apply(hwnd, b).map_err(|e| e.to_string()),
    };
    let settled = settle_outcome(b, result);
    if let Some(c) = &settled.caveat {
        eprintln!("nekoterm: window backdrop set: {c}");
    }
    if let Some(why) = &settled.failure {
        eprintln!("nekoterm: could not set the window backdrop: {why}");
        window.set_background_appearance(gpui::WindowBackgroundAppearance::Opaque);
    }
    settled
}

use crate::native_window::hwnd_of;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_apply_leaves_the_window_opaque() {
        let ok = settle(Backdrop::Acrylic, Ok(()));
        assert_eq!(ok.in_force, Backdrop::Acrylic);
        assert_eq!(ok.failure, None);
        let bad = settle(Backdrop::Acrylic, Err("nope".into()));
        assert_eq!(bad.in_force, Backdrop::None);
        assert_eq!(bad.failure.as_deref(), Some("nope"));
    }

    #[test]
    fn a_material_that_may_not_show_is_in_force_with_a_caveat() {
        let s = settle_outcome(Backdrop::Acrylic, Ok(backdrop::Outcome::AccentNotDisabled));
        assert_eq!(s.in_force, Backdrop::Acrylic);
        assert_eq!(s.failure, None);
        assert_eq!(s.caveat.as_deref(), Some(ACCENT_CAVEAT));
        let ok = settle_outcome(Backdrop::Acrylic, Ok(backdrop::Outcome::Applied));
        assert_eq!(ok.caveat, None);
    }
}
