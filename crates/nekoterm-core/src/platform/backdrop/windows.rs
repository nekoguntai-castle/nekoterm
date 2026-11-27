//! Windows backend: DWM system backdrop, frame extension, and gpui's accent policy switched off.

use std::ffi::c_void;
use std::io;

use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows_sys::Win32::UI::Controls::MARGINS;
use windows_sys::w;

use super::{Backdrop, MIN_BUILD};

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

pub(super) fn apply(hwnd: isize, b: Backdrop) -> io::Result<()> {
    if hwnd == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "null window handle",
        ));
    }
    super::check(b, os_build(), true)
        .map_err(|e| io::Error::new(io::ErrorKind::Unsupported, e.reason))?;
    let hwnd = hwnd as HWND;
    let ty = dwm_type(b);
    let margins = if b == Backdrop::None { 0 } else { -1 };
    let m = MARGINS {
        cxLeftWidth: margins,
        cxRightWidth: margins,
        cyTopHeight: margins,
        cyBottomHeight: margins,
    };
    // Before 22621 the attribute does not exist; only `None` gets here, and there is nothing to restore.
    if os_build().is_some_and(|n| n >= MIN_BUILD) {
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
    }
    // SAFETY: `m` is a valid MARGINS.
    hresult("DwmExtendFrameIntoClientArea", unsafe {
        DwmExtendFrameIntoClientArea(hwnd, &m)
    })?;
    if b != Backdrop::None {
        disable_accent(hwnd);
    }
    Ok(())
}

/// gpui's `Transparent` leaves an accent policy on the window that hides the DWM material.
/// The function is undocumented: if it cannot be found, skip (the material may then not show).
fn disable_accent(hwnd: HWND) {
    // SAFETY: loading user32 by name; the returned symbol is cast to the known signature.
    unsafe {
        let user32 = LoadLibraryW(w!("user32.dll"));
        if user32.is_null() {
            return;
        }
        let Some(f) = GetProcAddress(user32, c"SetWindowCompositionAttribute".as_ptr().cast())
        else {
            return;
        };
        let f: SetWindowCompositionAttribute = std::mem::transmute(f);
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
        f(hwnd, &mut data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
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

    #[test]
    fn this_machine_supports_every_backdrop() {
        for b in [
            Backdrop::None,
            Backdrop::Mica,
            Backdrop::MicaAlt,
            Backdrop::Acrylic,
        ] {
            assert!(super::super::supported(b).is_ok(), "{b:?}");
        }
        assert!(os_build().is_some_and(|n| n >= MIN_BUILD));
    }

    #[test]
    fn apply_sets_each_type_and_none_restores() {
        let w = Hidden::new();
        for (b, want) in [
            (Backdrop::Mica, 2),
            (Backdrop::Acrylic, 3),
            (Backdrop::MicaAlt, 4),
            (Backdrop::None, 1),
            (Backdrop::Mica, 2),
            (Backdrop::None, 1),
        ] {
            super::super::apply(w.id(), b).unwrap();
            assert_eq!(w.backdrop_type(), want, "{b:?}");
        }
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
