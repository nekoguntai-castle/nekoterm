//! The PowerShell shell-integration snippet (`assets/shell-integration/nekoterm.ps1`) run by real
//! `powershell.exe` (Windows PowerShell 5.1) and `pwsh` (PowerShell 7), whichever are installed;
//! a missing one is skipped. The shell's output is fed to the app's own scanner, so what is
//! checked is what the terminal would see: the OSC 7 directory and the OSC 133 marks.
//!
//! The shell is not interactive here (`-NoProfile -Command`), so `prompt` is called by the
//! script, as the host would. The C mark comes from PSReadLine's line reader and is not covered.

use nekoterm_core::shell_integration::{MarkKind, OscScanner, ShellEvent};
use std::process::Command;

const SNIPPET: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/shell-integration/nekoterm.ps1"
);

/// The PowerShell executables that can be started here.
fn shells() -> Vec<&'static str> {
    ["powershell", "pwsh"]
        .into_iter()
        .filter(|exe| {
            Command::new(exe)
                .args(["-NoProfile", "-NonInteractive", "-Command", "exit 0"])
                .output()
                .is_ok_and(|o| o.status.success())
        })
        .collect()
}

/// Run `script` (the snippet's path is in `$env:NT_SNIP`, a directory in `$env:NT_DIR`, the shell
/// itself in `$env:NT_EXE`) and return its stdout.
fn run(exe: &str, term_program: Option<&str>, dir: &std::path::Path, script: &str) -> Vec<u8> {
    let mut c = Command::new(exe);
    c.args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("NT_SNIP", SNIPPET)
        .env("NT_DIR", dir)
        .env("NT_EXE", exe)
        .env_remove("TERM_PROGRAM")
        .env_remove("NEKOTERM_SHELL_INTEGRATION");
    if let Some(t) = term_program {
        c.env("TERM_PROGRAM", t);
    }
    let out = c.output().expect("spawn");
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{exe} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn events(bytes: &[u8]) -> Vec<ShellEvent> {
    // The name the app itself compares with.
    let mut sc = OscScanner::new(nekoterm_core::platform::local_hostname());
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (n, ev) = sc.scan(rest);
        out.extend(ev);
        rest = &rest[n..];
    }
    out
}

fn marks(ev: &[ShellEvent]) -> Vec<(MarkKind, Option<i32>)> {
    ev.iter()
        .filter_map(|e| match e {
            ShellEvent::Mark { kind, exit } => Some((*kind, *exit)),
            _ => None,
        })
        .collect()
}

fn cwds(ev: &[ShellEvent]) -> Vec<String> {
    ev.iter()
        .filter_map(|e| match e {
            ShellEvent::Cwd(w) => Some(w.path.clone()),
            _ => None,
        })
        .collect()
}

/// A directory whose name has a space, a `#` and a non-ASCII letter.
fn dir_with_odd_name() -> (tempfile::TempDir, std::path::PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("a b#c\u{e9}");
    std::fs::create_dir(&d).unwrap();
    (t, d)
}

const START: &str = ". $env:NT_SNIP; ";

#[test]
fn osc7_and_prompt_marks_reach_the_app_scanner() {
    use MarkKind::*;
    for exe in shells() {
        let (_t, d) = dir_with_odd_name();
        // A prompt, a failed cmdlet, a prompt, a native program that exits 3, a prompt, a prompt.
        let script = format!(
            "{START}Set-Location -LiteralPath $env:NT_DIR; \
             [Console]::Out.Write((prompt)); \
             $null = Get-Item -LiteralPath (Join-Path $env:NT_DIR nope) -ErrorAction Ignore; \
             [Console]::Out.Write((prompt)); \
             & $env:NT_EXE -NoProfile -Command 'exit 3'; \
             [Console]::Out.Write((prompt)); \
             [Console]::Out.Write((prompt))"
        );
        let ev = events(&run(exe, Some("NekoTerm"), &d, &script));
        assert_eq!(
            marks(&ev),
            vec![
                (PromptStart, None),
                (CommandStart, None),
                (CommandEnd, Some(1)),
                (PromptStart, None),
                (CommandStart, None),
                (CommandEnd, Some(3)),
                (PromptStart, None),
                (CommandStart, None),
                (CommandEnd, Some(0)),
                (PromptStart, None),
                (CommandStart, None),
            ],
            "{exe}"
        );
        let want = d.to_string_lossy().replace('\\', "/");
        let got = cwds(&ev);
        assert_eq!(got.len(), 4, "{exe}: {got:?}");
        assert!(got.iter().all(|p| *p == want), "{exe}: {got:?} want {want}");
        // The host the snippet wrote is this machine for the app (no "host:" shown).
        assert!(
            ev.iter()
                .all(|e| !matches!(e, ShellEvent::Cwd(w) if w.host.is_some())),
            "{exe}: host not seen as local: {ev:?}"
        );
    }
}

