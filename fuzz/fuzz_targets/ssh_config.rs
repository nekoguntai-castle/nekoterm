//! ssh_config text (the file the user has, and what quick connect resolves aliases against) and
//! the `[user@]host[:port]` target parser. The first byte decides whether `Include` lines are
//! kept (they read real files; kept only against a scratch directory with a self-including
//! file, so the nesting limit is exercised) and only when every pattern is relative to that
//! directory and stays inside it; otherwise they are removed. Checked: no panic, no hang, bounded
//! memory. Regression guards for two fixed findings of scrub 2: a resolved or typed port is never 0
//! (A2-1), and an `Include` of a very large file or a named pipe (both placed in the scratch
//! directory) is skipped, not read (A2-2). `Include` never leaves the scratch directory.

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
        self_check();
        let dir = std::env::temp_dir().join(format!("nt-fuzz-ssh-inc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("conf.d"));
        let _ = std::fs::write(
            dir.join("self.conf"),
            "Include self.conf\nHost loop\n Port 1\n",
        );
        let _ = std::fs::write(dir.join("conf.d/a.conf"), "Host a\n HostName a.example\n");
        // A2-2: a 3 GiB sparse file (reading it whole would pass the 2 GiB memory limit) and a
        // named pipe (reading it would block until the 20 s timeout). Both must be skipped.
        if let Ok(f) = std::fs::File::create(dir.join("big.bin")) {
            let _ = f.set_len(3 << 30);
        }
        let _ = std::process::Command::new("mkfifo")
            .arg(dir.join("fifo"))
            .status();
        dir
    })
}

/// Remove `Include` lines (all of them, or those that leave the scratch directory).
///
/// A line counts as an include line when "include" appears anywhere in it, after dropping a
/// leading BOM (the parser strips one from the start of the text, so `\u{feff}Include /etc/*`
/// is a real include there). That also drops a few harmless lines such as `Host includeme`.
fn keep_includes(text: &str, allow_local: bool) -> String {
    text.lines()
        .filter(|l| {
            let l = l.trim_start_matches('\u{feff}').trim_start();
            // ASCII lowercasing keeps byte offsets, so `pos` indexes `l` too.
            let Some(pos) = l.to_ascii_lowercase().find("include") else {
                return true;
            };
            // The parser also accepts `Include=pattern` and `Include = pattern`, so `=` separates
            // arguments here as well; otherwise `Include=/etc/*` would pass as one relative word.
            let args = l.get(pos + 7..).unwrap_or("");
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

/// Runs once at start: lines that would read outside the scratch directory must be dropped.
fn self_check() {
    for bad in [
        "\u{feff}Include /etc/*",
        "Include=/etc/*",
        "Include = /etc/*",
        "\u{feff}\u{feff} include\t~/x",
        "Include ../x",
    ] {
        assert_eq!(keep_includes(bad, true), "", "{bad:?} must be dropped");
        assert_eq!(keep_includes(bad, false), "", "{bad:?} must be dropped");
    }
    assert_eq!(
        keep_includes("Include conf.d/*.conf", true),
        "Include conf.d/*.conf"
    );
    assert_eq!(keep_includes("Include conf.d/*.conf", false), "");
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
        if let Ok(r) = cfg.resolve(&h.alias, None, None) {
            assert_ne!(r.options.target.port, 0, "resolved port 0 (A2-1)");
        }
    }
    let first = text.split_whitespace().next().unwrap_or("x");
    let _ = cfg.resolve(first, Some("u"), Some(22));
    let _ = parse_target(&text);
    if let Ok((_, _, port)) = parse_target_checked(&text) {
        assert_ne!(port, Some(0), "typed port 0 accepted (A2-1)");
    }
});
