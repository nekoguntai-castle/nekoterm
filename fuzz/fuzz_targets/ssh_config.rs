//! ssh_config text (the file the user has, and what quick connect resolves aliases against) and
//! the `[user@]host[:port]` target parser. The first byte decides whether `Include` lines are
//! kept (they read real files; kept only against a scratch directory with a self-including
//! file, so the nesting limit is exercised) and only when every pattern is relative to that
//! directory and stays inside it; otherwise they are removed. Checked: no panic, no hang, bounded
//! memory. Two known findings are avoided on purpose: a resolved port of 0 is not asserted (A2-1), and
//! `Include` never leaves the scratch directory (A2-2: unbounded read of any file a glob matches).

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::ssh::config::{SshConfig, parse_target, parse_target_checked};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// The scratch directory: one per process under the system temp directory. The target writes
/// nothing outside it, and `keep_includes` keeps every `Include` inside it.
fn scratch() -> &'static Path {
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("nt-fuzz-ssh-inc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("conf.d"));
        let _ = std::fs::write(
            dir.join("self.conf"),
            "Include self.conf\nHost loop\n Port 1\n",
        );
        let _ = std::fs::write(dir.join("conf.d/a.conf"), "Host a\n HostName a.example\n");
        dir
    })
}

/// Remove `Include` lines (all of them, or those that leave the scratch directory).
fn keep_includes(text: &str, allow_local: bool) -> String {
    text.lines()
        .filter(|l| {
            let l = l.trim_start();
            if !l.to_ascii_lowercase().starts_with("include") {
                return true;
            }
            // The parser also accepts `Include=pattern` and `Include = pattern`, so `=` separates
            // arguments here as well; otherwise `Include=/etc/*` would pass as one relative word.
            let args = l.get(7..).unwrap_or("");
            allow_local
                && args
                    .split(|c: char| c.is_whitespace() || c == '=')
                    .filter(|a| !a.is_empty())
                    .all(|a| {
                        !a.starts_with(['/', '~', '"', '\''])
                            && !a.contains(['\\', '$', '"'])
                            && !a.contains("..")
                    })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fuzz_target!(|data: &[u8]| {
    let dir = scratch();
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let text = String::from_utf8_lossy(rest);
    let text: String = if mode & 1 == 1 {
        keep_includes(&text, true)
    } else {
        keep_includes(&text, false)
    };
    let cfg = SshConfig::parse(&text, Path::new("/nonexistent/ssh_config"), dir);
    let (hosts, _warnings) = cfg.list_hosts_with_warnings();
    for h in hosts.iter().take(8) {
        let _ = cfg.has_alias(&h.alias);
        let _ = cfg.resolve(&h.alias, None, None);
    }
    let first = text.split_whitespace().next().unwrap_or("x");
    let _ = cfg.resolve(first, Some("u"), Some(22));
    let _ = parse_target(&text);
    let _ = parse_target_checked(&text);
});