#[test]
fn raw_output_has_the_drive_letter_url_and_percent_encoding() {
    for exe in shells() {
        let (_t, d) = dir_with_odd_name();
        let script =
            format!("{START}Set-Location -LiteralPath $env:NT_DIR; [Console]::Out.Write((prompt))");
        let out = String::from_utf8_lossy(&run(exe, Some("NekoTerm"), &d, &script)).into_owned();
        assert!(out.contains("\x1b]7;file://"), "{exe}: {out:?}");
        assert!(
            out.contains("a%20b%23c%C3%A9"),
            "{exe}: name not encoded like the bash snippet: {out:?}"
        );
        if cfg!(windows) {
            // file://host/C:/dir: one slash before the drive letter, colon kept.
            let url = out.split("\x1b]7;file://").nth(1).unwrap();
            let path = &url[url.find('/').unwrap()..];
            let b = path.as_bytes();
            assert!(
                b[1].is_ascii_alphabetic() && b[2] == b':' && b[3] == b'/',
                "{exe}: {path:?}"
            );
        }
        assert!(out.contains("\x1b]133;A\x07"), "{exe}");
        assert!(out.ends_with("\x1b]133;B\x07"), "{exe}: {out:?}");
    }
}

#[test]
fn a_user_prompt_still_runs_and_sees_the_status_and_the_exit_code() {
    for exe in shells() {
        let (_t, d) = dir_with_odd_name();
        // The user's prompt reports what it saw; it is defined before the snippet is sourced.
        let script = format!(
            "function prompt {{ $ok = $?; \"[user:${{ok}}:${{LASTEXITCODE}}]\" }}; {START}\
             & $env:NT_EXE -NoProfile -Command 'exit 5'; \
             [Console]::Out.Write((prompt)); \
             \"after:${{LASTEXITCODE}}\""
        );
        let out = String::from_utf8_lossy(&run(exe, Some("NekoTerm"), &d, &script)).into_owned();
        assert!(out.contains("[user:False:5]"), "{exe}: {out:?}");
        assert!(
            out.contains("after:5"),
            "{exe}: $LASTEXITCODE changed: {out:?}"
        );
    }
}

#[test]
fn sourcing_twice_wraps_once_and_outside_nekoterm_nothing_happens() {
    for exe in shells() {
        let (_t, d) = dir_with_odd_name();
        let twice = format!("{START}. $env:NT_SNIP; [Console]::Out.Write((prompt))");
        let out = String::from_utf8_lossy(&run(exe, Some("NekoTerm"), &d, &twice)).into_owned();
        assert_eq!(out.matches("\x1b]133;A\x07").count(), 1, "{exe}: {out:?}");
        assert_eq!(out.matches("\x1b]133;B\x07").count(), 1, "{exe}: {out:?}");

        for term in [None, Some("xterm")] {
            let script = ". $env:NT_SNIP; if (Test-Path Function:\\__nekoterm_osc7) { 'defined' } else { 'inert' }";
            let out = run(exe, term, &d, script);
            assert_eq!(
                String::from_utf8_lossy(&out).trim(),
                "inert",
                "{exe} {term:?}"
            );
        }
    }
}

#[test]
fn network_and_non_filesystem_locations_send_no_directory() {
    for exe in shells() {
        let (_t, d) = dir_with_odd_name();
        // Get-Location is replaced by a function that answers with a made-up location.
        for (provider, path) in [
            ("FileSystem", "\\\\srv\\share\\x"),
            ("FileSystem", "//srv/share/x"),
            ("Registry", "HKEY_CURRENT_USER\\Software"),
        ] {
            let script = format!(
                "{START}function Get-Location {{ [pscustomobject]@{{ \
                 Provider = [pscustomobject]@{{ Name = '{provider}' }}; \
                 ProviderPath = '{path}' }} }}; \
                 [Console]::Out.Write((prompt))"
            );
            let out = run(exe, Some("NekoTerm"), &d, &script);
            assert!(
                !String::from_utf8_lossy(&out).contains("]7;"),
                "{exe} {provider} {path}"
            );
        }
    }
}

/// A sample in the snippet's format: the scanner, which needs no shell, gets the same bytes on
/// every platform.
#[test]
fn a_captured_sample_parses() {
    let sample = b"\x1b]133;D;3\x07\x1b]7;file://HOST/C:/Users/u/a%20b%23c%C3%A9\x07\x1b]133;A\x07PS C:\\x> \x1b]133;B\x07";
    let ev = events(sample);
    assert_eq!(cwds(&ev), vec!["C:/Users/u/a b#c\u{e9}".to_string()]);
    assert_eq!(
        marks(&ev),
        vec![
            (MarkKind::CommandEnd, Some(3)),
            (MarkKind::PromptStart, None),
            (MarkKind::CommandStart, None)
        ]
    );
    // A network-style path is refused whatever the shell sent.
    assert!(cwds(&events(b"\x1b]7;file://HOST//srv/share/x\x07")).is_empty());
    assert!(cwds(&events(b"\x1b]7;file://HOST/%5C%5Csrv%5Cshare\x07")).is_empty());
}

