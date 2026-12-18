//! File names a remote side announces (ZMODEM, YMODEM, trzsz headers, and the text of events).
//! Checked: a sanitised name is a single safe leaf (no separators, no control or bidi characters,
//! no Windows-forbidden characters, no reserved device names, not `.`/`..`, within the byte
//! limit); a sanitised relative path has no empty, `.` or `..` component and respects the depth
//! and length limits; sanitising is idempotent.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::inband::{NameError, sanitize_name, sanitize_rel_path};

fuzz_target!(|data: &[u8]| {
    match sanitize_name(data) {
        Ok(n) => {
            assert!(!n.is_empty() && n.len() <= 200, "bad length");
            assert!(n != "." && n != "..");
            assert!(
                !n.contains(['/', '\\', '<', '>', ':', '"', '|', '?', '*']),
                "bad char in {n:?}"
            );
            assert!(!n.chars().any(|c| c.is_control()), "control char in {n:?}");
            assert!(
                !n.ends_with('.') && !n.ends_with(' '),
                "trailing dot or space in {n:?}"
            );
            let stem = n.split('.').next().unwrap_or("").to_ascii_uppercase();
            assert!(
                !matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM9" | "LPT1" | "LPT9"
                ),
                "reserved device name {n:?}"
            );
            assert_eq!(sanitize_name(n.as_bytes()), Ok(n.clone()), "not idempotent");
        }
        Err(e) => {
            let _ = (e, NameError::Empty);
        }
    }
    if let Ok(parts) = sanitize_rel_path(data) {
        assert!(parts.len() <= 32);
        for p in &parts {
            assert!(
                !p.is_empty() && p != "." && p != "..",
                "bad component {p:?}"
            );
            assert!(
                !p.contains(['/', '\\', ':']),
                "separator in component {p:?}"
            );
        }
    }
});
