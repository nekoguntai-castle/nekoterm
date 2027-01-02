//! A command-line argument that is not valid Unicode (Explorer "Open in NekoTerm here" on a
//! folder name with an unpaired surrogate, a non-UTF-8 `--dir` on Linux) must be refused with a
//! message and exit code 2, not panic inside `std::env::args()`.
//!
//! Note: CI `test` skips compiling `nekoterm --tests` (via `scripts/ci/compile-unit-tests.sh`,
//! which fails if any additional file is added under `crates/nekoterm/tests/`) and instead runs
//! the equivalent check against the GUI binary inside `.forgejo/workflows/ci.yml` (`build`). Keep
//! that check in sync if assertions here change.

use std::ffi::OsString;
use std::process::Command;

#[cfg(windows)]
fn non_unicode() -> OsString {
    use std::os::windows::ffi::OsStringExt;
    // "a", a lone high surrogate, "b".
    OsString::from_wide(&[0x61, 0xD800, 0x62])
}

#[cfg(unix)]
fn non_unicode() -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(vec![b'a', 0xFF, b'b'])
}

#[test]
fn a_non_unicode_argument_is_refused_with_exit_code_2() {
    let out = Command::new(env!("CARGO_BIN_EXE_nekoterm"))
        .arg("--dir")
        .arg(non_unicode())
        .output()
        .expect("run nekoterm");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("not valid Unicode"), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
}