#[test]
fn c_is_sent_only_for_a_line_our_prompt_drew_and_a_replaced_prompt_leaves_no_marks() {
    for exe in shells() {
        let (_t, d) = dir_with_odd_name();
        // A stand-in for PSReadLine's line reader exists before the snippet is sourced.
        let script = format!(
            "function PSConsoleHostReadLine {{ 'ls' }}; {START}\
             [Console]::Out.Write((prompt)); \
             $null = PSConsoleHostReadLine; \
             $null = PSConsoleHostReadLine; \
             function global:prompt {{ 'X> ' }}; \
             $null = PSConsoleHostReadLine; \
             [Console]::Out.Write((prompt))"
        );
        let out = String::from_utf8_lossy(&run(exe, Some("NekoTerm"), &d, &script)).into_owned();
        let n = |m: &str| out.matches(m).count();
        assert_eq!(n("\x1b]133;A\x07"), 1, "{exe}: {out:?}");
        assert_eq!(n("\x1b]133;B\x07"), 1, "{exe}: {out:?}");
        assert_eq!(n("\x1b]133;C\x07"), 1, "{exe}: {out:?}");
        assert_eq!(n("\x1b]133;D;"), 0, "{exe}: {out:?}");
        assert!(out.ends_with("X> "), "{exe}: {out:?}");
    }
}

#[test]
fn d_uses_the_native_exit_code_only_when_it_changed() {
    use MarkKind::*;
    for exe in shells() {
        let (_t, d) = dir_with_odd_name();
        let script = format!(
            "{START}[Console]::Out.Write((prompt)); \
             & $env:NT_EXE -NoProfile -Command 'exit 7'; \
             [Console]::Out.Write((prompt)); \
             $null = Get-Item -LiteralPath (Join-Path $env:NT_DIR nope) -ErrorAction Ignore; \
             [Console]::Out.Write((prompt))"
        );
        let ev = events(&run(exe, Some("NekoTerm"), &d, &script));
        let ends: Vec<_> = marks(&ev)
            .into_iter()
            .filter(|(k, _)| *k == CommandEnd)
            .collect();
        // 7 from the program; then a failed cmdlet is 1, not the stale 7.
        assert_eq!(
            ends,
            vec![(CommandEnd, Some(7)), (CommandEnd, Some(1))],
            "{exe}"
        );
    }
}

#[test]
fn an_empty_prompt_falls_back_to_the_default_one() {
    for exe in shells() {
        let (_t, d) = dir_with_odd_name();
        let script = format!(
            "function prompt {{ '' }}; {START}Set-Location -LiteralPath $env:NT_DIR; \
             [Console]::Out.Write((prompt))"
        );
        let out = String::from_utf8_lossy(&run(exe, Some("NekoTerm"), &d, &script)).into_owned();
        assert!(
            out.contains("PS ") && out.contains("> \x1b]133;B"),
            "{exe}: {out:?}"
        );
    }
}

#[test]
fn the_snippet_has_no_top_level_return() {
    let s = std::fs::read_to_string(SNIPPET).unwrap();
    assert!(
        s.lines().all(|l| !l.starts_with("return")),
        "a top-level return would end a profile early"
    );
}

#[test]
fn a_nested_prompt_sends_no_marks() {
    // Review of the rc.4 polish: a nested prompt (a breakpoint, Wait-Debugger) sent A and B, so the
    // terminal saw the shell at its prompt while the outer command still ran, and closing the pane
    // did not ask. A nested prompt now draws its text with no marks: the outer command's C stays
    // the last mark. ($NestedPromptLevel is set by hand here; the host sets it in a real one.)
    use MarkKind::*;
    for exe in shells() {
        let (_t, d) = dir_with_odd_name();
        let script = format!(
            "{START}Set-Location -LiteralPath $env:NT_DIR; \
             [Console]::Out.Write((prompt)); \
             $NestedPromptLevel = 1; \
             [Console]::Out.Write((prompt)); \
             $NestedPromptLevel = 0; \
             [Console]::Out.Write((prompt))"
        );
        let out = run(exe, Some("NekoTerm"), &d, &script);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(
            text.contains(">> "),
            "{exe}: the nested prompt's text: {text:?}"
        );
        assert_eq!(
            marks(&events(&out)),
            vec![
                (PromptStart, None),
                (CommandStart, None),
                (CommandEnd, Some(0)),
                (PromptStart, None),
                (CommandStart, None),
            ],
            "{exe}"
        );
    }
}
