//! Which shells can a new local tab start? One seam: `unix.rs` (`$SHELL`) and
//! `windows.rs` (PowerShell 7, Windows PowerShell, cmd, WSL distributions, Git
//! Bash) provide [`discover`]; the rules that can be pure (candidate paths,
//! decoding the UTF-16 output of `wsl.exe -l -q`) live here, take their inputs as
//! parameters, and are unit-tested on Linux.

/// What kind of shell a profile is (the UI can pick icons or default arguments from it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    /// A POSIX-style shell (`$SHELL`, Git Bash).
    Posix,
    PowerShell,
    /// Windows PowerShell 5.1 (`powershell.exe`), as opposed to PowerShell 7+.
    WindowsPowerShell,
    Cmd,
    /// A WSL distribution, started with `wsl.exe -d <name>`.
    Wsl,
}

/// A startable shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellProfile {
    /// Stable identifier (`pwsh`, `powershell`, `cmd`, `wsl:Ubuntu`, `gitbash`, `shell`).
    pub id: String,
    /// Name for menus and tab titles.
    pub name: String,
    /// The program (a full path when we found one, else a bare name for the PATH).
    pub exec: String,
    pub args: Vec<String>,
    pub kind: ShellKind,
}

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

/// Every shell found on this machine, best default first.
pub fn discover() -> Vec<ShellProfile> {
    os::discover()
}

/// The shell a new tab starts by default (does not run `wsl.exe`, so it is cheap).
pub fn default_profile() -> ShellProfile {
    os::default_profile()
}

// ------------------------------------------------------- pure, shared rules

/// Run `cmd` (stdin closed, stderr discarded) and return its stdout when it exits with
/// success. Everything, the wait for the process **and** the read of its output, is under one
/// `timeout`: a grandchild that inherited the pipe and outlives the process, or a process that
/// hangs, makes this return `None` after `timeout` (the reader thread is then left to end by
/// itself and the process is killed). Process creation is serialised with the PTY's.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn run_capture(mut cmd: Command, timeout: Duration) -> Option<Vec<u8>> {
    use std::io::Read;
    let start = Instant::now();
    let mut child = {
        let _spawning = crate::platform::spawn_lock();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?
    };
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("capture-read".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
    if spawned.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    // Same deadline for the output: do not join a reader that a stray grandchild keeps alive.
    let out = rx
        .recv_timeout(timeout.saturating_sub(start.elapsed()))
        .ok()?;
    status.success().then_some(out)
}

/// Decode the bytes `wsl.exe` prints: UTF-16LE (with or without a BOM), which is what
/// `wsl.exe -l -q` writes even when redirected. Odd trailing bytes are dropped. Falls
/// back to UTF-8 (lossy) when the data does not look like UTF-16 (no NUL bytes), as
/// newer WSL builds can honour `WSL_UTF8=1`.
pub fn decode_wsl_output(bytes: &[u8]) -> String {
    if !bytes.contains(&0) {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let bytes = bytes.strip_prefix(&[0xFF, 0xFE]).unwrap_or(bytes);
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&units)
}

/// A distribution name we are willing to put on a command line: non-empty, no
/// control characters, no leading `-` (it would be read as a `wsl.exe` option) and a
/// sane length.
fn valid_distro_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && !n.starts_with('-')
        && !n.chars().any(|c| c.is_control() || c == '"')
}

/// The one argument list that opens WSL distribution `name`, for the shell list and for
/// discovery alike: the distribution starts in its home directory.
pub fn wsl_args(name: &str) -> Vec<String> {
    vec!["-d".into(), name.to_string(), "--cd".into(), "~".into()]
}

