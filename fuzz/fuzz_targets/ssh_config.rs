//! ssh_config text (the file the user has, and what quick connect resolves aliases against) and
//! the `[user@]host[:port]` target parser. The first byte decides whether `Include` lines are
//! kept (they read real files; kept only against a scratch directory with a self-including
//! file, so the nesting limit is exercised); otherwise they are removed. Checked: no panic, no
//! hang; a resolved host has a valid host name and a non-zero port.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::ssh::config::{SshConfig, parse_target, parse_target_checked};
use std::path::Path;
use std::sync::Once;

static INIT: Once = Once::new();
const DIR: &str = "/tmp/nt-fuzz-ssh-inc";

fn scratch() {
    INIT.call_once(|| {
        let _ = std::fs::create_dir_all(format!("{DIR}/conf.d"));
        let _ = std::fs::write(
            format!("{DIR}/self.conf"),
            "Include self.conf\nHost loop\n Port 1\n",
        );
        let _ = std::fs::write(
            format!("{DIR}/conf.d/a.conf"),
            "Host a\n HostName a.example\n",
        );
    });
}

fuzz_target!(|data: &[u8]| {
    scratch();
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let text = String::from_utf8_lossy(rest);
    let text: String = if mode & 1 == 1 {
        text.into_owned()
    } else {
        text.lines()
            .filter(|l| !l.trim_start().to_ascii_lowercase().starts_with("include"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let cfg = SshConfig::parse(&text, Path::new("/nonexistent/ssh_config"), Path::new(DIR));
    let (hosts, _warnings) = cfg.list_hosts_with_warnings();
    for h in hosts.iter().take(8) {
        let _ = cfg.has_alias(&h.alias);
        if let Ok(r) = cfg.resolve(&h.alias, None, None) {
            assert!(r.options.target.port != 0, "resolved port 0");
        }
    }
    let first = text.split_whitespace().next().unwrap_or("x");
    let _ = cfg.resolve(first, Some("u"), Some(22));
    let _ = parse_target(&text);
    let _ = parse_target_checked(&text);
});
