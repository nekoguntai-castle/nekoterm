//! Windows backend: DWM system backdrop, frame extension, and gpui's accent policy switched off.

use std::ffi::c_void;
use std::io;

use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows_sys::Win32::UI::Controls::MARGINS;
use windows_sys::w;

use super::{Backdrop, MIN_BUILD, Outcome};

/// `DWMWA_SYSTEMBACKDROP_TYPE` (not in every windows-sys release as a named constant).
pub(crate) const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
const DWMSBT_NONE: i32 = 1;
const DWMSBT_MAINWINDOW: i32 = 2;
const DWMSBT_TRANSIENTWINDOW: i32 = 3;
const DWMSBT_TABBEDWINDOW: i32 = 4;
const WCA_ACCENT_POLICY: u32 = 19;
const ACCENT_DISABLED: u32 = 0;

#[repr(C)]
struct AccentPolicy {
    state: u32,
    flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct CompositionAttribData {
    attrib: u32,
    data: *mut c_void,
    size: usize,
}

type SetWindowCompositionAttribute =
    unsafe extern "system" fn(HWND, *mut CompositionAttribData) -> i32;

pub(super) fn os_build() -> Option<u32> {
    let mut info: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    // SAFETY: `info` is a valid, correctly sized OSVERSIONINFOW.
    let status = unsafe { RtlGetVersion(&mut info) };
    (status >= 0).then_some(info.dwBuildNumber)
}

/// Windows "Transparency effects" (Settings, Personalization, Colors): `EnableTransparency` under
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`. Read each time, so a change
/// shows the next time the app asks (a window becoming active). `None`: absent or unreadable,
/// which Windows treats as on.
pub(super) fn transparency_enabled() -> Option<bool> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let subkey: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let value: Vec<u16> = "EnableTransparency".encode_utf16().chain(Some(0)).collect();
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: both names are NUL-terminated; `data` / `size` are live and `size` is the byte size of `data`.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    (rc == 0).then_some(data != 0)
}

fn dwm_type(b: Backdrop) -> i32 {
    match b {
        Backdrop::None => DWMSBT_NONE,
        Backdrop::Mica => DWMSBT_MAINWINDOW,
        Backdrop::MicaAlt => DWMSBT_TABBEDWINDOW,
        Backdrop::Acrylic => DWMSBT_TRANSIENTWINDOW,
    }
}

fn hresult(what: &str, hr: i32) -> io::Result<()> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{what} failed (HRESULT 0x{:08X})",
            hr as u32
        )))
    }
}

pub(super) fn apply(hwnd: isize, b: Backdrop) -> io::Result<Outcome> {
    if hwnd == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "null window handle",
        ));
    }
    let build = os_build();
    // The transparency setting is not part of this call: a material that is not drawn is
    // reported by `supported`, and applying it anyway is harmless (it shows once the setting is on).
    super::check(b, build, true, None)
        .map_err(|e| io::Error::new(io::ErrorKind::Unsupported, e.reason))?;
    let hwnd = hwnd as HWND;
    // Before 22621 the attribute does not exist; only `None` gets here, and there is nothing to undo.
    if b == Backdrop::None && !build.is_some_and(|n| n >= MIN_BUILD) {
        return Ok(Outcome::Applied);
    }
    let ty = dwm_type(b);
    // SAFETY: `ty` is a live i32 and the size passed is its size.
    let hr = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&ty as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        )
    };
    hresult("DwmSetWindowAttribute(SYSTEMBACKDROP_TYPE)", hr)?;
    if b == Backdrop::None {
        // Frame margins and the accent policy are left exactly as they are.
        return Ok(Outcome::Applied);
    }
    let m = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    // SAFETY: `m` is a valid MARGINS.
    hresult("DwmExtendFrameIntoClientArea", unsafe {
        DwmExtendFrameIntoClientArea(hwnd, &m)
    })?;
    Ok(if disable_accent(hwnd) {
        Outcome::Applied
    } else {
        Outcome::AccentNotDisabled
    })
}

/// Margins back to 0: the frame belongs to the system again.
pub(super) fn reset_frame(hwnd: isize) -> io::Result<()> {
    if hwnd == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "null window handle",
        ));
    }
    let m = MARGINS {
        cxLeftWidth: 0,
        cxRightWidth: 0,
        cyTopHeight: 0,
        cyBottomHeight: 0,
    };
    // SAFETY: `m` is a valid MARGINS.
    hresult("DwmExtendFrameIntoClientArea", unsafe {
        DwmExtendFrameIntoClientArea(hwnd as HWND, &m)
    })
}

/// gpui's `Transparent` leaves an accent policy on the window that hides the DWM material.
/// The function is undocumented. Returns whether it was found and reported success.
fn disable_accent(hwnd: HWND) -> bool {
    // SAFETY: user32 is always loaded in a GUI process; the symbol is cast to its known signature.
    unsafe {
        let user32 = GetModuleHandleW(w!("user32.dll"));
        if user32.is_null() {
            return false;
        }
        let Some(f) = GetProcAddress(user32, c"SetWindowCompositionAttribute".as_ptr().cast())
        else {
            return false;
        };
        let f: SetWindowCompositionAttribute = std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            SetWindowCompositionAttribute,
        >(f);
        let mut policy = AccentPolicy {
            state: ACCENT_DISABLED,
            flags: 0,
            gradient_color: 0,
            animation_id: 0,
        };
        let mut data = CompositionAttribData {
            attrib: WCA_ACCENT_POLICY,
            data: (&mut policy as *mut AccentPolicy).cast(),
            size: std::mem::size_of::<AccentPolicy>(),
        };
        f(hwnd, &mut data) != 0
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CW_USEDEFAULT, CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW,
    };

    /// A real top-level window that is never shown.
    struct Hidden(HWND);

    impl Hidden {
        fn new() -> Self {
            // SAFETY: the predefined STATIC class needs no window procedure; no ShowWindow, so
            // nothing appears on screen.
            let h = unsafe {
                CreateWindowExW(
                    0,
                    w!("STATIC"),
                    w!("nekoterm backdrop test"),
                    WS_OVERLAPPEDWINDOW,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    200,
                    100,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    GetModuleHandleW(std::ptr::null()),
                    std::ptr::null(),
                )
            };
            assert!(!h.is_null(), "CreateWindowExW failed");
            Hidden(h)
        }
        fn id(&self) -> isize {
            self.0 as isize
        }
        fn backdrop_type(&self) -> i32 {
            let mut v: i32 = -1;
            // SAFETY: valid window and a 4-byte out buffer.
            let hr = unsafe {
                DwmGetWindowAttribute(
                    self.0,
                    DWMWA_SYSTEMBACKDROP_TYPE,
                    (&mut v as *mut i32).cast(),
                    4,
                )
            };
            assert!(hr >= 0, "DwmGetWindowAttribute 0x{:08X}", hr as u32);
            v
        }
    }

    impl Drop for Hidden {
        fn drop(&mut self) {
            // SAFETY: the window was created by this thread.
            unsafe { DestroyWindow(self.0) };
        }
    }

    /// True (after printing SKIPPED) when this OS has no system backdrop attribute.
    fn skip_old_os() -> bool {
        let old = !os_build().is_some_and(|n| n >= MIN_BUILD);
        if old {
            println!("SKIPPED: needs build {MIN_BUILD}");
        }
        old
    }

    #[test]
    fn this_machine_supports_every_backdrop() {
        if skip_old_os() {
            return;
        }
        for b in [
            Backdrop::None,
            Backdrop::Mica,
            Backdrop::MicaAlt,
            Backdrop::Acrylic,
        ] {
            assert!(super::super::supported(b).is_ok(), "{b:?}");
        }
    }

    #[test]
    fn apply_sets_each_type_and_none_restores() {
        if skip_old_os() {
            return;
        }
        let w = Hidden::new();
        for (b, want) in [
            (Backdrop::Mica, 2),
            (Backdrop::Acrylic, 3),
            (Backdrop::MicaAlt, 4),
            (Backdrop::None, 1),
            (Backdrop::Mica, 2),
            (Backdrop::None, 1),
        ] {
            let out = super::super::apply(w.id(), b).unwrap();
            // user32 has the accent function on every build that gets here.
            assert_eq!(out, Outcome::Applied, "{b:?}");
            assert_eq!(w.backdrop_type(), want, "{b:?}");
        }
    }

    #[test]
    fn none_leaves_margins_alone() {
        // `None` must not call DwmExtendFrameIntoClientArea: applying it to a window that never
        // had a material still succeeds and reads back DWMSBT_NONE.
        if skip_old_os() {
            return;
        }
        let w = Hidden::new();
        assert_eq!(
            super::super::apply(w.id(), Backdrop::None).unwrap(),
            Outcome::Applied
        );
        assert_eq!(w.backdrop_type(), 1);
    }

    #[test]
    fn bad_handles_are_errors_not_panics() {
        assert_eq!(
            super::super::apply(0, Backdrop::Mica).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(super::super::apply(0x7fff_fff1, Backdrop::Mica).is_err());
    }
}