/// Distribution names from the text of `wsl.exe -l -q`: one per line, blank lines and
/// a stray BOM / carriage returns removed, names that are not safe to pass on dropped.
/// Docker's helper distributions are left out (they are not interactive shells).
pub fn parse_wsl_list(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let name = line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\0');
        if !valid_distro_name(name) || name.starts_with("docker-desktop") {
            continue;
        }
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// Unix shells, from `$SHELL`, the text of `/etc/shells`, an executable-file predicate, and
/// a canonicalization hook. `$SHELL` (or `/bin/bash` / `/bin/sh` when unset) comes first; valid
/// shells from `/etc/shells` follow without duplicates (including symlink duplicates like
/// `/bin/bash` vs `/usr/bin/bash`, keeping the first path encountered).
pub fn discover_unix_with(
    shell_env: Option<&str>,
    etc_shells: Option<&str>,
    is_exec: &dyn Fn(&str) -> bool,
    canonical: &dyn Fn(&str) -> Option<std::path::PathBuf>,
) -> Vec<ShellProfile> {
    let mut out: Vec<ShellProfile> = Vec::new();
    let make = |id: String, exec: String| -> ShellProfile {
        let name = exec
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("shell")
            .to_string();
        ShellProfile {
            id,
            name,
            exec,
            args: Vec::new(),
            kind: ShellKind::Posix,
        }
    };
    let primary = shell_env
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(str::to_string)
        .unwrap_or_else(|| {
            if is_exec("/bin/bash") {
                "/bin/bash".to_string()
            } else if is_exec("/bin/sh") {
                "/bin/sh".to_string()
            } else {
                "/bin/bash".to_string()
            }
        });
    let mut seen_canon: std::collections::HashSet<std::path::PathBuf> =
        std::collections::HashSet::new();
    if let Some(c) = canonical(&primary) {
        seen_canon.insert(c);
    }
    out.push(make("shell".into(), primary));
    if let Some(text) = etc_shells {
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty()
                || line.starts_with('#')
                || !line.starts_with('/')
                || line.chars().any(char::is_control)
            {
                continue;
            }
            let base = line.rsplit('/').next().unwrap_or("");
            if base.is_empty()
                || matches!(
                    base,
                    "nologin" | "false" | "true" | "sync" | "halt" | "shutdown"
                )
            {
                continue;
            }
            if !is_exec(line) || out.iter().any(|p| p.exec == line) {
                continue;
            }
            if let Some(c) = canonical(line)
                && !seen_canon.insert(c)
            {
                continue;
            }
            out.push(make(format!("unix:{line}"), line.to_string()));
        }
    }
    out
}

