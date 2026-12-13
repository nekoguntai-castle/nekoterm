//! Quiet motion: one short fade-in for surfaces that appear over the window (dialogs and their
//! scrim, menus, toasts). Nothing slides or bounces, nothing fades out, and there is no motion at
//! all when the OS says to keep it down (the app sets [`set_reduced`] from the platform layer).

use gpui::{Animation, AnimationExt, AnyElement, ElementId, IntoElement, Styled};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long a fade takes.
pub const FADE: Duration = Duration::from_millis(120);

/// Process-wide: the OS setting is the same for every window, and the dialog helpers that fade
/// have no app context to read a global from.
static REDUCED: AtomicBool = AtomicBool::new(false);

/// Turn fades off (`true`) or on. The app calls it at start and whenever a window becomes
/// active, so a change to the OS setting is picked up the next time the user comes back.
pub fn set_reduced(reduced: bool) {
    REDUCED.store(reduced, Ordering::Relaxed);
}

/// Whether fades are off.
pub fn reduced() -> bool {
    REDUCED.load(Ordering::Relaxed)
}

/// Ease out: quick at first, settling at the end.
fn ease_out(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u
}

/// `el` fading in over [`FADE`] the first time it is drawn under `id` (gpui keeps the start
/// time while the element stays on screen; it fades again only after it has gone). With motion
/// reduced it is drawn as it is.
pub fn fade_in<E: IntoElement + Styled + 'static>(id: impl Into<ElementId>, el: E) -> AnyElement {
    if reduced() {
        return el.into_any_element();
    }
    el.with_animation(id, Animation::new(FADE).with_easing(ease_out), |el, t| {
        el.opacity(t)
    })
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fade_starts_clear_and_ends_solid() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        assert!(ease_out(0.5) > 0.5, "eases out: past half way at half time");
        assert_eq!(ease_out(2.0), 1.0, "never past solid");
    }

    #[test]
    fn the_fade_is_short() {
        assert!(FADE <= Duration::from_millis(150));
    }
}
