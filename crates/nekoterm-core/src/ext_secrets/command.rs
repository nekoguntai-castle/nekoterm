//! Finding a manager's program and running it: absolute search folders only, a scrubbed
//! environment, bounded and wiped output.

use super::{Cancel, LookupError, Manager, Runtime, clean_detail};
use crate::tool_io::run::{self, Limits, RunError};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use zeroize::Zeroizing;

const MAX_STDOUT: usize = 64 * 1024;
const MAX_STDERR: usize = 4 * 1024;

/// Secret variables of the managers, and the program each belongs to. Children of
/// other tools never see them.
const TOOL_SECRETS: &[(&str, Option<Manager>)] = &[
    ("BW_SESSION", Some(Manager::Bitwarden)),
    ("BW_PASSWORD", Some(Manager::Bitwarden)),
    ("BW_CLIENTSECRET", Some(Manager::Bitwarden)),
    ("OP_SERVICE_ACCOUNT_TOKEN", Some(Manager::OnePassword)),
    ("OP_CONNECT_TOKEN", Some(Manager::OnePassword)),
    // Vault is spoken to over HTTP: no child gets its token.
    ("VAULT_TOKEN", None),
];
/// `op signin` names these after the account.
const OP_SESSION_PREFIX: &str = "OP_SESSION_";

/// Windows variable names are case-insensitive.
pub(super) fn env_name_is(name: &OsStr, wanted: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case(wanted)
    } else {
        name == wanted
    }
}

fn op_session_name(name: &OsStr) -> bool {
    name.to_string_lossy()
        .to_ascii_uppercase()
        .starts_with(OP_SESSION_PREFIX)
}

/// The values of secret variables in NekoTerm's environment, to be removed from messages.
fn env_secrets(rt: &Runtime) -> Vec<Zeroizing<String>> {
    rt.env
        .iter()
        .chain(&rt.child_env)
        .filter(|(name, _)| {
            op_session_name(name) || TOOL_SECRETS.iter().any(|(n, _)| env_name_is(name, n))
        })
        .filter_map(|(_, value)| value.to_str())
        .map(|v| Zeroizing::new(v.to_string()))
        .collect()
}

/// The absolute folders of `PATH` (never the current folder), then the usual install folders
/// that an app started from the desktop does not have.
pub(super) fn search_path(path: Option<OsString>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path
        .iter()
        .flat_map(std::env::split_paths)
        .filter(|d| d.is_absolute())
        .collect();
    for extra in os::EXTRA_DIRS {
        let extra = PathBuf::from(extra);
        if !dirs.contains(&extra) {
            dirs.push(extra);
        }
    }
    dirs
}

pub(super) fn find_program(rt: &Runtime, name: &str) -> Result<PathBuf, LookupError> {
    let dirs = || rt.path.iter().filter(|d| d.is_absolute());
    if let Some(found) = dirs()
        .map(|d| d.join(os::file_name(name)))
        .find(|p| os::is_program(p))
    {
        return Ok(found);
    }
    let batch = dirs().any(|d| {
        os::BATCH_SUFFIXES
            .iter()
            .any(|s| d.join(format!("{name}{s}")).is_file())
    });
    Err(if batch {
        LookupError::Unsupported(format!(
            "only a batch file was found for {name}; NekoTerm runs {name}.exe only, because \
             arguments to batch files are not safe"
        ))
    } else {
        LookupError::ToolNotFound(format!("{name} is not installed or not on PATH"))
    })
}

/// One run of a manager's program.
pub(super) struct Tool<'a> {
    pub rt: &'a Runtime,
    pub manager: Manager,
    pub cancel: &'a Cancel,
    pub program: &'static str,
    pub args: Vec<OsString>,
    /// Variables set for this child, after the inherited secrets were removed.
    pub set_env: Vec<(&'static str, OsString)>,
    /// Keep the inherited secret variables that belong to this tool.
    pub keep_own_secrets: bool,
    pub stdin: Option<Zeroizing<Vec<u8>>>,
    /// Secrets that must not appear in a message, besides those in the environment.
    pub secrets: Vec<&'a str>,
}

/// A run that ended by itself.
pub(super) struct Finished {
    pub success: bool,
    pub stdout: Zeroizing<Vec<u8>>,
    /// Stderr in lower case, for telling errors apart only: never shown. Empty after success,
    /// as is `detail`.
    pub said: Zeroizing<String>,
    /// Stderr made safe to show: cleaned and free of secrets.
    pub detail: String,
}

impl<'a> Tool<'a> {
    pub fn new(
        rt: &'a Runtime,
        manager: Manager,
        program: &'static str,
        cancel: &'a Cancel,
    ) -> Self {
        Self {
            rt,
            manager,
            cancel,
            program,
            args: Vec::new(),
            set_env: Vec::new(),
            keep_own_secrets: true,
            stdin: None,
            secrets: Vec::new(),
        }
    }

    pub fn args<S: AsRef<OsStr>>(mut self, args: impl IntoIterator<Item = S>) -> Self {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
        self
    }

