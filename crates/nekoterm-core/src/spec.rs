//! Spawn options for a local PTY session.

use std::ffi::OsString;
use std::path::PathBuf;

/// Everything needed to start a local shell on a PTY.
pub struct SpawnSpec {
    pub exec: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// The complete child environment (it is cleared before these are applied).
    pub env: Vec<(OsString, OsString)>,
    pub cols: u16,
    pub rows: u16,
}

/// The user's default shell program: `$SHELL` (else `/bin/bash`) on Unix; on Windows
/// PowerShell 7, Windows PowerShell or cmd, whichever exists first.
pub fn default_shell() -> String {
    crate::shell::default_profile().exec
}

/// Environment variable holding the optional AI API key. It is for the AI panel only: local
/// shells, ProxyCommand children and external MCP servers must not inherit it.
pub const AI_API_KEY_ENV: &str = "NEKOTERM_AI_API_KEY";

/// Every variable that holds a NekoTerm secret and so must not reach any child process. The one
/// list behind [`scrub_terminal_env`] and [`crate::platform::child_command`]; add a new secret
/// variable here.
pub const APP_SECRET_ENV_VARS: &[&str] = &[AI_API_KEY_ENV];

/// Exact names of variables a parent terminal or multiplexer sets to describe
/// itself. A shell started by NekoTerm must not inherit them: they would make
/// programs believe they run inside tmux, kitty, a VTE terminal, ...
const TERMINAL_IDENTITY_VARS: &[&str] = &[
    "TERM",
    "COLORTERM",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "TERM_FEATURES",
    "TERM_PRODUCT",
    "TERMINFO",
    "WINDOWID",
    "VTE_VERSION",
    "GNOME_TERMINAL_SCREEN",
    "GNOME_TERMINAL_SERVICE",
    "XTERM_VERSION",
    "XTERM_LOCALE",
    "XTERM_SHELL",
    "DOMTERM",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "WT_SESSION",
    "WT_PROFILE_ID",
    "LINES",
    "COLUMNS",
];

/// Name prefixes of terminal-specific variable families.
const TERMINAL_IDENTITY_PREFIXES: &[&str] = &[
    "KITTY_",
    "WEZTERM_",
    "ALACRITTY_",
    "GHOSTTY_",
    "KONSOLE_",
    "TERMINATOR_",
    "TILIX_",
    "ITERM_",
    "WARP_",
];

/// Remove the variables that identify the terminal NekoTerm was started from.
/// Names are compared case-insensitively on Windows (where `term_program` and
/// `TERM_PROGRAM` are the same variable) and exactly elsewhere.
pub fn scrub_terminal_env(env: &mut Vec<(OsString, OsString)>) {
    scrub_terminal_env_with(env, cfg!(windows));
}

/// [`scrub_terminal_env`] with the name comparison given, so both are tested on Linux.
pub fn scrub_terminal_env_with(env: &mut Vec<(OsString, OsString)>, case_insensitive: bool) {
    env.retain(|(k, _)| {
        let Some(k) = k.to_str() else { return true };
        let up;
        let k = if case_insensitive {
            up = k.to_uppercase();
            up.as_str()
        } else {
            k
        };
        !(APP_SECRET_ENV_VARS.contains(&k)
            || TERMINAL_IDENTITY_VARS.contains(&k)
            || TERMINAL_IDENTITY_PREFIXES.iter().any(|p| k.starts_with(p)))
    });
}

impl SpawnSpec {
    /// An interactive shell in the user's home directory. The current
    /// environment is passed on without the variables that identify the
    /// terminal NekoTerm itself runs in; `TERM=xterm-256color`,
    /// `COLORTERM=truecolor` and `TERM_PROGRAM=NekoTerm` are set.
    pub fn default_shell(cols: u16, rows: u16) -> SpawnSpec {
        Self::default_shell_with_env(cols, rows, std::env::vars_os())
    }

