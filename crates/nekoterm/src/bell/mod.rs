//! Platform-specific audible bell backend (`ui.bell = "audible"`).

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as os;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as os;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod other;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
use other as os;

/// Play the platform's system alert sound for an audible terminal bell where supported.
pub fn ring() {
    os::ring();
}

#[cfg(test)]
mod tests {
    #[test]
    fn ring_is_safe_and_silent_under_test() {
        super::ring();
    }
}
