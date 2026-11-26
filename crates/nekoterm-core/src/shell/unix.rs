//! Unix shell discovery: `$SHELL`, else `/bin/bash`.

use super::{ShellKind, ShellProfile};

pub(super) fn fallback_profile() -> ShellProfile {
    profile("/bin/bash".into())
}

fn profile(exec: String) -> ShellProfile {
    let name = exec
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("shell")
        .to_string();
    ShellProfile {
        id: "shell".into(),
        name,
        exec,
        args: Vec::new(),
        kind: ShellKind::Posix,
    }
}

pub(super) fn discover() -> Vec<ShellProfile> {
    match std::env::var("SHELL") {
        Ok(s) if !s.trim().is_empty() => vec![profile(s)],
        _ => vec![fallback_profile()],
    }
}

pub(super) fn default_profile() -> ShellProfile {
    discover()
        .into_iter()
        .next()
        .unwrap_or_else(fallback_profile)
}
