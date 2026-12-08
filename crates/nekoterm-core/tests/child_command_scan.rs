//! Source scan: every child process in non-test code starts from `platform::child_command`, which
//! removes the NekoTerm secret variables (`spec::APP_SECRET_ENV_VARS`) from the child's
//! environment. A bare `Command::new(` anywhere else is how the AI API key once leaked to
//! discovery probes, container probes and updaters.

use std::path::{Path, PathBuf};

/// Files allowed to call `Command::new(`, each with the reason.
const ALLOWED: &[(&str, &str)] = &[
    ("nekoterm-core/src/platform/mod.rs", "the helper itself"),
    (
        "nekoterm-setup/src/install.rs",
        "the installer does not depend on nekoterm-core; the app that starts it already scrubbed \
         its environment through child_command, and it holds no secrets itself",
    ),
    (
        "nekoterm/build.rs",
        "a build script running git at compile time, not part of the app",
    ),
];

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

/// The part of `text` before the first `#[cfg(test)]` that is followed by a `mod` item at column 0.
fn non_test_part(text: &str) -> &str {
    let mut offset = 0;
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if is_test_cfg(line.trim_end()) {
            let mut look = lines.clone();
            for next in look.by_ref() {
                if next.trim_start().starts_with("#[") {
                    continue;
                }
                if next.starts_with("mod ") || next.starts_with("pub mod ") {
                    return &text[..offset];
                }
                break;
            }
        }
        offset += line.len();
    }
    text
}

#[test]
fn child_processes_start_from_child_command() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir");
    let mut files = Vec::new();
    for krate in std::fs::read_dir(crates).expect("crates") {
        let krate = krate.expect("crate").path();
        for sub in ["src", "build.rs"] {
            let p = krate.join(sub);
            if p.is_dir() {
                rust_files(&p, &mut files);
            } else if p.is_file() {
                files.push(p);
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
        let name = file
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        if name == "tests.rs"
            || name.ends_with("_tests.rs")
            || ALLOWED.iter().any(|(p, _)| *p == rel)
        {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read");
        for (n, line) in non_test_part(&text).lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") {
                continue;
            }
            if code.contains("Command::new(") {
                offenders.push(format!("{rel}:{}: {}", n + 1, code));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "start child processes with nekoterm_core::platform::child_command (it strips app secrets), \
         or add the file to ALLOWED with a reason:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn the_scan_finds_a_bare_command_before_the_test_module_only() {
    let text = "fn a() { Command::new(\"x\"); }\n#[cfg(test)]\nmod tests {\n fn t() { Command::new(\"y\"); }\n}\n";
    let part = non_test_part(text);
    assert!(part.contains("\"x\"") && !part.contains("\"y\""));
}

/// `#[cfg(test)]`, `#[cfg(all(test, unix))]`, ...: a cfg attribute that needs `test`.
fn is_test_cfg(line: &str) -> bool {
    line.starts_with("#[cfg(") && line.contains("test") && !line.contains("not(")
}
