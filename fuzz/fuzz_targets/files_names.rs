//! Names the SFTP server sends, on their way to the screen and the local disk: the download
//! sanitiser and name-collision set in nekoterm-core (Windows rules and Unix rules), and the Files
//! pane's pure display functions (pulled in by path, because the app crate is a GUI binary).
//! Checked: no panic; a sanitised component is a plain name for the rules in force (no control
//! characters, no separators, not `.`/`..`, no reserved device name or trailing dot/space under
//! Windows rules, at most 255 bytes) and sanitising it again changes nothing; a shown name has no
//! control or bidi characters; a claimed name is unique under the collision key.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::ssh::sftp::path::{
    LocalNameRules, NameSet, check_remote_name, fold_key, is_windows_reserved_name, join_local,
    sanitize_component, with_suffix,
};
use std::path::Path;

#[path = "../../crates/nekoterm/src/files/model.rs"]
#[allow(dead_code, unused_imports)]
mod model;

fuzz_target!(|data: &[u8]| {
    let Some((&mode, raw)) = data.split_first() else {
        return;
    };
    let rules = LocalNameRules {
        windows: mode & 1 != 0,
        case_insensitive: mode & 2 != 0,
        unicode_insensitive: mode & 4 != 0,
    };
    let _ = check_remote_name(raw);
    if let Ok(ln) = sanitize_component(raw, rules) {
        let n = &ln.name;
        assert!(
            !n.is_empty() && n.len() <= 255,
            "length {} of {n:?}",
            n.len()
        );
        assert!(n != "." && n != "..", "dot name");
        assert!(!n.contains(['/', '\0']), "separator in {n:?}");
        assert!(!n.chars().any(char::is_control), "control char in {n:?}");
        if rules.windows {
            assert!(
                !n.contains(['<', '>', ':', '"', '\\', '|', '?', '*']),
                "reserved char in {n:?}"
            );
            assert!(!n.ends_with(['.', ' ']), "trailing dot/space in {n:?}");
            assert!(!is_windows_reserved_name(n), "reserved device name {n:?}");
        }
        assert!(
            join_local(Path::new("/dl"), n).is_ok(),
            "join refuses {n:?}"
        );
        let again = sanitize_component(n.as_bytes(), rules).expect("second pass accepts");
        assert_eq!(&again.name, n, "not idempotent");
        let mut set = NameSet::new();
        let (a, _) = set.claim(n, rules);
        let (b, _) = set.claim(n, rules);
        assert_ne!(
            fold_key(&a, rules),
            fold_key(&b, rules),
            "claim returned a duplicate"
        );
        assert!(
            with_suffix(n, 12345).len() <= 255 + 8,
            "suffix grew the name"
        );
    }
    // The Files pane: how a server's name or path is drawn and copied.
    let s = model::safe_name(raw);
    assert!(
        !s.text.chars().any(|c| c.is_control()),
        "control char drawn: {:?}",
        s.text
    );
    assert!(
        !s.text
            .chars()
            .any(|c| matches!(c as u32, 0x202A..=0x202E | 0x2066..=0x2069)),
        "bidi override drawn: {:?}",
        s.text
    );
    let _ = model::safe_text(raw);
    let (copy, real) = model::copyable_path(raw);
    if real {
        assert_eq!(copy.as_bytes(), raw, "copy says real but differs");
    }
    let _ = model::path_text(raw);
    let _ = model::breadcrumbs(raw);
    if let Ok(t) = std::str::from_utf8(raw) {
        let _ = model::check_new_name(t);
    }
});
