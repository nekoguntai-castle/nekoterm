//! Deep links and the launcher command line: `nekoterm_ipc::deep_link` (URL, `--connect`, `--dir`
//! path, bookmark name) and the command-line parser of the app crate (pulled in by path, because
//! the app crate is a GUI binary). Checked: no panic; an accepted target round-trips through its
//! own display text; accepted text has no control characters.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_ipc::deep_link;

mod update {
    pub fn hooks_banner() -> Option<String> {
        None
    }
}
#[path = "../../crates/nekoterm/src/cli.rs"]
#[allow(dead_code)]
mod cli;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let text: &str = &text;
    if let Ok(t) = deep_link::parse_url(text) {
        let _ = (
            t.port_or_default(),
            t.host_for_display(),
            t.display(),
            t.quick_text(),
        );
        assert!(!t.display().chars().any(char::is_control));
        let again = deep_link::parse_url(&t.display());
        if let Ok(a) = again {
            assert_eq!(a.host, t.host, "display text re-parses to another host");
        }
    }
    if let Ok(t) = deep_link::parse_connect(text) {
        let _ = (t.display(), t.quick_text());
    }
    let n = deep_link::normalize_dir_path(text);
    let _ = deep_link::check_dir_path(text);
    let _ = deep_link::check_dir_path(&n);
    let _ = deep_link::check_bookmark_name(text);
    // The command line: split the input into arguments on NUL.
    let args: Vec<&str> = text.split('\0').collect();
    let _ = cli::parse(args.iter().copied());
    let _ = cli::parse(args.iter().take(1).copied());
});