/// Windows shells, from an injected environment and file-existence test and the raw
/// output of `wsl.exe -l -q` (None when WSL is absent or failed). Order = default
/// preference: PowerShell 7, Windows PowerShell, cmd, WSL distributions, Git Bash.
/// `env` looks a variable up case-insensitively (as Windows does).
pub fn discover_windows_with(
    env: &dyn Fn(&str) -> Option<String>,
    is_file: &dyn Fn(&str) -> bool,
    wsl_output: Option<&[u8]>,
) -> Vec<ShellProfile> {
    let join = |base: &str, rest: &str| format!("{}\\{}", base.trim_end_matches(['\\', '/']), rest);
    let var = |n: &str| env(n).filter(|v| !v.is_empty());
    let mut out: Vec<ShellProfile> = Vec::new();
    let mut push = |id: &str, name: &str, exec: String, args: Vec<String>, kind: ShellKind| {
        if !out.iter().any(|p| p.id == id) {
            out.push(ShellProfile {
                id: id.into(),
                name: name.into(),
                exec,
                args,
                kind,
            });
        }
    };

    // PowerShell 7: MSI/zip install, then the Store (WindowsApps alias), then PATH.
    let mut pwsh: Vec<String> = Vec::new();
    for pf in [
        "ProgramFiles",
        "ProgramW6432",
        "ProgramFiles(Arm)",
        "ProgramFiles(x86)",
    ] {
        if let Some(p) = var(pf) {
            pwsh.push(join(&p, r"PowerShell\7\pwsh.exe"));
        }
    }
    if let Some(l) = var("LOCALAPPDATA") {
        pwsh.push(join(&l, r"Microsoft\WindowsApps\pwsh.exe"));
        pwsh.push(join(&l, r"Microsoft\PowerShell\pwsh.exe"));
    }
    if let Some(path) = var("PATH") {
        let ext = var("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
        pwsh.extend(crate::pty::win_cmdline::exec_candidates(
            "pwsh", &path, &ext,
        ));
    }
    if let Some(found) = pwsh.into_iter().find(|p| is_file(p)) {
        push(
            "pwsh",
            "PowerShell",
            found,
            vec!["-NoLogo".into()],
            ShellKind::PowerShell,
        );
    }

    let sysroot = var("SystemRoot")
        .or_else(|| var("windir"))
        .unwrap_or_else(|| r"C:\Windows".into());
    let winps = join(&sysroot, r"System32\WindowsPowerShell\v1.0\powershell.exe");
    if is_file(&winps) {
        push(
            "powershell",
            "Windows PowerShell",
            winps,
            vec!["-NoLogo".into()],
            ShellKind::WindowsPowerShell,
        );
    }

    let comspec = var("ComSpec")
        .filter(|c| is_file(c))
        .unwrap_or_else(|| join(&sysroot, r"System32\cmd.exe"));
    push("cmd", "Command Prompt", comspec, Vec::new(), ShellKind::Cmd);

    let wsl_exe = join(&sysroot, r"System32\wsl.exe");
    if let Some(bytes) = wsl_output {
        for d in parse_wsl_list(&decode_wsl_output(bytes)) {
            push(
                &format!("wsl:{d}"),
                &format!("{d} (WSL)"),
                wsl_exe.clone(),
                wsl_args(&d),
                ShellKind::Wsl,
            );
        }
    }

    let mut git: Vec<String> = Vec::new();
    for pf in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(p) = var(pf) {
            git.push(join(&p, r"Git\bin\bash.exe"));
        }
    }
    if let Some(l) = var("LOCALAPPDATA") {
        git.push(join(&l, r"Programs\Git\bin\bash.exe"));
    }
    if let Some(found) = git.into_iter().find(|p| is_file(p)) {
        push(
            "gitbash",
            "Git Bash",
            found,
            vec!["--login".into(), "-i".into()],
            ShellKind::Posix,
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16le(s: &str, bom: bool) -> Vec<u8> {
        let mut v = Vec::new();
        if bom {
            v.extend([0xFF, 0xFE]);
        }
        for u in s.encode_utf16() {
            v.extend(u.to_le_bytes());
        }
        v
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        c
    }

    #[cfg(unix)]
    #[test]
    fn run_capture_returns_the_output_of_a_successful_command() {
        assert_eq!(
            run_capture(sh("printf hi"), Duration::from_secs(5)).as_deref(),
            Some(&b"hi"[..])
        );
        assert_eq!(
            run_capture(sh("exit 3"), Duration::from_secs(5)),
            None,
            "a failing command gives nothing"
        );
        assert_eq!(
            run_capture(Command::new("/nonexistent/x"), Duration::from_secs(5)),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_capture_gives_up_on_a_hanging_process() {
        let t0 = Instant::now();
        assert_eq!(run_capture(sh("sleep 5"), Duration::from_millis(300)), None);
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn run_capture_does_not_wait_forever_for_a_grandchild_that_holds_the_pipe() {
        // W12: the process exits at once, but a background child keeps its stdout open for 5 s.
        let t0 = Instant::now();
        assert_eq!(
            run_capture(sh("sleep 5 & echo hi"), Duration::from_millis(300)),
            None
        );
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "the reader join is under the same deadline: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn wsl_output_is_utf16le() {
        let text = "Ubuntu-22.04\r\ndebian\r\n\r\n";
        assert_eq!(decode_wsl_output(&utf16le(text, false)), text);
        assert_eq!(decode_wsl_output(&utf16le(text, true)), text);
        assert_eq!(
            decode_wsl_output(b"Ubuntu\ndebian\n"),
            "Ubuntu\ndebian\n",
            "plain UTF-8 passes through"
        );
        // an odd trailing byte is dropped, not a panic
        let mut odd = utf16le("ab", false);
        odd.push(0x41);
        assert_eq!(decode_wsl_output(&odd), "ab");
        assert_eq!(decode_wsl_output(&[]), "");
        // non-ASCII distro names and surrogate pairs survive
        assert_eq!(
            decode_wsl_output(&utf16le("Dëbian-\u{1F427}", false)),
            "Dëbian-\u{1F427}"
        );
    }

    #[test]
    fn wsl_list_parsing_drops_junk() {
        let t = "\u{feff}Ubuntu\r\n  Debian  \r\n\r\ndocker-desktop\r\ndocker-desktop-data\r\n-oBad\r\nUbuntu\r\nwith\"quote\r\n\u{1b}[0mx\r\n";
        assert_eq!(parse_wsl_list(t), vec!["Ubuntu", "Debian"]);
        assert!(parse_wsl_list("").is_empty());
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let v: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |n: &str| {
            v.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v.clone())
        }
    }

    #[cfg(feature = "discovery")]
    #[test]
    fn wsl_profile_and_discovered_wsl_host_build_the_same_argv() {
        use crate::host_discovery::{HostConnect, local_spawn_spec, local_vm};
        let env = env_of(&[("SystemRoot", r"C:\Windows")]);
        let wsl = utf16le("Ubuntu\r\n", true);
        let profile = discover_windows_with(&env, &|_| false, Some(&wsl))
            .into_iter()
            .find(|p| p.id == "wsl:Ubuntu")
            .unwrap();
        let verbose = utf16le(
            "  NAME      STATE           VERSION\r\n* Ubuntu    Running         2\r\n",
            true,
        );
        let hosts = local_vm::parse_wsl_verbose(&verbose);
        let HostConnect::LocalPty { program, args } = &hosts[0].connect else {
            panic!("a WSL host is a local pty connect");
        };
        assert_eq!(program, "wsl.exe");
        assert_eq!(&profile.args, args);
        // What discovery builds is what the spawn allow-list accepts.
        assert!(local_spawn_spec(&hosts[0].connect, 80, 24).is_ok());
        assert_eq!(args, &wsl_args("Ubuntu"));
    }

    #[test]
    fn windows_discovery_order_and_paths() {
        let env = env_of(&[
            ("programfiles", r"C:\Program Files"),
            ("LocalAppData", r"C:\Users\me\AppData\Local"),
            ("SystemRoot", r"C:\Windows"),
            ("ComSpec", r"C:\Windows\system32\cmd.exe"),
            ("Path", r"C:\Windows\System32;C:\Tools"),
        ]);
        let files = [
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            r"C:\Windows\system32\cmd.exe",
            r"C:\Program Files\Git\bin\bash.exe",
        ];
        let is_file = |p: &str| files.contains(&p);
        let wsl = utf16le("Ubuntu\r\nDebian\r\n", true);
        let got = discover_windows_with(&env, &is_file, Some(&wsl));
        let ids: Vec<&str> = got.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "pwsh",
                "powershell",
                "cmd",
                "wsl:Ubuntu",
                "wsl:Debian",
                "gitbash"
            ]
        );
        assert_eq!(got[0].exec, r"C:\Program Files\PowerShell\7\pwsh.exe");
        assert_eq!(got[2].exec, r"C:\Windows\system32\cmd.exe");
        assert_eq!(got[3].args, ["-d", "Ubuntu", "--cd", "~"]);
        assert_eq!(got[3].exec, r"C:\Windows\System32\wsl.exe");
        assert_eq!(got[5].args, ["--login", "-i"]);
    }

    #[test]
    fn windows_discovery_finds_the_store_alias_and_path_entries() {
        let env = env_of(&[
            ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
            ("PATH", r"C:\Tools"),
        ]);
        let alias = r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\pwsh.exe";
        let got = discover_windows_with(&env, &|p| p == alias, None);
        assert_eq!(got[0].exec, alias);
        // The file system is case-insensitive on Windows, PATHEXT entries are upper case.
        let got = discover_windows_with(
            &env,
            &|p| p.eq_ignore_ascii_case(r"C:\Tools\pwsh.exe"),
            None,
        );
        assert_eq!(got[0].exec, r"C:\Tools\pwsh.EXE");
    }

    #[test]
    fn windows_discovery_ignores_relative_path_entries() {
        // W11: a relative PATH entry would let a file in the working directory pose as PowerShell 7.
        let env = env_of(&[("PATH", r".;tools;C:\Tools")]);
        let planted = [
            r".\pwsh.EXE",
            r"tools\pwsh.EXE",
            r".\pwsh.exe",
            r"tools\pwsh.exe",
        ];
        assert!(
            discover_windows_with(&env, &|p| planted.contains(&p), None)
                .iter()
                .all(|p| p.id == "cmd")
        );
        let got = discover_windows_with(
            &env,
            &|p| p.eq_ignore_ascii_case(r"C:\Tools\pwsh.exe"),
            None,
        );
        assert_eq!(got[0].id, "pwsh");
    }

    #[test]
    fn windows_discovery_always_offers_cmd() {
        let got = discover_windows_with(&env_of(&[]), &|_| false, None);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "cmd");
        assert_eq!(got[0].exec, r"C:\Windows\System32\cmd.exe");
    }

    #[test]
    fn unix_discovery_reads_shell_and_etc_shells_and_deduplicates() {
        let etc = "\
# List of acceptable shells
/bin/sh
/bin/bash
/bin/zsh
/usr/sbin/nologin
/bin/false
relative/sh
/bad\x07path
/opt/missing/fish
/bin/zsh
";
        let execs = ["/bin/sh", "/bin/bash", "/bin/zsh", "/usr/sbin/nologin"];
        let got = discover_unix_with(
            Some("/bin/zsh"),
            Some(etc),
            &|p| execs.contains(&p),
            &|_| None,
        );
        let execs_out: Vec<&str> = got.iter().map(|p| p.exec.as_str()).collect();
        assert_eq!(execs_out, ["/bin/zsh", "/bin/sh", "/bin/bash"]);
        assert_eq!(got[0].id, "shell");
        assert_eq!(got[0].name, "zsh");
        assert_eq!(got[1].id, "unix:/bin/sh");
        assert_eq!(got[2].id, "unix:/bin/bash");
        assert!(got.iter().all(|p| p.kind == ShellKind::Posix));

        // Missing $SHELL and /etc/shells falls back to /bin/bash or /bin/sh.
        let fallback = discover_unix_with(None, None, &|p| p == "/bin/sh", &|_| None);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].exec, "/bin/sh");
    }

    #[test]
    fn unix_discovery_deduplicates_symlinked_paths_like_bin_and_usr_bin() {
        let etc = "\
/usr/bin/bash
/bin/bash
/bin/zsh
/usr/bin/zsh
/usr/bin/fish
";
        let canonical = |p: &str| -> Option<std::path::PathBuf> {
            match p {
                "/bin/bash" | "/usr/bin/bash" => Some(std::path::PathBuf::from("/usr/bin/bash")),
                "/bin/zsh" | "/usr/bin/zsh" => Some(std::path::PathBuf::from("/usr/bin/zsh")),
                other => Some(std::path::PathBuf::from(other)),
            }
        };
        let got = discover_unix_with(Some("/bin/bash"), Some(etc), &|_| true, &canonical);
        let execs_out: Vec<&str> = got.iter().map(|p| p.exec.as_str()).collect();
        assert_eq!(execs_out, ["/bin/bash", "/bin/zsh", "/usr/bin/fish"]);
        assert_eq!(got[0].id, "shell");
    }

    #[cfg(unix)]
    #[test]
    fn unix_discovery_tolerates_non_utf8_comments_in_etc_shells() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("shells");
        let mut bytes = b"# non-utf8 comment: \xff\xfe\xfd\n/bin/sh\n/bin/zsh\n".to_vec();
        std::fs::write(&path, &bytes).expect("write shells");

        let text = unix::read_etc_shells(&path).expect("read_etc_shells");
        let got = discover_unix_with(
            Some("/bin/sh"),
            Some(&text),
            &|p| matches!(p, "/bin/sh" | "/bin/zsh"),
            &|_| None,
        );
        let execs_out: Vec<&str> = got.iter().map(|p| p.exec.as_str()).collect();
        assert_eq!(execs_out, ["/bin/sh", "/bin/zsh"]);

        // Bounded at 64 KiB: a line placed past 64 KiB is ignored.
        bytes.resize(64 * 1024, b' ');
        bytes.extend_from_slice(b"\n/usr/bin/fish\n");
        std::fs::write(&path, &bytes).expect("write oversized shells");
        let bounded = unix::read_etc_shells(&path).expect("read bounded");
        assert!(bounded.len() <= 64 * 1024 + 16);
        let got_bounded = discover_unix_with(Some("/bin/sh"), Some(&bounded), &|_| true, &|_| None);
        assert!(got_bounded.iter().all(|p| p.exec != "/usr/bin/fish"));
    }
}