    /// [`SpawnSpec::default_shell`] with an explicit parent environment.
    pub fn default_shell_with_env(
        cols: u16,
        rows: u16,
        vars: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> SpawnSpec {
        Self::for_profile_with_env(&crate::shell::default_profile(), cols, rows, vars)
    }

    /// A shell profile (see [`crate::shell::discover`]) with the standard environment.
    pub fn for_profile(profile: &crate::shell::ShellProfile, cols: u16, rows: u16) -> SpawnSpec {
        Self::for_profile_with_env(profile, cols, rows, std::env::vars_os())
    }

    /// [`SpawnSpec::for_profile`] with an explicit parent environment.
    pub fn for_profile_with_env(
        profile: &crate::shell::ShellProfile,
        cols: u16,
        rows: u16,
        vars: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> SpawnSpec {
        let ci = cfg!(windows);
        let mut env: Vec<(OsString, OsString)> = vars.into_iter().collect();
        scrub_terminal_env_with(&mut env, ci);
        env.push(("TERM".into(), "xterm-256color".into()));
        env.push(("COLORTERM".into(), "truecolor".into()));
        env.push(("TERM_PROGRAM".into(), "NekoTerm".into()));
        env.push((
            "TERM_PROGRAM_VERSION".into(),
            env!("CARGO_PKG_VERSION").into(),
        ));
        // The one home rule (`platform::home_from_pairs`), applied to the explicit environment, not the process's own.
        let cwd = crate::platform::home_from_pairs(&env, cfg!(windows));
        SpawnSpec {
            exec: profile.exec.clone(),
            args: profile.args.clone(),
            cwd,
            env,
            cols,
            rows,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[&str]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|k| (OsString::from(k), OsString::from("v")))
            .collect()
    }

    fn names(e: &[(OsString, OsString)]) -> Vec<String> {
        e.iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn scrub_is_exact_on_unix_and_case_insensitive_on_windows() {
        let input = [
            "Term_Program",
            "TERM_PROGRAM",
            "kitty_pid",
            "Path",
            "wt_session",
            "MY_VAR",
        ];
        let mut e = env_of(&input);
        scrub_terminal_env_with(&mut e, false);
        assert_eq!(
            names(&e),
            ["Term_Program", "kitty_pid", "Path", "wt_session", "MY_VAR"]
        );
        let mut e = env_of(&input);
        scrub_terminal_env_with(&mut e, true);
        assert_eq!(names(&e), ["Path", "MY_VAR"]);
    }

    #[test]
    fn the_ai_api_key_is_not_passed_to_a_local_shell() {
        let input = ["NEKOTERM_AI_API_KEY", "Nekoterm_Ai_Api_Key", "MY_VAR"];
        let mut e = env_of(&input);
        scrub_terminal_env_with(&mut e, false);
        assert_eq!(names(&e), ["Nekoterm_Ai_Api_Key", "MY_VAR"]);
        let mut e = env_of(&input);
        scrub_terminal_env_with(&mut e, true);
        assert_eq!(names(&e), ["MY_VAR"]);
    }

    #[test]
    fn the_start_directory_follows_the_platform_home_rule() {
        let profile = crate::shell::default_profile();
        let spec = |vars: &[(&str, &str)]| {
            SpawnSpec::for_profile_with_env(
                &profile,
                80,
                24,
                vars.iter()
                    .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                    .collect::<Vec<_>>(),
            )
        };
        let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        assert_eq!(
            spec(&[(home, "/some/home")]).cwd,
            Some(PathBuf::from("/some/home"))
        );
        assert_eq!(
            spec(&[(home, "")]).cwd,
            None,
            "an empty value is no home (and no passwd fallback on Unix)"
        );
        assert_eq!(spec(&[]).cwd, None);
        // The same answer the platform function gives for the same environment.
        let env = [(OsString::from(home), OsString::from("/h"))];
        assert_eq!(
            spec(&[(home, "/h")]).cwd,
            crate::platform::home_from_pairs(&env, cfg!(windows))
        );
    }
}
