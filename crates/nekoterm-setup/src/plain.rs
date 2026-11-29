//! Plain words for system errors that would otherwise reach the screen as "Access is denied. (os error 5)".
//! The real error stays in the log. Portable and unit-tested.

#![cfg_attr(not(windows), allow(dead_code))]

use std::io::ErrorKind;

/// A short phrase for a file that cannot be moved or deleted: no numbers, no system text.
pub fn file_problem(kind: ErrorKind, raw: Option<i32>) -> String {
    // 5 access denied, 32 sharing violation, 33 lock violation: another program has the file open (or it is protected).
    match (kind, raw) {
        (_, Some(5 | 32 | 33)) | (ErrorKind::PermissionDenied, _) => {
            "it is in use by another program or cannot be changed".into()
        }
        (ErrorKind::NotFound, _) | (_, Some(2 | 3)) => "it is missing".into(),
        _ => "it could not be changed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Error;

    #[test]
    fn file_problems_are_plain_words_without_codes() {
        let cases = [
            Error::from_raw_os_error(5),    // access denied
            Error::from_raw_os_error(32),   // sharing violation
            Error::from_raw_os_error(33),   // lock violation
            Error::from_raw_os_error(2),    // not found
            Error::from_raw_os_error(1117), // anything else
            Error::from(ErrorKind::PermissionDenied),
            Error::other("custom"),
        ];
        for e in cases {
            let t = file_problem(e.kind(), e.raw_os_error());
            assert!(!t.chars().any(|c| c.is_ascii_digit()), "{t:?}");
            let l = t.to_lowercase();
            for bad in ["os error", "code", "denied", "0x", "{", "("] {
                assert!(!l.contains(bad), "{bad:?} in {t:?}");
            }
            assert!(t.len() > 10, "{t:?}");
        }
        // The two causes people can act on are told apart.
        assert!(file_problem(ErrorKind::PermissionDenied, Some(5)).contains("in use"));
        assert!(file_problem(ErrorKind::NotFound, Some(2)).contains("missing"));
    }
}
