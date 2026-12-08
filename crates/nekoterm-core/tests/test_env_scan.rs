//! Source scan: tests do not change process-wide state that other tests (running in parallel
//! threads of the same binary) or the code under test read. Each such value is given to the code
//! under test explicitly instead:
//!
//! - `NEKOTERM_SSH_CONFIG`: the code takes the parsed config through a parameter (`resolve_in`,
//!   `prepare_in`, `SshStart::from_args_in`); a test never points the process at a file.
//! - the umask: file-mode tests read it (`platform::umask`) and compute what they expect; nothing
//!   sets it except that reader (set and restored at once, under a lock, where /proc cannot tell).
//! - `DBUS_SESSION_BUS_ADDRESS`: a keychain test runs on its private bus in a process of its own
//!   (a test binary with one test, or a child process that gets the address at spawn), so no
//!   other test thread reads the variable while it changes and none reaches the developer's bus.

use std::path::{Path, PathBuf};

/// Files allowed to set `NEKOTERM_SSH_CONFIG`, each with the reason.
const SSH_CONFIG_ALLOWED: &[(&str, &str)] = &[(
    "nekoterm/src/connect/mapping.rs",
    "an #[ignore]d measurement that is run by hand, alone",
)];

/// Files allowed to call `umask(2)`, each with the reason.
const UMASK_ALLOWED: &[(&str, &str)] = &[(
    "nekoterm-core/src/platform/unix.rs",
    "the production reader: set and restored at once, under a lock, where /proc cannot tell",
)];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The 1-based lines where `needle` starts in `text`, ignoring all whitespace (a call that
/// rustfmt split over lines still matches) and comment lines.
fn find(text: &str, needle: &str) -> Vec<usize> {
    let mut chars = String::new();
    let mut line_of = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        for c in line.chars().filter(|c| !c.is_whitespace()) {
            chars.push(c);
            line_of.push(n + 1);
        }
    }
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = chars[from..].find(needle) {
        // `chars` is ASCII where it matters; map the byte offset to a char index.
        let at = chars[..from + i].chars().count();
        out.push(line_of[at]);
        from += i + needle.len();
    }
    out
}

#[test]
fn tests_do_not_change_process_wide_state_others_read() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir");
    let mut files = Vec::new();
    for krate in std::fs::read_dir(crates).expect("crates") {
        let krate = krate.expect("crate").path();
        for sub in ["src", "tests"] {
            let p = krate.join(sub);
            if p.is_dir() {
                rust_files(&p, &mut files);
            }
        }
    }
    assert!(files.len() > 50, "scan found only {} files", files.len());

    let ssh_config: [String; 2] = ["set_var", "remove_var"].map(|f| {
        let mut s = String::from(f);
        s.push_str("(\"NEKOTERM_SSH_CONFIG\"");
        s
    });
    let dbus: [String; 2] = ["set_var", "remove_var"].map(|f| {
        let mut s = String::from(f);
        s.push_str("(\"DBUS_SESSION_BUS_ADDRESS\"");
        s
    });
    let umask = String::from("libc::") + "umask(";

    let mut offenders = Vec::new();
    for file in files {
        let rel = file
            .strip_prefix(crates)
            .expect("under crates")
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        if rel == "nekoterm-core/tests/test_env_scan.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read");
        if !SSH_CONFIG_ALLOWED.iter().any(|(p, _)| *p == rel) {
            for needle in &ssh_config {
                for n in find(&text, needle) {
                    offenders.push(format!("{rel}:{n}: NEKOTERM_SSH_CONFIG written by a test"));
                }
            }
        }
        if !UMASK_ALLOWED.iter().any(|(p, _)| *p == rel) {
            for n in find(&text, &umask) {
                offenders.push(format!("{rel}:{n}: umask changed"));
            }
        }
        // A binary with one test is that test's own process: setting the bus there is safe.
        let tests = find(&text, "#[test]").len();
        if tests != 1 {
            for needle in &dbus {
                for n in find(&text, needle) {
                    offenders.push(format!(
                        "{rel}:{n}: DBUS_SESSION_BUS_ADDRESS written in a file with {tests} tests"
                    ));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "process-wide state changed where other tests can see it; give the code under test the \
         value explicitly instead:\n{}",
        offenders.join("\n")
    );
}
