//! Source scan: tests do not change process-wide state that other tests (running in parallel
//! threads of the same binary) or the code under test read. Each such value is given to the code
//! under test explicitly instead:
//!
//! - `NEKOTERM_SSH_CONFIG`: the code takes the parsed config through a parameter (`resolve_in`,
//!   `prepare_in`, `SshStart::from_args_in`); a test never points the process at a file.
//! - the umask: file-mode tests read it (`platform::umask`) and compute what they expect; nothing
//!   sets it except that reader (set and restored once per process, where /proc cannot tell).
//! - `DBUS_SESSION_BUS_ADDRESS`: a keychain test runs on its private bus in a process of its own
//!   (a file directly in `tests/` with one test, or a child process that gets the address at
//!   spawn), so no other test thread reads the variable while it changes and none reaches the
//!   developer's bus.

use std::path::{Path, PathBuf};

/// Files allowed to set `NEKOTERM_SSH_CONFIG`, each with the reason.
const SSH_CONFIG_ALLOWED: &[(&str, &str)] = &[(
    "nekoterm/src/connect/mapping.rs",
    "an #[ignore]d measurement that is run by hand, alone",
)];

/// Files allowed to call `umask(2)`, each with the reason.
const UMASK_ALLOWED: &[(&str, &str)] = &[(
    "nekoterm-core/src/platform/unix.rs",
    "the production reader: set and restored once per process, where /proc cannot tell",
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

/// Does a `use` item bring libc's or nix's `umask` into scope (`use libc::umask;`,
/// `use libc::{mode_t, umask};`, `use nix::sys::stat::umask;`)?
fn imports_umask(text: &str) -> bool {
    let code: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .flat_map(|l| l.chars().filter(|c| !c.is_whitespace()))
        .collect();
    ["uselibc::", "usenix::sys::stat::"].iter().any(|prefix| {
        code.match_indices(prefix).any(|(i, _)| {
            let rest = &code[i..];
            rest[..rest.find(';').unwrap_or(rest.len())].contains("umask")
        })
    })
}

/// The 1-based lines with an unqualified `umask(` call: not a path (`platform::umask(`), a
/// method or field, a longer name, or the `fn umask(` of a wrapper.
fn bare_umask_calls(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("//") {
            continue;
        }
        for (i, _) in line.match_indices("umask(") {
            let before = &line[..i];
            let qualified = before
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '.'));
            let definition = before
                .trim_end()
                .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                == Some("fn");
            if !qualified && !definition {
                out.push(n + 1);
            }
        }
    }
    out
}

/// What `text` (the file at `rel`, relative to `crates/`) does wrong, one line per site.
fn offenders_in(rel: &str, text: &str) -> Vec<String> {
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
    let umask = [
        String::from("libc::") + "umask(",
        String::from("nix::sys::stat::") + "umask(",
    ];

    let mut offenders = Vec::new();
    if !SSH_CONFIG_ALLOWED.iter().any(|(p, _)| *p == rel) {
        for needle in &ssh_config {
            for n in find(text, needle) {
                offenders.push(format!("{rel}:{n}: NEKOTERM_SSH_CONFIG written by a test"));
            }
        }
    }
    if !UMASK_ALLOWED.iter().any(|(p, _)| *p == rel) {
        let mut lines: Vec<usize> = umask.iter().flat_map(|u| find(text, u)).collect();
        if imports_umask(text) {
            lines.extend(bare_umask_calls(text));
        }
        lines.sort_unstable();
        lines.dedup();
        for n in lines {
            offenders.push(format!("{rel}:{n}: umask changed"));
        }
    }
    // A test binary is a file directly in `<crate>/tests/`; when it has one test, that test is
    // its own process and setting the bus there is safe. A module in `src/` or in a
    // subdirectory of `tests/` shares its binary with other files' tests.
    let own_binary = matches!(rel.split('/').collect::<Vec<_>>()[..], [_, "tests", _]);
    let tests = find(text, "#[test]").len() + find(text, "#[tokio::test").len();
    if !(own_binary && tests == 1) {
        for needle in &dbus {
            for n in find(text, needle) {
                offenders.push(format!(
                    "{rel}:{n}: DBUS_SESSION_BUS_ADDRESS written in a file with {tests} tests"
                ));
            }
        }
    }
    offenders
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
        offenders.extend(offenders_in(&rel, &text));
    }
    assert!(
        offenders.is_empty(),
        "process-wide state changed where other tests can see it; give the code under test the \
         value explicitly instead:\n{}",
        offenders.join("\n")
    );
}

// ---- the scan's own rules -----------------------------------------------------------------------

const BUS_SET: &str = "std::env::set_var(\"DBUS_SESSION_BUS_ADDRESS\", &a);";

#[test]
fn a_single_test_file_directly_in_tests_may_set_the_bus() {
    let text = format!("#[test]\nfn t() {{\n    {BUS_SET}\n}}\n");
    assert_eq!(
        offenders_in("nekoterm-store/tests/keychain_x.rs", &text),
        Vec::<String>::new()
    );
}

#[test]
fn a_single_test_in_src_or_a_test_subdirectory_is_not_its_own_process() {
    let text = format!("#[test]\nfn t() {{\n    {BUS_SET}\n}}\n");
    for rel in [
        "nekoterm-store/src/keychain.rs",
        "nekoterm-store/src/a/b.rs",
        "nekoterm-store/tests/support/bus.rs",
        "nekoterm-store/tests/suite/case.rs",
    ] {
        assert_eq!(offenders_in(rel, &text).len(), 1, "{rel}");
    }
}

#[test]
fn tokio_tests_count_as_tests() {
    let text = format!(
        "#[test]\nfn t() {{\n    {BUS_SET}\n}}\n#[tokio::test(flavor = \"multi_thread\")]\nasync fn u() {{}}\n"
    );
    let found = offenders_in("nekoterm-store/tests/keychain_x.rs", &text);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("with 2 tests"), "{found:?}");
    let text = format!("#[tokio::test]\nasync fn t() {{\n    {BUS_SET}\n}}\n");
    assert_eq!(
        offenders_in("nekoterm-store/tests/keychain_x.rs", &text),
        Vec::<String>::new()
    );
}

#[test]
fn every_way_to_set_the_umask_is_found() {
    let rel = "nekoterm-core/src/x.rs";
    for text in [
        "fn f() { unsafe { libc::umask(0o077) }; }",
        "fn f() { nix::sys::stat::umask(Mode::S_IRWXG); }",
        "use libc::umask;\nfn f() { unsafe { umask(0) }; }",
        "use libc::{mode_t, umask};\nfn f() { unsafe { umask(0) }; }",
        "use nix::sys::stat::umask;\nfn f() { umask(Mode::empty()); }",
    ] {
        assert_eq!(offenders_in(rel, text).len(), 1, "{text}");
    }
}

#[test]
fn reading_the_umask_through_the_platform_wrapper_is_fine() {
    let rel = "nekoterm-core/src/x.rs";
    for text in [
        "fn f() -> u32 { crate::platform::umask() }",
        "pub fn umask() -> u32 { os::umask() }",
        "fn f(run: &Run) -> u32 { run.umask }",
        // A bare `umask(` is libc's only when that is what the file imported.
        "use crate::platform::umask;\nfn f() -> u32 { umask() }",
    ] {
        assert_eq!(offenders_in(rel, text), Vec::<String>::new(), "{text}");
    }
}