    fn command(&self, program: &Path) -> Command {
        let mut command = crate::platform::child_command(program);
        command.args(&self.args);
        for (name, value) in &self.rt.child_env {
            command.env(name, value);
        }
        for name in crate::spec::APP_SECRET_ENV_VARS {
            command.env_remove(name);
        }
        let kept = |owner: Option<Manager>| self.keep_own_secrets && owner == Some(self.manager);
        for (name, owner) in TOOL_SECRETS {
            if !kept(*owner) {
                command.env_remove(name);
            }
        }
        if !kept(Some(Manager::OnePassword)) {
            for (name, _) in self.rt.env.iter().chain(&self.rt.child_env) {
                if op_session_name(name) {
                    command.env_remove(name);
                }
            }
        }
        // The tools are often scripts that need their own helpers (gpg, node).
        if let Ok(path) = std::env::join_paths(&self.rt.path) {
            command.env("PATH", path);
        }
        for (name, value) in &self.set_env {
            command.env(name, value);
        }
        os::hide_window(&mut command);
        command
    }

    pub fn run(mut self) -> Result<Finished, LookupError> {
        let program = find_program(self.rt, self.program)?;
        let command = self.command(&program);
        let limits = Limits {
            stdout: MAX_STDOUT,
            stderr: MAX_STDERR,
            timeout: self.rt.timeout_for(self.manager),
            cancel: Some(self.cancel),
            kill_tree: true,
            thread_name: "ext-secret",
        };
        let out = run::run(command, self.stdin.take(), &limits).map_err(|e| match e {
            RunError::NotFound => {
                LookupError::ToolNotFound(format!("{} could not be started", self.program))
            }
            RunError::TimedOut => LookupError::TimedOut(self.manager),
            RunError::Cancelled => LookupError::Cancelled,
            RunError::TooLarge => LookupError::TooLarge(self.manager),
            other => LookupError::Failed(format!(
                "{} could not be run: {}",
                self.program,
                clean_detail(&other.to_string(), &[])
            )),
        })?;

        let success = out.status.success();
        let mut detail = String::new();
        let mut said = Zeroizing::new(String::new());
        if !success {
            let from_env = env_secrets(self.rt);
            let mut secrets: Vec<&str> = self.secrets.clone();
            secrets.extend(from_env.iter().map(|s| s.as_str()));
            // A failing tool may still have printed the value.
            if let Ok(printed) = std::str::from_utf8(&out.stdout) {
                secrets.push(printed);
            }
            let mut err: &[u8] = &out.stderr;
            if err.len() >= MAX_STDERR {
                // A secret cut in two by the cap would not be recognised.
                let longest = secrets.iter().map(|s| s.len()).max().unwrap_or(0);
                err = &err[..err.len().saturating_sub(longest)];
            }
            let text = Zeroizing::new(String::from_utf8_lossy(err).into_owned());
            detail = clean_detail(&text, &secrets);
            // From the raw text: removing a password such as "entry" would change the meaning.
            said = Zeroizing::new(text.trim().to_ascii_lowercase());
        }
        Ok(Finished {
            success,
            stdout: out.stdout,
            said,
            detail,
        })
    }

    /// `program --version`, for a probe.
    pub fn version(self) -> Result<String, LookupError> {
        let program = self.program;
        let out = self.args(["--version"]).run()?;
        if !out.success {
            return Err(failed(program, &out.detail));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text
            .lines()
            .find(|l| l.chars().any(|c| c.is_ascii_digit()))
            .unwrap_or_default();
        let line = line.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let line = clean_detail(line, &[]);
        Ok(format!("{program} found: {line}"))
    }
}

pub(super) fn failed(program: &str, detail: &str) -> LookupError {
    LookupError::Failed(if detail.is_empty() {
        format!("{program} failed without saying why")
    } else {
        format!("{program} failed: {detail}")
    })
}

/// The output as text, in a wiped buffer.
pub(super) fn text(stdout: &[u8], program: &str) -> Result<Zeroizing<String>, LookupError> {
    std::str::from_utf8(stdout)
        .map(|s| Zeroizing::new(s.to_string()))
        .map_err(|_| LookupError::Failed(format!("the output of {program} is not UTF-8 text")))
}

#[cfg(unix)]
mod os {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    pub const EXTRA_DIRS: &[&str] = &[
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/home/linuxbrew/.linuxbrew/bin",
        "/snap/bin",
    ];
    pub const BATCH_SUFFIXES: &[&str] = &[];

    pub fn file_name(name: &str) -> String {
        name.to_string()
    }

    pub fn is_program(path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    pub fn hide_window(_command: &mut std::process::Command) {}
}

#[cfg(windows)]
mod os {
    use std::os::windows::process::CommandExt;
    use std::path::Path;

    pub const EXTRA_DIRS: &[&str] = &[];
    pub const BATCH_SUFFIXES: &[&str] = &[".cmd", ".bat"];

    pub fn file_name(name: &str) -> String {
        format!("{name}.exe")
    }

    pub fn is_program(path: &Path) -> bool {
        path.is_file()
    }

    pub fn hide_window(command: &mut std::process::Command) {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}
