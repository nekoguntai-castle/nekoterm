//! Window backdrop (Windows 11 system materials) behind one seam.
//!
//! The app creates its window `Transparent`, then calls [`apply`] with the raw `HWND` after
//! creation and whenever the setting changes, and [`supported`] to grey out an option with a
//! human reason. This module has no UI types: the handle is an `isize`.
//!
//! The Windows backend (`windows.rs`) does three calls, in the order measured in the
//! prototype (`docs/ui-design.md` section 5): `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE)`,
//! `DwmExtendFrameIntoClientArea` with `-1` margins, then user32
//! `SetWindowCompositionAttribute(ACCENT_DISABLED)` (undocumented, loaded with `GetProcAddress`;
//! if it is missing the call is skipped). Every other OS uses `other.rs`, where nothing is
//! supported. The version rules and reason strings are pure and live here so they are tested
//! on every OS.

use std::fmt;
use std::io;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

#[cfg(not(windows))]
mod other;
#[cfg(not(windows))]
use other as os;

/// The system material behind a transparent window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Backdrop {
    /// No system material: restores the default.
    None,
    Mica,
    /// Mica Alt ("tabbed").
    MicaAlt,
    Acrylic,
}

/// Why a backdrop cannot be used here. `reason` is for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsupported {
    pub reason: String,
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Unsupported {}

/// First Windows build with `DWMWA_SYSTEMBACKDROP_TYPE` (Windows 11 22H2).
pub const MIN_BUILD: u32 = 22621;

pub(crate) const NEEDS_BUILD: &str = "needs Windows 11 22H2 (build 22621) or later";
pub(crate) const ONLY_WINDOWS: &str = "only on Windows";
pub(crate) const UNKNOWN_BUILD: &str = "could not read the Windows version";
pub(crate) const TRANSPARENCY_OFF: &str =
    "turned off in Windows (Settings, Personalization, Colors, Transparency effects)";

/// Whether `b` can be used on this machine. `Backdrop::None` is always supported.
pub fn supported(b: Backdrop) -> Result<(), Unsupported> {
    check(b, os::os_build(), cfg!(windows), os::transparency_enabled())
}

/// The Windows build number (`None` elsewhere, or when it cannot be read). The problem report
/// prints it; it is the same number the backdrop rules use.
pub fn os_build() -> Option<u32> {
    os::os_build()
}

/// What [`apply`] managed to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Everything requested was done.
    Applied,
    /// The system backdrop and frame were set, but the undocumented accent-policy call (which
    /// stops gpui's `Transparent` policy hiding the material) was missing or failed. The
    /// material may not be visible. Not an error: the app may log it.
    AccentNotDisabled,
}

/// Apply `b` to the top-level window `hwnd`. Call after the window exists, on a window created
/// `Transparent`, from the thread that owns the window (gpui's main thread); calls from another
/// thread are untested.
///
/// A material (`Mica`, `MicaAlt`, `Acrylic`) sets the system backdrop type, extends the frame
/// into the client area (-1 margins) and switches the window's accent policy off.
/// [`Backdrop::None`] sets the system backdrop type to none and nothing else: it does not
/// restore the margins or the accent policy, because the earlier values are not known (gpui may
/// have set its own). An app that wants the old look back re-applies gpui's own window
/// background appearance afterwards. Any later gpui `set_background_appearance` call undoes a
/// material, so call `apply` again after it; and do not also use gpui's `Blurred` or
/// `MicaBackdrop` appearance, which would fight this.
pub fn apply(hwnd: isize, b: Backdrop) -> io::Result<Outcome> {
    os::apply(hwnd, b)
}

/// Give the window frame back to the system (margins 0) after a material had extended it into
/// the client area. Call it when the window goes solid or clear after a material; a no-op
/// without a frame to give back (and off Windows).
pub fn reset_frame(hwnd: isize) -> io::Result<()> {
    os::reset_frame(hwnd)
}

/// The version rule over an explicit OS, build and the "Transparency effects" setting (`None`:
/// not known, or not asked: counts as on). Pure.
pub(crate) fn check(
    b: Backdrop,
    build: Option<u32>,
    windows: bool,
    transparency: Option<bool>,
) -> Result<(), Unsupported> {
    let no = |r: &str| {
        Err(Unsupported {
            reason: r.to_string(),
        })
    };
    if b == Backdrop::None {
        return Ok(());
    }
    if !windows {
        return no(ONLY_WINDOWS);
    }
    match build {
        None => no(UNKNOWN_BUILD),
        Some(n) if n < MIN_BUILD => no(NEEDS_BUILD),
        // The build can draw the material, but the user switched "Transparency effects" off: the
        // system then paints these windows solid. Unknown (the value is absent) is the default, on.
        Some(_) if transparency == Some(false) => no(TRANSPARENCY_OFF),
        Some(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Backdrop; 3] = [Backdrop::Mica, Backdrop::MicaAlt, Backdrop::Acrylic];

    #[test]
    fn none_is_always_supported() {
        assert!(check(Backdrop::None, None, false, None).is_ok());
        assert!(check(Backdrop::None, Some(19045), true, None).is_ok());
    }

    #[test]
    fn old_windows_gets_the_build_reason_for_every_material() {
        for b in ALL {
            let e = check(b, Some(19045), true, None).unwrap_err();
            assert_eq!(e.reason, "needs Windows 11 22H2 (build 22621) or later");
            assert_eq!(e.to_string(), e.reason);
            assert!(check(b, Some(22620), true, None).is_err());
        }
    }

    #[test]
    fn the_first_supported_build_and_later_pass() {
        for b in ALL {
            assert!(check(b, Some(22621), true, None).is_ok());
            assert!(check(b, Some(28000), true, None).is_ok());
        }
    }

    #[test]
    fn unknown_build_is_unsupported_with_a_reason() {
        let e = check(Backdrop::Mica, None, true, None).unwrap_err();
        assert_eq!(e.reason, "could not read the Windows version");
    }

    /// Windows "Transparency effects" off: the system draws no Mica or Acrylic, so the material
    /// is reported as not available instead of "in force" (audit 4, A4). On, or unknown (the
    /// value is absent: the default is on), nothing changes.
    #[test]
    fn transparency_off_reports_not_available() {
        for b in ALL {
            let e = check(b, Some(28000), true, Some(false)).unwrap_err();
            assert_eq!(e.reason, TRANSPARENCY_OFF);
            assert!(check(b, Some(28000), true, Some(true)).is_ok());
            assert!(check(b, Some(28000), true, None).is_ok());
        }
        // The build rule comes first: a machine too old for the material says so.
        let e = check(Backdrop::Mica, Some(19045), true, Some(false)).unwrap_err();
        assert_eq!(e.reason, NEEDS_BUILD);
        // No material asked: always fine.
        assert!(check(Backdrop::None, Some(28000), true, Some(false)).is_ok());
    }

    #[test]
    fn other_os_says_only_on_windows() {
        for b in ALL {
            let e = check(b, Some(30000), false, None).unwrap_err();
            assert_eq!(e.reason, "only on Windows");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_supported_and_apply() {
        assert_eq!(
            supported(Backdrop::Mica).unwrap_err().reason,
            "only on Windows"
        );
        assert!(supported(Backdrop::None).is_ok());
        assert!(apply(1, Backdrop::Mica).is_err());
        assert_eq!(apply(1, Backdrop::None).unwrap(), Outcome::Applied);
    }
}
