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

/// `text` with every test-only `mod x { ... }` block blanked out (line numbers are kept). A
/// `#[cfg(test)] mod x;` line hides nothing, since its code lives in another file. The end of a
/// block is the next line that is a lone `}` at the module line's indentation (rustfmt style).
fn non_test_part(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        if is_test_cfg(lines[i].trim()) {
            // The item after the attributes.
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim_start().starts_with("#[") {
                j += 1;
            }
            if let Some(item) = lines.get(j) {
                let t = item.trim_start();
                let is_mod = t.starts_with("mod ") || t.starts_with("pub mod ");
                if is_mod && t.trim_end().ends_with('{') {
                    let indent = &item[..item.len() - t.len()];
                    let close = format!("{indent}}}");
                    let end = (j + 1..lines.len())
                        .find(|&k| lines[k].trim_end() == close)
                        .unwrap_or(lines.len() - 1);
                    for _ in i..=end {
                        out.push('\n');
                    }
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push_str(lines[i]);
        out.push('\n');
        i += 1;
    }
    out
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
            if code.contains("Command::new(") || code.contains("Command as ") {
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

/// `#[cfg(test)]`, `#[cfg(all(test, unix))]`, ...: a cfg attribute that needs the `test` token
/// (not a feature such as `test-hooks`).
fn is_test_cfg(line: &str) -> bool {
    line.starts_with("#[cfg(")
        && !line.contains("not(")
        && line
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .any(|w| w == "test")
}

#[test]
fn only_the_test_token_makes_a_cfg_a_test_cfg() {
    for yes in [
        "#[cfg(test)]",
        "#[cfg(all(test, unix))]",
        "#[cfg(all(unix, test))]",
        "#[cfg(any(test, windows))]",
        "#[cfg(all(test, target_os = \"linux\"))]",
    ] {
        assert!(is_test_cfg(yes), "{yes}");
    }
    for no in [
        "#[cfg(feature = \"update-test-hooks\")]",
        "#[cfg(feature = \"test-hooks\")]",
        "#[cfg(not(test))]",
        "#[cfg(unix)]",
    ] {
        assert!(!is_test_cfg(no), "{no}");
    }
}

#[test]
fn code_after_a_test_module_is_still_scanned() {
    let text = "#[cfg(all(test, unix))]\nmod proc_tests {\n    fn t() { Command::new(\"y\"); }\n}\n\nfn later() { Command::new(\"z\"); }\n";
    let part = non_test_part(text);
    assert!(part.contains("\"z\"") && !part.contains("\"y\""));
    assert_eq!(part.lines().count(), text.lines().count());
}

#[test]
fn code_after_a_test_mod_declaration_is_still_scanned() {
    let text = "#[cfg(test)]\nmod mock;\n\nfn later() { Command::new(\"z\"); }\n";
    assert!(non_test_part(text).contains("\"z\""));
}
