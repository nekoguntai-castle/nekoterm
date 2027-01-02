//! The one place that knows where things live on this OS: home directory,
//! `~/.ssh`, the user name, default `known_hosts` / `ssh_config` paths, tilde
//! expansion, the ssh-agent endpoint, file permissions for secrets, and how a
//! ProxyCommand line is run. Everything else in the crates asks this module
//! instead of reading `$HOME`, `$SHELL`, `$SSH_AUTH_SOCK` or hard-coding `/bin/sh`.
//!
//! The OS-specific bits live in `unix.rs` / `windows.rs`; the rules that can be
//! expressed as pure functions (tilde expansion, agent endpoint choice, cmd.exe
//! command lines) are here and take the OS as a parameter, so Linux unit tests
//! cover the Windows behaviour.
//!
//! # File permissions on Windows (`known_hosts`)
//!
//! On Unix, secret files are created 0600 and their directories 0700. On Windows no mode bits
//! exist, so [`restrict_dir`] / [`restrict_file`] set a protected DACL (inheritance from the
//! parent blocked) with exactly three full-control allow ACEs: the current user, SYSTEM and
//! BUILTIN\Administrators. That is the set the user profile carries and what Win32-OpenSSH
//! accepts. On a directory the ACEs are inheritable, so files created inside carry them. It is
//! applied wherever the path is. [`copy_permissions`] stays a no-op there.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub mod backdrop;
pub mod owned_window;
pub mod tray;
#[cfg(unix)]
mod unix;
pub mod window_vis;
#[cfg(unix)]
use unix as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;
#[cfg(feature = "ssh")]
#[cfg_attr(not(windows), allow(dead_code))]
mod x11_peer;
#[cfg(all(windows, test))]
#[allow(unused_imports)]
pub(crate) use windows::test_support;
#[cfg(all(windows, test))]
pub(crate) use windows::{directory_of_pid, foreground_now, group_now};

/// Keep errors that a UDP socket reports about earlier datagrams from showing up as failed reads: Windows turns an
/// ICMP "port unreachable" into `WSAECONNRESET` on the next one. Nothing to do elsewhere.
#[cfg(feature = "resilient")]
pub(crate) fn quiet_udp(socket: &std::net::UdpSocket) -> std::io::Result<()> {
    os::quiet_udp(socket)
}

/// How this OS names the place it keeps saved passwords for apps, for text shown to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeychainNames {
    /// The store, as a noun phrase that follows "in": "Windows Credential Manager".
    pub store: &'static str,
    /// What protects it, as a noun phrase that follows "by": "your Windows sign-in".
    pub protection: &'static str,
    /// Whether the store may ask the user to unlock it (a desktop keyring can; the Windows and macOS stores open with the login).
    pub may_ask_unlock: bool,
}

/// Whether the app should keep motion down (no fades): the OS's own setting (Windows: Animation
/// effects off, Unix: `GTK_ENABLE_ANIMATIONS=0`), or `NEKOTERM_REDUCE_MOTION` set to anything
/// but empty or `0` (the end-to-end scripts set it, so a screenshot never catches a dialog halfway in).
pub fn reduce_motion() -> bool {
    reduce_motion_from(std::env::var_os("NEKOTERM_REDUCE_MOTION").as_deref())
        || os::system_reduce_motion()
}

/// The environment half of [`reduce_motion`]. Pure.
pub fn reduce_motion_from(env: Option<&std::ffi::OsStr>) -> bool {
    env.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Whether the OS asks for high-contrast chrome and terminal colours: the OS's own setting
/// (Windows: `SPI_GETHIGHCONTRAST`, Unix: `GTK_THEME` containing `HighContrast`), or
/// `NEKOTERM_HIGH_CONTRAST` set to anything but empty or `0`.
pub fn high_contrast() -> bool {
    high_contrast_from(std::env::var_os("NEKOTERM_HIGH_CONTRAST").as_deref())
        || os::system_high_contrast()
}

/// The environment half of [`high_contrast`]. Pure.
pub fn high_contrast_from(env: Option<&std::ffi::OsStr>) -> bool {
    env.is_some_and(|v| !v.is_empty() && v != "0")
}

/// The names of this OS's password store (the one seam for them; the app never matches on the OS).
pub fn keychain_names() -> KeychainNames {
    os::keychain_names()
}

/// The user's home directory, as the OS names it in the environment: `$HOME` on Unix,
/// `%USERPROFILE%` on Windows (then, only there, the profile directory the OS reports).
/// Non-empty or `None`. This is the one home rule: ssh paths, `~`, `%d`, the working
/// directory of a new shell and the directory a PTY is started in all come from here.
///
/// On Unix only the environment counts: a process started with `HOME` empty or unset has no
/// home, and so is isolated from the real `~/.ssh` (the passwd entry is deliberately not
/// consulted; `std::env::home_dir` would do that).
pub fn home_dir() -> Option<PathBuf> {
    home_from(&|n| std::env::var_os(n), cfg!(windows)).or_else(os::home_fallback)
}

/// The home rule over an explicit environment lookup. Pure.
pub fn home_from(lookup: &dyn Fn(&str) -> Option<OsString>, windows: bool) -> Option<PathBuf> {
    let name = if windows { "USERPROFILE" } else { "HOME" };
    lookup(name).filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// [`home_from`] over an explicit list of variables (a `SpawnSpec`'s environment, not the
/// process's own). Names are compared case-insensitively on Windows; the last definition wins.
pub fn home_from_pairs(env: &[(OsString, OsString)], windows: bool) -> Option<PathBuf> {
    home_from(
        &|n| {
            env.iter()
                .rev()
                .find(|(k, _)| {
                    k.to_str().is_some_and(|k| {
                        if windows {
                            k.eq_ignore_ascii_case(n)
                        } else {
                            k == n
                        }
                    })
                })
                .map(|(_, v)| v.clone())
        },
        windows,
    )
}

/// Held around every process creation of ours (the PTY spawn, the ProxyCommand child, the
/// `wsl.exe` probe). On Windows the pseudoconsole duplicates our pipe ends while it is being
/// created; a child another thread creates at that moment could inherit the duplicates and keep
/// the output pipe open after the shell died. Uncontended and cheap elsewhere, so it is taken on
/// every OS. A process started by code outside this crate is not covered.
#[cfg_attr(not(any(windows, feature = "ssh", feature = "mcp")), allow(dead_code))]
pub(crate) fn spawn_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The one way to start a child process. The returned `Command` has every NekoTerm secret
/// variable ([`crate::spec::APP_SECRET_ENV_VARS`]) removed from its environment, so a helper, a
/// probe, an updater or an editor never inherits the AI API key. For a tokio child convert it
/// with `tokio::process::Command::from`. A source scan test fails on any other `Command::new(`
/// in non-test code unless it is listed there with a reason.
pub fn child_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    for name in crate::spec::APP_SECRET_ENV_VARS {
        cmd.env_remove(name);
    }
    cmd
}

/// `~/.ssh`.
pub fn ssh_dir() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".ssh"))
}

/// The user's system locale tag (e.g. `ja_JP.UTF-8` or `en-US`), if reported by the OS.
pub fn system_locale() -> Option<String> {
    os::system_locale()
}

/// The local account name (used for `%u`, `Match localuser`, and as the default SSH user).
pub fn user_name() -> String {
    os::user_name()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "user".into())
}

/// A short description of the operating system for the problem report: the name and version
/// only (never the machine's or the user's name).
pub fn os_description() -> String {
    #[cfg(windows)]
    {
        windows_description(backdrop::os_build())
    }
    #[cfg(target_os = "linux")]
    {
        let pretty = std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|t| pretty_name_from_os_release(&t));
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        linux_description(pretty, kernel)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        std::env::consts::OS.to_string()
    }
}

/// "Windows 11 (build 28000)": Windows 11 is every build from 22000.
pub fn windows_description(build: Option<u32>) -> String {
    match build {
        Some(b) if b >= 22000 => format!("Windows 11 (build {b})"),
        Some(b) => format!("Windows 10 or older (build {b})"),
        None => "Windows (build unknown)".to_string(),
    }
}

/// The `PRETTY_NAME` of an `os-release` file.
pub fn pretty_name_from_os_release(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.strip_prefix("PRETTY_NAME=")?;
        let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
        (!v.is_empty()).then(|| v.to_string())
    })
}

/// "Debian GNU/Linux 13 (trixie), kernel 6.12.1".
pub fn linux_description(pretty: Option<String>, kernel: Option<String>) -> String {
    let name = pretty.unwrap_or_else(|| "Linux".to_string());
    match kernel {
        Some(k) => format!("{name}, kernel {k}"),
        None => name,
    }
}

/// This machine's host name (what a program's OSC 7 report carries as the host of a local path).
/// Empty when it cannot be told.
pub fn local_hostname() -> String {
    os::hostname().unwrap_or_default()
}

/// Play the platform's system alert beep for an audible terminal bell when supported.
pub fn bell() {
    os::bell();
}

/// A directory the operating system says a local process is in. This is the only kind of
/// directory the app starts a shell in (see the rule at the top of `shell_integration`): it is
/// built here, from the OS, and never from text a terminal printed. A reported directory
/// (`shell_integration::WorkingDir`) has no way to become one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsDir(PathBuf);

impl OsDir {
    /// Only code that read the path from the operating system calls this.
    pub fn from_os(path: PathBuf) -> OsDir {
        OsDir(path)
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn into_path(self) -> PathBuf {
        self.0
    }

    /// The directory as text for a title (a name that is not UTF-8 is shown with replacement
    /// characters).
    pub fn text(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

/// What the OS says about the foreground of a local shell's terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Foreground {
    /// The terminal's foreground process group. It changes when another program is started
    /// from the shell (and back when it ends), so it tells which program printed something.
    pub group: u32,
    /// The shell itself is in the foreground: it is at its prompt (or `exec`ed into something).
    pub shell_is_foreground: bool,
    /// The directory of the foreground program: its group's leader, else the shell.
    pub cwd: OsDir,
}

/// The foreground of the local shell `shell_pid`'s terminal, from the OS. Linux (`/proc`), macOS
/// (`libproc`), and Windows (see `win_foreground`) can tell; `None` elsewhere (new tabs and splits
/// then start in the default directory, and a reported directory is shown as it is). The caller
/// makes sure the process is still the one it started (a pid can be reused after it ends). Cheap,
/// and it never touches the directory it names.
pub fn foreground(shell_pid: u32) -> Option<Foreground> {
    os::foreground(shell_pid)
}

/// Is the local shell `shell_pid` itself in its terminal's foreground (at its prompt, or `exec`ed
/// into something)? `None` when the OS cannot say. Unlike [`foreground`] this needs no directory,
/// so it also answers for a PowerShell, whose process directory is not trusted (Windows). What
/// the close question (`close_ask` in the app) uses.
pub fn shell_in_foreground(shell_pid: u32) -> Option<bool> {
    os::shell_in_foreground(shell_pid)
}

/// Do other programs run under the local shell `shell_pid`, apart from what [`foreground`] shows?
/// A background job (`make &`) is in the shell's session but not in the terminal's foreground
/// group, so only a look at the whole session finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionProcs {
    /// Nothing else is alive in the shell's session.
    None,
    /// At least one other live process is.
    Some,
    /// The OS could not say (no `/proc`, an unreadable entry, a system with no such call).
    Unknown,
}

/// See [`SessionProcs`]. Linux reads `/proc`; macOS queries `libproc` (`PROC_TTY_ONLY` /
/// `proc_listchildpids`); Windows has no sessions and counts every live descendant of the shell, on
/// any console (a GUI program, a `Start-Job` worker); elsewhere `Unknown`.
pub fn session_procs(shell_pid: u32) -> SessionProcs {
    os::session_procs(shell_pid)
}

/// Only the foreground process group (one small read), for stamping a report with the program
/// that was in the foreground when it arrived.
pub fn foreground_group(shell_pid: u32) -> Option<u32> {
    os::foreground_group(shell_pid)
}

/// `$NEKOTERM_KNOWN_HOSTS`, else `~/.ssh/known_hosts` (a relative `known_hosts` when there is no home).
pub fn default_known_hosts() -> PathBuf {
    if let Some(p) = std::env::var_os("NEKOTERM_KNOWN_HOSTS").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    ssh_dir().map_or_else(|| PathBuf::from("known_hosts"), |d| d.join("known_hosts"))
}

/// `$NEKOTERM_SSH_CONFIG`, else `~/.ssh/config`.
pub fn default_ssh_config() -> PathBuf {
    if let Some(p) = std::env::var_os("NEKOTERM_SSH_CONFIG").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    ssh_dir().map_or_else(|| PathBuf::from("config"), |d| d.join("config"))
}

/// Expand a leading `~` (`~`, `~/x`, and on Windows also `~\x`) with the home directory.
pub fn expand_tilde(p: &str) -> PathBuf {
    expand_tilde_with(p, home_dir().as_deref(), cfg!(windows))
}

/// [`expand_tilde`] with the home directory and the OS given, for tests.
/// `~user` forms are never expanded.
pub fn expand_tilde_with(p: &str, home: Option<&Path>, windows: bool) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(p);
    };
    let Some(rest) = p.strip_prefix('~') else {
        return PathBuf::from(p);
    };
    if rest.is_empty() {
        return home.to_path_buf();
    }
    let mut chars = rest.chars();
    match chars.next() {
        Some('/') if !windows => home.join(chars.as_str()),
        Some('/' | '\\') if windows => {
            // One separator style for the whole path: `C:\Users\u` + `/.ssh/key` must not
            // become `C:\Users\u\.ssh/key`. Built as text so it also holds when this runs
            // on a host whose `Path::join` does not know `\` (the tests on Linux).
            let home = home.to_string_lossy();
            let tail = chars.as_str().replace('/', "\\");
            let sep = if home.ends_with(['\\', '/']) {
                ""
            } else {
                "\\"
            };
            PathBuf::from(format!("{home}{sep}{tail}"))
        }
        _ => PathBuf::from(p),
    }
}

// ------------------------------------------------------------------ local X server (X11 forwarding)

/// Why the app does not offer X11 forwarding on this platform (`None`: it does; every platform
/// does now). On Windows the local display is a TCP loopback port (`localhost:0` when `DISPLAY` is
/// unset), which has no owner of its own: [`connect_x11_tcp`] refuses a listener that belongs
/// to another user.
pub fn x11_unavailable_reason() -> Option<&'static str> {
    os::x11_unavailable_reason()
}

/// A byte stream to the local X server.
#[cfg(feature = "ssh")]
pub(crate) trait LocalIo:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send
{
}
#[cfg(feature = "ssh")]
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> LocalIo for T {}

/// Connect to the X server of local display `number` that is not named by a host: on Unix the
/// abstract socket (Linux) and `/tmp/.X11-unix/X<number>`; on Windows TCP to `127.0.0.1:6000+number`
/// (an X server application such as VcXsrv or X410 listens there; the listener is owner-checked).
#[cfg(feature = "ssh")]
pub(crate) async fn connect_local_x11(number: u32) -> std::io::Result<Box<dyn LocalIo>> {
    os::connect_local_x11(number).await
}

/// TCP to an X server at `ip:port` with `TCP_NODELAY` set: the one way the engine connects to a
/// TCP display, so no call site can skip the owner check. On Windows, when the server end is on
/// loopback, the process holding it must run as the current user, else a permission denied error
/// (also when the owner cannot be found out). A non-loopback server is the user's explicit choice
/// and is not checked. Unix: plain connect (Unix-socket displays have their own checks; TCP
/// displays keep their behaviour). The caller bounds the call with its own timeout.
#[cfg(feature = "ssh")]
pub(crate) async fn connect_x11_tcp(
    ip: std::net::IpAddr,
    port: u16,
) -> std::io::Result<tokio::net::TcpStream> {
    os::connect_x11_tcp(ip, port).await
}

/// Connect to an X server through a Unix socket named by the display itself (macOS: the XQuartz
/// launchd socket). Windows has no such sockets and returns `Unsupported`.
#[cfg(feature = "ssh")]
pub(crate) async fn connect_x11_socket(path: &Path) -> std::io::Result<Box<dyn LocalIo>> {
    os::connect_x11_socket(path).await
}

/// Open a regular file for reading without blocking on a FIFO or device (uses `O_NONBLOCK` on
/// Unix) and verify post-open via `f.metadata()?.is_file()` that the opened handle is a regular
/// file (preventing open-time TOCTOU swaps to FIFOs, sockets, devices, or directories).
#[cfg(feature = "ssh")]
pub(crate) fn open_regular_readonly(path: &Path) -> std::io::Result<std::fs::File> {
    let f = os::open_nonblocking(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(f)
}

/// Read a small regular file for the X authority machinery: opened without blocking, `fstat`ed
/// (a FIFO, a device or a directory is an error, not a hang), larger than `max` bytes is an error,
/// and read into a buffer allocated at its final size so that no unzeroed copy of the contents is
/// left behind by a reallocation. `Ok(None)`: no such file.
#[cfg(feature = "ssh")]
pub(crate) fn read_small_file(
    path: &Path,
    max: u64,
) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
    use std::io::Read;
    let f = match os::open_nonblocking(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    if meta.len() > max {
        return Err(std::io::Error::other(format!(
            "the file is larger than {max} bytes"
        )));
    }
    // One byte more than the size seen: a file that grew meanwhile is noticed, not reallocated.
    let cap = usize::try_from(meta.len()).unwrap_or(0) + 1;
    let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(cap));
    f.take(cap as u64).read_to_end(&mut buf)?;
    if buf.len() >= cap {
        return Err(std::io::Error::other("the file changed while it was read"));
    }
    Ok(Some(buf))
}

/// The machine's host name, as X authority files name local servers (`family Local` entries).
#[cfg(feature = "ssh")]
pub(crate) fn hostname() -> Option<String> {
    os::hostname().filter(|h| !h.is_empty())
}

/// The display to forward when the options name none: `$DISPLAY`; on Windows, where nothing sets
/// it, `localhost:0` (the usual listening address of an X server application).
#[cfg(feature = "ssh")]
pub(crate) fn default_x11_display() -> Option<String> {
    default_x11_display_from(&|n| std::env::var(n).ok(), cfg!(windows))
}

/// [`default_x11_display`] over an explicit environment and OS. Pure.
#[cfg(feature = "ssh")]
pub(crate) fn default_x11_display_from(
    lookup: &dyn Fn(&str) -> Option<String>,
    windows: bool,
) -> Option<String> {
    lookup("DISPLAY")
        .filter(|d| !d.is_empty())
        .or_else(|| windows.then(|| "localhost:0".to_string()))
}

/// The X authority file: `$XAUTHORITY`, else `~/.Xauthority`.
#[cfg(feature = "ssh")]
pub(crate) fn default_xauthority() -> Option<PathBuf> {
    std::env::var_os("XAUTHORITY")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".Xauthority")))
}

// ------------------------------------------------------------------ ssh-agent

/// The Windows OpenSSH agent's named pipe.
pub const WINDOWS_OPENSSH_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

/// Where to find the ssh-agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEndpoint {
    /// A Unix domain socket path.
    UnixSocket(PathBuf),
    /// A Windows named pipe (`\\.\pipe\...`).
    NamedPipe(PathBuf),
    /// PuTTY's Pageant (Windows only).
    Pageant,
}

/// An agent endpoint and whether the user named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentChoice {
    pub endpoint: AgentEndpoint,
    /// The user chose it (`IdentityAgent`, a bookmark setting, or an `SSH_AUTH_SOCK` that names a
    /// pipe). An explicit choice that fails is an error to report, never silently replaced by
    /// another agent (Pageant); only the built-in default may fall back.
    pub explicit: bool,
}

/// Normalise a Windows named-pipe name: `\\.\pipe\name` in any case, with `/` accepted for `\`
/// (`//./pipe/name`), returned in the `\\.\pipe\...` spelling. Anything else is `None`: in
/// particular `\\server\pipe\name`, which Windows would open on a remote host and so send the
/// user's NTLM credentials to it, `\\?\...` and drive or relative paths. Components `.` / `..`
/// are refused (they would climb out of the pipe namespace), as are empty names, NUL and control
/// characters. Pure, so Linux tests cover it.
pub fn normalize_pipe_name(s: &str) -> Option<String> {
    let n: String = s.chars().map(|c| if c == '/' { '\\' } else { c }).collect();
    const PREFIX: &str = r"\\.\pipe\";
    let head = n.get(..PREFIX.len())?;
    if !head.eq_ignore_ascii_case(PREFIX) {
        return None;
    }
    let rest = &n[PREFIX.len()..];
    if rest.is_empty() || rest.chars().any(char::is_control) {
        return None;
    }
    if rest
        .split('\\')
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return None;
    }
    Some(format!("{PREFIX}{rest}"))
}

/// Quote text we did not write (a config value, an environment variable, a server name) for an
/// error message: at most `max` characters between double quotes (`…` inside the quotes when
/// cut), backslashes shown as they are. Escaped, as `\"`, `\n`, `\u{1b}`: the quote itself,
/// control characters, whitespace other than a plain space, and the hidden layout characters of
/// [`crate::stream::text::is_hidden_char`] (bidi, zero-width, tag characters, ...), so the text
/// cannot inject terminal sequences or reorder the line. Escaped exactly once: do not pass the
/// result to `{:?}`.
///
/// Accepted ambiguity: because a backslash is not doubled, a value that ends in a backslash
/// shows it right before the closing quote (`"C:\dir\"`, which reads like an escaped quote),
/// and a literal `\n` typed by the user looks like an escaped line feed.
pub fn quote_untrusted(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max) + 4);
    out.push('"');
    let mut chars = s.chars();
    for c in chars.by_ref().take(max) {
        if c == '"' {
            out.push_str("\\\"");
        } else if c.is_control()
            || (c.is_whitespace() && c != ' ')
            || crate::stream::text::is_hidden_char(c)
        {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    if chars.next().is_some() {
        out.push('\u{2026}');
    }
    out.push('"');
    out
}

/// Choose the agent endpoint. `explicit` is `Endpoint::agent_socket` (ssh_config
/// `IdentityAgent` after token expansion, or the caller), `env_sock` is `$SSH_AUTH_SOCK`.
///
/// * Unix: explicit, else `SSH_AUTH_SOCK`, else none.
/// * Windows: explicit is `pageant` (any case) or a pipe name accepted by
///   [`normalize_pipe_name`]; anything else is an **error** (a UNC path would leak credentials).
///   Without an explicit choice, `SSH_AUTH_SOCK` is used when it names a pipe (an error when it
///   looks like a UNC path, ignored when it is a Unix-style path from Git Bash or Cygwin, whose
///   sockets a native process cannot reach), else the OpenSSH agent pipe, which is the only
///   endpoint that is not explicit.
pub fn agent_choice_with(
    explicit: Option<&Path>,
    env_sock: Option<OsString>,
    windows: bool,
) -> Result<Option<AgentChoice>, String> {
    let env_sock = env_sock.filter(|s| !s.is_empty());
    if !windows {
        let ep = explicit
            .map(Path::to_path_buf)
            .or_else(|| env_sock.map(PathBuf::from));
        return Ok(ep.map(|p| AgentChoice {
            endpoint: AgentEndpoint::UnixSocket(p),
            explicit: true,
        }));
    }
    let bad = |what: &str, v: &str| {
        let shown = quote_untrusted(v, 80);
        format!(
            "{what} {shown} is not usable: on Windows only a local pipe (\\\\.\\pipe\\name) or \"pageant\" is accepted"
        )
    };
    if let Some(e) = explicit {
        let s = e.to_string_lossy();
        if s.eq_ignore_ascii_case("pageant") {
            return Ok(Some(AgentChoice {
                endpoint: AgentEndpoint::Pageant,
                explicit: true,
            }));
        }
        return match normalize_pipe_name(&s) {
            Some(p) => Ok(Some(AgentChoice {
                endpoint: AgentEndpoint::NamedPipe(p.into()),
                explicit: true,
            })),
            None => Err(bad("the agent path", &s)),
        };
    }
    if let Some(s) = env_sock {
        let s = s.to_string_lossy().into_owned();
        if let Some(p) = normalize_pipe_name(&s) {
            return Ok(Some(AgentChoice {
                endpoint: AgentEndpoint::NamedPipe(p.into()),
                explicit: true,
            }));
        }
        if s.starts_with(r"\\") || s.starts_with("//") {
            return Err(bad("SSH_AUTH_SOCK", &s));
        }
    }
    Ok(Some(AgentChoice {
        endpoint: AgentEndpoint::NamedPipe(WINDOWS_OPENSSH_AGENT_PIPE.into()),
        explicit: false,
    }))
}

/// [`agent_choice_with`] for this OS and the real environment.
pub fn agent_choice(explicit: Option<&Path>) -> Result<Option<AgentChoice>, String> {
    agent_choice_with(explicit, std::env::var_os("SSH_AUTH_SOCK"), cfg!(windows))
}

/// Sanitised one-line description of an [`AgentEndpoint`] for UI display and logs.
pub fn sanitize_agent_endpoint(endpoint: &AgentEndpoint) -> String {
    match endpoint {
        AgentEndpoint::UnixSocket(p) | AgentEndpoint::NamedPipe(p) => {
            quote_untrusted(&p.to_string_lossy(), 120)
        }
        AgentEndpoint::Pageant => "Pageant".to_string(),
    }
}

/// Validate that `path` is a local Windows named pipe (`\\.\pipe\...`) before opening it.
/// Rejects remote UNC pipe paths (`\\server\pipe\...`) with `PermissionDenied` so callers
/// cannot authenticate over SMB to an untrusted host.
#[cfg_attr(not(all(windows, feature = "ssh")), allow(dead_code))]
pub(crate) fn validated_local_pipe(path: &Path) -> std::io::Result<String> {
    let raw = path.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing non-UTF-8 Windows named pipe path",
        )
    })?;
    normalize_pipe_name(raw).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing non-local or invalid Windows named pipe path",
        )
    })
}

/// Connect a bidirectional byte stream to the local SSH agent endpoint.
/// Pageant does not provide a socket or named-pipe stream and returns `Unsupported`.
#[cfg(feature = "ssh")]
pub(crate) async fn connect_agent_stream(
    endpoint: &AgentEndpoint,
) -> std::io::Result<Box<dyn LocalIo>> {
    os::connect_agent_stream(endpoint).await
}

// -------------------------------------------------------------- file security

/// The process umask (permission bits a new file will not get); 0 where there is none (Windows).
/// Tests that check the mode of a file the code created compute what they expect from it, so
/// they hold under any developer's umask without changing it.
pub fn umask() -> u32 {
    os::umask()
}

/// Make `opts` create files readable by the owner only (0600 on Unix; a no-op on Windows,
/// where the caller follows up with [`restrict_file`]).
pub fn private_file(opts: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    os::private_file(opts)
}

/// Make `opts` create a hidden file (FILE_ATTRIBUTE_HIDDEN on Windows; a no-op elsewhere, where
/// a leading dot is the convention and these files are not renamed).
pub fn hidden_file(opts: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    #[cfg(windows)]
    {
        os::hidden_file(opts)
    }
    #[cfg(not(windows))]
    {
        opts
    }
}

/// Restrict a directory we just created to the owner (0700 on Unix; the protected, inheritable
/// DACL on Windows, see the module docs). Errors are ignored.
pub fn restrict_dir(path: &Path) {
    os::restrict_dir(path);
}

/// Can other accounts read this directory? Unix: any group or world permission bit is set. Windows:
/// the ACL is not inspected, so this is always false (a limit, not a promise).
pub fn dir_is_shared(path: &Path) -> bool {
    os::dir_is_shared(path)
}

/// Show a folder in the system file manager. Returns once the helper program has been started.
pub fn open_in_file_manager(dir: &Path) -> std::io::Result<()> {
    os::open_in_file_manager(dir)
}

/// Returns `true` when `name` has an executable, script-launcher, or package extension that
/// must never be opened through an OS launcher/editor.
pub fn is_dangerous_edit_extension(name: &str) -> bool {
    let trimmed = name.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return false;
    }
    let ext = Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .or_else(|| trimmed.strip_prefix('.').filter(|s| !s.contains('.')));
    let Some(ext) = ext else {
        return false;
    };
    const DANGEROUS: &[&str] = &[
        "exe", "bat", "cmd", "com", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "msi", "msp",
        "scr", "pif", "lnk", "reg", "ps1", "cpl", "msc", "jar", "dll", "app", "pkg", "dmg",
        "command", "tool", "terminal", "inetloc", "webloc", "scpt", "workflow", "action",
        "desktop", "appimage",
    ];
    DANGEROUS.iter().any(|d| ext.eq_ignore_ascii_case(d))
}

/// Is `name` a plain text type that a desktop opener (`xdg-open`) will show in an editor? The
/// fallback for a missing GUI editor accepts only these (and names without an extension; scripts
/// and HTML are left out, a desktop may run or prompt for them; the caller also refuses files with
/// an executable bit): the
/// deny-list of [`is_dangerous_edit_extension`] cannot know every type a desktop launches.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub(crate) fn is_text_edit_name(name: &str) -> bool {
    let trimmed = name.trim_end_matches(['.', ' ']);
    let ext = Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .or_else(|| trimmed.strip_prefix('.').filter(|s| !s.contains('.')));
    let Some(ext) = ext else {
        // No extension (`Makefile`, `config`): the desktop looks at the content.
        return true;
    };
    const TEXT: &[&str] = &[
        "txt",
        "text",
        "md",
        "markdown",
        "rst",
        "adoc",
        "log",
        "csv",
        "tsv",
        "json",
        "jsonc",
        "json5",
        "yaml",
        "yml",
        "toml",
        "ini",
        "conf",
        "cfg",
        "config",
        "properties",
        "env",
        "xml",
        "css",
        "scss",
        "sql",
        "diff",
        "patch",
        "tex",
        "srt",
        "lock",
        "service",
        "socket",
        "timer",
        "mount",
        "rs",
        "c",
        "h",
        "cc",
        "cpp",
        "hpp",
        "go",
        "java",
        "kt",
        "ts",
        "tsx",
        "jsx",
        "vim",
        "bashrc",
        "zshrc",
        "profile",
        "gitignore",
        "gitconfig",
        "editorconfig",
        "dockerignore",
        "npmrc",
    ];
    TEXT.iter().any(|t| ext.eq_ignore_ascii_case(t))
}

/// Pure Linux `$VISUAL` / `$EDITOR` selection: accepts only a single safe GUI editor command
/// without shell metacharacters (terminal-only editors like `vim` or `nano` cannot run without a
/// TTY here, so the caller falls back to `xdg-open`).
pub fn linux_editor_command(
    visual: Option<&str>,
    editor: Option<&str>,
) -> Option<(String, Vec<String>)> {
    const GUI_EDITORS: &[&str] = &[
        "code",
        "codium",
        "cursor",
        "zed",
        "subl",
        "sublime_text",
        "gedit",
        "gnome-text-editor",
        "kate",
        "kwrite",
        "mousepad",
        "xed",
        "pluma",
        "geany",
        "leafpad",
        "featherpad",
        "gvim",
        "neovide",
        "emacs",
        "lapce",
        "atom",
        "pulsar",
        "lite-xl",
        "meld",
        "notepadqq",
    ];
    for raw in [visual, editor].into_iter().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.chars().any(|c| {
                c.is_control()
                    || matches!(
                        c,
                        '|' | '&'
                            | ';'
                            | '$'
                            | '`'
                            | '>'
                            | '<'
                            | '('
                            | ')'
                            | '{'
                            | '}'
                            | '*'
                            | '?'
                            | '!'
                            | '\''
                            | '"'
                            | '\\'
                    )
            })
        {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(prog) = parts.next() else {
            continue;
        };
        if prog.contains('=') {
            continue;
        }
        let base = Path::new(prog)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(prog);
        if GUI_EDITORS.iter().any(|e| base.eq_ignore_ascii_case(e)) {
            let args = parts.map(str::to_string).collect();
            return Some((prog.to_string(), args));
        }
    }
    None
}

/// The error for an editor program that could not be started: it names the program (the raw OS
/// text says only "No such file or directory (os error 2)").
pub(crate) fn editor_start_error(program: &str, e: std::io::Error) -> std::io::Error {
    // One plain sentence; never the system's own text.
    let why = match e.kind() {
        std::io::ErrorKind::NotFound => "was not found",
        std::io::ErrorKind::PermissionDenied => "is not allowed to run",
        _ => "did not start",
    };
    std::io::Error::new(e.kind(), format!("the editor {program} {why}."))
}

/// True when `path` uses a Windows UNC or device namespace prefix (`\\server\share`,
/// `\\?\UNC\...`, `\\.\...`). Always `false` on non-Windows.
pub fn is_unc_or_device_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        path.components().any(|c| {
            matches!(
                c,
                Component::Prefix(p)
                    if matches!(
                        p.kind(),
                        Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)
                    )
            )
        })
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Open an existing regular file for reading without following symlinks and refusing UNC/device
/// paths. On Unix, passes `O_NOFOLLOW` to close the TOCTOU window between metadata check and open,
/// then re-verifies the opened descriptor is a regular file.
pub fn open_regular_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    if is_unc_or_device_path(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to open a network or device path",
        ));
    }
    let sym_meta = std::fs::symlink_metadata(path)?;
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to open a symlink or non-regular file",
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    let fd_meta = file.metadata()?;
    if !fd_meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to open a non-regular file",
        ));
    }
    Ok(file)
}

/// Guard relative paths starting with `-` or `+` so `open`/`xdg-open`/editors (including `gvim`,
/// `emacs`, `gedit` which treat `+arg` as an ex/line command) never parse them as options.
pub(crate) fn guard_dash_arg(path: &Path) -> PathBuf {
    if path.is_relative()
        && path
            .as_os_str()
            .as_encoded_bytes()
            .first()
            .is_some_and(|b| matches!(*b, b'-' | b'+'))
    {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// Build the argv tail for opening `path` in `program`, optionally jumping to 1-based `line` and
/// `col`. Pure and platform-agnostic; always passes direct arguments (never through a shell) and
/// guards leading-dash relative paths.
pub fn editor_location_args(
    program: &str,
    path: &Path,
    line: Option<u32>,
    col: Option<u32>,
) -> Vec<OsString> {
    let guarded = guard_dash_arg(path);
    let Some(line) = line.filter(|&l| l > 0) else {
        return vec![guarded.into_os_string()];
    };
    let col = col.filter(|&c| c > 0);
    let file_name = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    let lower = file_name.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    let append_loc = |p: &Path, line: u32, col: Option<u32>| {
        let mut s = p.as_os_str().to_os_string();
        if let Some(c) = col {
            s.push(format!(":{line}:{c}"));
        } else {
            s.push(format!(":{line}"));
        }
        s
    };
    match stem {
        "code" | "codium" | "cursor" | "code-insiders" => {
            vec![OsString::from("--goto"), append_loc(&guarded, line, col)]
        }
        "zed" | "zeditor" | "subl" | "sublime_text" | "atom" | "pulsar" | "lapce" => {
            vec![append_loc(&guarded, line, col)]
        }
        "kate" | "kwrite" | "geany" => {
            let mut args = vec![OsString::from("--line"), OsString::from(line.to_string())];
            if let Some(c) = col {
                args.push(OsString::from("--column"));
                args.push(OsString::from(c.to_string()));
            }
            args.push(guarded.into_os_string());
            args
        }
        "gedit" | "gnome-text-editor" | "gvim" | "neovide" | "emacs" | "pluma" | "xed"
        | "mousepad" => {
            vec![OsString::from(format!("+{line}")), guarded.into_os_string()]
        }
        _ => vec![guarded.into_os_string()],
    }
}

/// Open a local file strictly in a text editor (never executes bundles, launchers, or
/// executables), optionally jumping to a 1-based `line` and `col` when the configured editor
/// supports location arguments. Checks both the supplied path and its canonicalized target (when
/// it exists) so symlinks cannot bypass dangerous-extension filtering or target UNC/device paths.
pub fn open_in_editor_at(path: &Path, line: Option<u32>, col: Option<u32>) -> std::io::Result<()> {
    if is_unc_or_device_path(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Network or device paths cannot be opened in a local editor.",
        ));
    }
    if let Some(name) = path.file_name().and_then(|n| n.to_str())
        && is_dangerous_edit_extension(name)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Executable or launcher files cannot be opened in a local editor.",
        ));
    }
    if let Ok(canonical) = std::fs::canonicalize(path) {
        if is_unc_or_device_path(&canonical) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Network or device paths cannot be opened in a local editor.",
            ));
        }
        if let Some(name) = canonical.file_name().and_then(|n| n.to_str())
            && is_dangerous_edit_extension(name)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Executable or launcher files cannot be opened in a local editor.",
            ));
        }
    }
    os::open_in_editor_at(path, line, col)
}

/// Open a local temporary file strictly in a text editor (never executes bundles, launchers, or
/// executables).
pub fn open_in_editor(path: &Path) -> std::io::Result<()> {
    open_in_editor_at(path, None, None)
}

/// Atomically rename `from` to `to` without replacing a distinct existing entry, while allowing
/// same-entry case/Unicode-normalization renames on case-insensitive filesystems.
pub fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    os::rename_no_replace(from, to)
}

/// Give a file we just created owner-only protection (the protected DACL on Windows, see the
/// module docs). Unix already gets 0600 from [`private_file`] at create time, so this does nothing there.
pub fn restrict_file(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        os::restrict_file(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}

/// Give `file` the permission bits of `reference` (Unix; a no-op on Windows).
pub fn copy_permissions(
    reference: &std::fs::Metadata,
    file: &std::fs::File,
) -> std::io::Result<()> {
    os::copy_permissions(reference, file)
}

// ---------------------------------------------------------------- ProxyCommand

/// The arguments for `cmd.exe` that run `line` as a command: `/D /S /C "line"`
/// (`/D` skips AutoRun, `/S` makes cmd strip exactly the outer quotes and nothing
/// else). Passed to the child unmodified (`raw_arg`), because Rust's own quoting
/// would escape the inner quotes with backslashes, which cmd does not understand.
/// Pure so it is tested on Linux. Refuses NUL and line breaks, which end a cmd command line.
pub fn cmd_exe_raw_args(line: &str) -> Result<String, String> {
    if line.chars().any(|c| matches!(c, '\0' | '\r' | '\n')) {
        return Err("the command contains a NUL or line break".into());
    }
    Ok(format!("/D /S /C \"{line}\""))
}

/// Held for the life of a ProxyCommand transport: on Windows a job object that kills the
/// whole process tree when dropped, on Unix the process group is signalled (see `unix.rs`).
#[cfg(feature = "ssh")]
pub(crate) use os::{ChildGuard, ChildWaiter};

/// The process of a ProxyCommand (a `std` child on Unix, a tokio child on Windows).
#[cfg(feature = "ssh")]
pub(crate) use os::ProxyChild;

/// A spawned ProxyCommand: its process and its pipes, ready for tokio.
#[cfg(feature = "ssh")]
pub(crate) struct Proxy {
    pub child: ProxyChild,
    pub stdin: tokio::process::ChildStdin,
    pub stdout: tokio::process::ChildStdout,
    pub stderr: Option<tokio::process::ChildStderr>,
}

/// Start a ProxyCommand (`shell_command` with its stdio set to pipes).
#[cfg(feature = "ssh")]
pub(crate) fn spawn_proxy(command: tokio::process::Command) -> std::io::Result<Proxy> {
    os::spawn_proxy(command)
}

/// Put a freshly spawned ProxyCommand child under the platform's tree-kill guard.
#[cfg(feature = "ssh")]
pub(crate) fn guard_child(child: &ProxyChild) -> Result<(ChildGuard, ChildWaiter), String> {
    os::guard_child(child)
}

/// Done with the child after its exit was observed through the `ChildWaiter`.
#[cfg(feature = "ssh")]
pub(crate) fn release_child(child: ProxyChild) {
    os::release_child(child)
}

/// A command that runs `line` through the platform shell: `sh -c line` on Unix,
/// `%ComSpec%` (`cmd.exe`) `/D /S /C "line"` on Windows. The caller sets stdio.
#[cfg(feature = "ssh")]
pub fn shell_command(line: &str) -> Result<tokio::process::Command, String> {
    os::shell_command(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reduce_motion_variable_is_off_when_unset_empty_or_zero() {
        use std::ffi::OsStr;
        assert!(!reduce_motion_from(None));
        assert!(!reduce_motion_from(Some(OsStr::new(""))));
        assert!(!reduce_motion_from(Some(OsStr::new("0"))));
        assert!(reduce_motion_from(Some(OsStr::new("1"))));
        assert!(reduce_motion_from(Some(OsStr::new("yes"))));
    }

    #[test]
    fn the_high_contrast_variable_is_off_when_unset_empty_or_zero() {
        use std::ffi::OsStr;
        assert!(!high_contrast_from(None));
        assert!(!high_contrast_from(Some(OsStr::new(""))));
        assert!(!high_contrast_from(Some(OsStr::new("0"))));
        assert!(high_contrast_from(Some(OsStr::new("1"))));
        assert!(high_contrast_from(Some(OsStr::new("true"))));
    }

    #[test]
    fn os_descriptions() {
        assert_eq!(windows_description(Some(28000)), "Windows 11 (build 28000)");
        assert_eq!(
            windows_description(Some(19045)),
            "Windows 10 or older (build 19045)"
        );
        assert_eq!(windows_description(None), "Windows (build unknown)");
        let text =
            "NAME=\"Debian GNU/Linux\"\nPRETTY_NAME=\"Debian GNU/Linux 13 (trixie)\"\nID=debian\n";
        assert_eq!(
            pretty_name_from_os_release(text).as_deref(),
            Some("Debian GNU/Linux 13 (trixie)")
        );
        assert_eq!(pretty_name_from_os_release("ID=x\n"), None);
        assert_eq!(
            linux_description(Some("Debian".into()), Some("6.12.1".into())),
            "Debian, kernel 6.12.1"
        );
        assert_eq!(linux_description(None, None), "Linux");
        assert!(!os_description().is_empty());
    }

    #[test]
    fn tilde_expansion_unix_and_windows() {
        let h = Path::new("/home/me");
        assert_eq!(
            expand_tilde_with("~", Some(h), false),
            PathBuf::from("/home/me")
        );
        assert_eq!(
            expand_tilde_with("~/.ssh/id", Some(h), false),
            PathBuf::from("/home/me/.ssh/id")
        );
        assert_eq!(
            expand_tilde_with("~\\x", Some(h), false),
            PathBuf::from("~\\x"),
            "a backslash is not a separator on Unix"
        );
        assert_eq!(
            expand_tilde_with("~user/x", Some(h), false),
            PathBuf::from("~user/x")
        );
        assert_eq!(
            expand_tilde_with("/a/~/b", Some(h), false),
            PathBuf::from("/a/~/b")
        );
        assert_eq!(expand_tilde_with("~/x", None, false), PathBuf::from("~/x"));
        let w = Path::new(r"C:\Users\me");
        // Compared as text: on a Linux host `Path` does not treat `\` as a separator.
        assert_eq!(
            expand_tilde_with(r"~\.ssh\id_ed25519", Some(w), true).to_string_lossy(),
            r"C:\Users\me\.ssh\id_ed25519"
        );
        assert_eq!(expand_tilde_with("~", Some(w), true), w.to_path_buf());
        assert_eq!(
            expand_tilde_with(r"~me\x", Some(w), true),
            PathBuf::from(r"~me\x")
        );
    }

    #[test]
    fn tilde_expansion_uses_one_separator_on_windows() {
        let w = Path::new(r"C:\Users\u");
        let s = |p: PathBuf| p.to_string_lossy().into_owned();
        assert_eq!(
            s(expand_tilde_with("~/.ssh/key", Some(w), true)),
            r"C:\Users\u\.ssh\key"
        );
        assert_eq!(
            s(expand_tilde_with(r"~\.ssh/key", Some(w), true)),
            r"C:\Users\u\.ssh\key"
        );
        assert_eq!(
            s(expand_tilde_with(r"~\.ssh\key", Some(w), true)),
            r"C:\Users\u\.ssh\key"
        );
        assert_eq!(s(expand_tilde_with("~/", Some(w), true)), r"C:\Users\u\");
        assert_eq!(
            s(expand_tilde_with("~/x", Some(Path::new(r"C:\")), true)),
            r"C:\x"
        );
        // Unix: unchanged, and a backslash stays a filename character.
        let h = Path::new("/home/u");
        assert_eq!(
            expand_tilde_with("~/.ssh/key", Some(h), false),
            h.join(".ssh/key")
        );
        assert_eq!(
            expand_tilde_with(r"~/a\b/c", Some(h), false),
            h.join(r"a\b/c")
        );
    }

    #[test]
    fn home_is_environment_only_on_unix() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |n: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == n)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        assert_eq!(
            home_from(&env(&[("HOME", "/home/me")]), false),
            Some(PathBuf::from("/home/me"))
        );
        assert_eq!(
            home_from(&env(&[("HOME", "")]), false),
            None,
            "an empty HOME is no home: no passwd fallback"
        );
        assert_eq!(home_from(&env(&[]), false), None);
        assert_eq!(
            home_from(&env(&[("USERPROFILE", r"C:\Users\me")]), false),
            None,
            "Unix ignores USERPROFILE"
        );
        assert_eq!(
            home_from(&env(&[("USERPROFILE", r"C:\Users\me")]), true),
            Some(PathBuf::from(r"C:\Users\me"))
        );
        assert_eq!(
            home_from(&env(&[("HOME", "/x")]), true),
            None,
            "Windows ignores HOME"
        );
        assert_eq!(home_from(&env(&[("USERPROFILE", "")]), true), None);
    }

    #[cfg(unix)]
    #[test]
    fn home_dir_never_consults_the_passwd_entry() {
        // `home_dir` is exactly the pure rule over the process environment on Unix: with HOME
        // empty or unset it is None, which `std::env::home_dir` would not give.
        assert_eq!(home_dir(), home_from(&|n| std::env::var_os(n), false));
    }

    #[test]
    fn spawn_environments_use_the_same_home_rule() {
        let pairs = |v: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
            v.iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                .collect()
        };
        assert_eq!(
            home_from_pairs(&pairs(&[("HOME", "/h")]), false),
            Some(PathBuf::from("/h"))
        );
        assert_eq!(
            home_from_pairs(&pairs(&[("HOME", "/a"), ("HOME", "/b")]), false),
            Some(PathBuf::from("/b"))
        );
        assert_eq!(home_from_pairs(&pairs(&[("HOME", "")]), false), None);
        assert_eq!(
            home_from_pairs(&pairs(&[("home", "/h")]), false),
            None,
            "exact names on Unix"
        );
        assert_eq!(
            home_from_pairs(&pairs(&[("UserProfile", r"C:\u")]), true),
            Some(PathBuf::from(r"C:\u"))
        );
    }

    #[test]
    fn spawn_lock_can_be_taken_again_after_release() {
        drop(spawn_lock());
        drop(spawn_lock());
    }

    fn choice(
        explicit: Option<&str>,
        env: Option<&str>,
        windows: bool,
    ) -> Result<Option<AgentChoice>, String> {
        agent_choice_with(explicit.map(Path::new), env.map(OsString::from), windows)
    }

    fn pipe(p: &str, explicit: bool) -> Result<Option<AgentChoice>, String> {
        Ok(Some(AgentChoice {
            endpoint: AgentEndpoint::NamedPipe(p.into()),
            explicit,
        }))
    }

    #[test]
    fn agent_endpoint_choice_unix() {
        let sock = |p: &str| {
            Ok(Some(AgentChoice {
                endpoint: AgentEndpoint::UnixSocket(p.into()),
                explicit: true,
            }))
        };
        assert_eq!(
            choice(None, Some("/run/agent.sock"), false),
            sock("/run/agent.sock")
        );
        assert_eq!(
            choice(Some("/x"), Some("/run/agent.sock"), false),
            sock("/x")
        );
        assert_eq!(choice(None, None, false), Ok(None));
        assert_eq!(choice(None, Some(""), false), Ok(None));
    }

    #[test]
    fn agent_endpoint_choice_windows() {
        let default = pipe(WINDOWS_OPENSSH_AGENT_PIPE, false);
        assert_eq!(choice(None, None, true), default);
        assert_eq!(
            choice(None, Some("/tmp/ssh-XXXX/agent.1"), true),
            default,
            "a Git Bash socket is ignored"
        );
        assert_eq!(
            choice(None, Some(r"\\.\pipe\custom"), true),
            pipe(r"\\.\pipe\custom", true)
        );
        assert_eq!(
            choice(Some(r"\\.\pipe\other"), Some(r"\\.\pipe\env"), true),
            pipe(r"\\.\pipe\other", true)
        );
        let pageant = Ok(Some(AgentChoice {
            endpoint: AgentEndpoint::Pageant,
            explicit: true,
        }));
        assert_eq!(choice(Some("Pageant"), None, true), pageant);
        assert_eq!(choice(Some("PAGEANT"), None, true), pageant);
    }

    #[test]
    fn only_the_default_agent_pipe_is_not_explicit() {
        // IS5: the Pageant fallback is allowed only when `explicit` is false.
        for (e, env) in [
            (Some(r"\\.\pipe\x"), None),
            (None, Some(r"\\.\pipe\x")),
            (Some("pageant"), None),
        ] {
            assert!(
                choice(e, env, true).expect("ok").expect("some").explicit,
                "{e:?} {env:?}"
            );
        }
        assert!(
            !choice(None, None, true)
                .expect("ok")
                .expect("some")
                .explicit
        );
    }

    #[test]
    fn pipe_names_are_normalised_and_remote_ones_refused() {
        // W4: \\host\pipe\x would be opened on a remote host and send the NTLM credentials there.
        assert_eq!(
            normalize_pipe_name(r"\\.\pipe\openssh-ssh-agent").as_deref(),
            Some(r"\\.\pipe\openssh-ssh-agent")
        );
        assert_eq!(
            normalize_pipe_name(r"\\.\PIPE\Agent").as_deref(),
            Some(r"\\.\pipe\Agent"),
            "prefix case-folded, name kept"
        );
        assert_eq!(
            normalize_pipe_name("//./pipe/agent").as_deref(),
            Some(r"\\.\pipe\agent")
        );
        assert_eq!(
            normalize_pipe_name(r"//./PiPe/a/b").as_deref(),
            Some(r"\\.\pipe\a\b")
        );
        for bad in [
            r"\\host\pipe\x",
            "//host/pipe/x",
            r"\\10.0.0.5\pipe\x",
            r"\\?\pipe\x",
            r"\\?\UNC\host\pipe\x",
            r"\\.\pipe\",
            r"\\.\pipe",
            r"\\.\pipe\..\C:\x",
            r"\\.\pipe\a\..\..\b",
            r"\\.\pipe\.\x",
            r"\\.\pipe\a\\b",
            "\\\\.\\pipe\\a\0b",
            "\\\\.\\pipe\\a\nb",
            r"C:\x",
            "/tmp/sock",
            "pipe",
            "",
            "é",
        ] {
            assert_eq!(normalize_pipe_name(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn windows_rejects_an_explicit_agent_path_that_is_not_a_local_pipe() {
        for bad in [
            r"\\evil\pipe\agent",
            "//evil/pipe/agent",
            r"C:\agent.sock",
            "/tmp/agent.sock",
            "relative",
            r"\\?\pipe\x",
        ] {
            let e = choice(Some(bad), None, true).expect_err(bad);
            assert!(e.contains("pageant"), "{e}");
        }
        // an SSH_AUTH_SOCK that looks remote is an error too, a Unix path is merely ignored
        assert!(choice(None, Some(r"\\evil\pipe\agent"), true).is_err());
        assert!(choice(None, Some("//evil/pipe/agent"), true).is_err());
        assert!(choice(None, Some("/tmp/x"), true).is_ok());
        // the same strings are plain socket paths on Unix
        assert!(choice(Some(r"\\evil\pipe\agent"), None, false).is_ok());
    }

    #[test]
    fn cmd_exe_arguments() {
        assert_eq!(
            cmd_exe_raw_args("nc host 22").as_deref(),
            Ok("/D /S /C \"nc host 22\"")
        );
        assert_eq!(
            cmd_exe_raw_args(r#""C:\Program Files\x.exe" a"#).as_deref(),
            Ok(r#"/D /S /C ""C:\Program Files\x.exe" a""#)
        );
        assert!(cmd_exe_raw_args("a\nb").is_err());
        assert!(cmd_exe_raw_args("a\0b").is_err());
    }

    #[test]
    fn agent_error_shows_backslashes_once() {
        let hint = r#"on Windows only a local pipe (\\.\pipe\name) or "pageant" is accepted"#;
        let e = agent_choice_with(Some(Path::new(r"\\server\pipe\x")), None, true).unwrap_err();
        assert_eq!(
            e,
            format!(r#"the agent path "\\server\pipe\x" is not usable: {hint}"#)
        );
        let e =
            agent_choice_with(None, Some(OsString::from(r"\\server\pipe\x")), true).unwrap_err();
        assert_eq!(
            e,
            format!(r#"SSH_AUTH_SOCK "\\server\pipe\x" is not usable: {hint}"#)
        );
    }

    #[test]
    fn quote_untrusted_rules() {
        assert_eq!(quote_untrusted(r"C:\a\b", 80), r#""C:\a\b""#);
        assert_eq!(quote_untrusted("a\tb\u{202e}c", 80), r#""a\tb\u{202e}c""#);
        assert_eq!(quote_untrusted("münchen", 80), "\"münchen\"");
        assert_eq!(quote_untrusted("abcdef", 3), "\"abc\u{2026}\"");
        assert_eq!(quote_untrusted("abc", 3), "\"abc\"", "not cut, no ellipsis");
        assert_eq!(quote_untrusted("a\u{2028}b", 80), r#""a\u{2028}b""#);
        assert_eq!(
            quote_untrusted("a\u{e0041}b", 80),
            r#""a\u{e0041}b""#,
            "tag character"
        );
        assert_eq!(
            quote_untrusted("a\u{2060}\u{206a}\u{061c}b", 80),
            r#""a\u{2060}\u{206a}\u{61c}b""#
        );
        assert_eq!(
            quote_untrusted("a b\u{a0}c\u{3000}d", 80),
            r#""a b\u{a0}c\u{3000}d""#,
            "only a plain space stays"
        );
    }

    #[test]
    fn agent_error_escapes_control_characters_and_quotes() {
        let e = agent_choice_with(Some(Path::new("a\x1b[2Jb\"c\nd")), None, true).unwrap_err();
        assert!(
            e.starts_with(r#"the agent path "a\u{1b}[2Jb\"c\nd" is not usable"#),
            "{e}"
        );
        assert!(!e.contains('\x1b') && !e.contains('\n'));
    }

    #[test]
    fn local_pipe_validator_rejects_remote_unc_and_accepts_local_pipe() {
        let err = validated_local_pipe(Path::new(r"\\evil\pipe\openssh-ssh-agent")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        let err_slash =
            validated_local_pipe(Path::new("//evil/pipe/openssh-ssh-agent")).unwrap_err();
        assert_eq!(err_slash.kind(), std::io::ErrorKind::PermissionDenied);

        assert_eq!(
            validated_local_pipe(Path::new(r"\\.\pipe\openssh-ssh-agent"))
                .expect("local pipe accepted"),
            r"\\.\pipe\openssh-ssh-agent"
        );
    }

    #[test]
    fn dangerous_edit_extensions_are_rejected_and_safe_ones_allowed() {
        for bad in [
            "run.exe",
            "SCRIPT.BAT",
            "launch.cmd",
            "old.com",
            "evil.vbs",
            "evil.vbe",
            "evil.js",
            "evil.jse",
            "evil.wsf",
            "evil.wsh",
            "evil.hta",
            "inst.msi",
            "patch.msp",
            "saver.scr",
            "old.pif",
            "short.lnk",
            "keys.reg",
            "deploy.ps1",
            "panel.cpl",
            "snap.msc",
            "app.jar",
            "lib.dll",
            "Malware.app",
            "Update.pkg",
            "Disk.dmg",
            "run.command",
            "run.tool",
            "profile.terminal",
            "link.inetloc",
            "site.webloc",
            "auto.scpt",
            "auto.workflow",
            "auto.action",
            "launcher.desktop",
            "Tool.AppImage",
            "trail.exe. ",
            ".desktop",
        ] {
            assert!(is_dangerous_edit_extension(bad), "should reject {bad}");
        }
        for ok in [
            "config.toml",
            "notes.txt",
            "README.md",
            ".env",
            ".bashrc",
            "script.sh",
            "main.rs",
            "data.json",
            "Makefile",
        ] {
            assert!(!is_dangerous_edit_extension(ok), "should allow {ok}");
        }
    }

    /// E-3: the xdg-open fallback takes text types only; launchers and packages the deny-list
    /// does not know are refused.
    #[test]
    fn text_edit_names_are_an_allow_list() {
        for bad in [
            "app.jnlp",
            "pkg.deb",
            "pkg.rpm",
            "setup.run",
            "tool.bin",
            "x.flatpakref",
            "x.snap",
            "photo.png",
            "a.out",
            "run.sh",
            "x.bash",
            "x.py",
            "x.pl",
            "x.rb",
            "page.html",
            "page.htm",
        ] {
            assert!(!is_text_edit_name(bad), "should refuse {bad}");
        }
        for ok in [
            "config.toml",
            "notes.TXT",
            "README.md",
            ".env",
            ".bashrc",
            "main.rs",
            "data.json",
        ] {
            assert!(is_text_edit_name(ok), "should allow {ok}");
        }
    }
    #[test]
    fn linux_editor_command_picks_safe_gui_editors_only() {
        assert_eq!(
            linux_editor_command(Some("code --wait"), Some("vim")),
            Some(("code".into(), vec!["--wait".into()]))
        );
        assert_eq!(
            linux_editor_command(Some("vim"), Some("gedit")),
            Some(("gedit".into(), vec![]))
        );
        assert_eq!(linux_editor_command(Some("nano"), Some("vi")), None);
        assert_eq!(
            linux_editor_command(Some("code; rm -rf /"), Some("kate")),
            Some(("kate".into(), vec![]))
        );
    }

    #[test]
    fn a_missing_editor_is_named_in_the_error() {
        let e = editor_start_error(
            "notepad.exe",
            std::io::Error::from(std::io::ErrorKind::NotFound),
        );
        let text = e.to_string();
        assert_eq!(text, "the editor notepad.exe was not found.");
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        let denied = editor_start_error(
            "vim",
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        );
        assert_eq!(denied.to_string(), "the editor vim is not allowed to run.");
        let other = editor_start_error("vim", std::io::Error::from_raw_os_error(8));
        assert_eq!(other.to_string(), "the editor vim did not start.");
        for m in [text, denied.to_string(), other.to_string()] {
            assert!(!m.contains("os error"), "{m}");
        }
    }

    #[test]
    fn open_in_editor_refuses_dangerous_extensions_before_launching() {
        let err = open_in_editor(Path::new("/tmp/nonexistent-evil.command")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        let err2 = open_in_editor_at(Path::new("/tmp/nonexistent-evil.exe"), Some(10), Some(2))
            .unwrap_err();
        assert_eq!(err2.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn editor_location_args_formats_known_editors_and_guards_dash_paths() {
        let p = Path::new("/tmp/foo.rs");
        let os = |s: &str| OsString::from(s);

        // No line -> plain path for every editor.
        assert_eq!(
            editor_location_args("code", p, None, Some(4)),
            vec![os("/tmp/foo.rs")]
        );
        assert_eq!(
            editor_location_args("code", p, Some(0), Some(4)),
            vec![os("/tmp/foo.rs")]
        );

        // VS Code / Codium / Cursor: --goto path:line[:col].
        assert_eq!(
            editor_location_args("/usr/bin/code", p, Some(42), Some(10)),
            vec![os("--goto"), os("/tmp/foo.rs:42:10")]
        );
        assert_eq!(
            editor_location_args("codium.exe", p, Some(7), None),
            vec![os("--goto"), os("/tmp/foo.rs:7")]
        );
        assert_eq!(
            editor_location_args("cursor", p, Some(7), Some(0)),
            vec![os("--goto"), os("/tmp/foo.rs:7")]
        );

        // Zed / Sublime / Atom / Pulsar / Lapce: path:line[:col].
        assert_eq!(
            editor_location_args("zed", p, Some(12), Some(3)),
            vec![os("/tmp/foo.rs:12:3")]
        );
        assert_eq!(
            editor_location_args("subl", p, Some(12), None),
            vec![os("/tmp/foo.rs:12")]
        );

        // Kate / KWrite / Geany: --line N [--column M] path.
        assert_eq!(
            editor_location_args("kate", p, Some(5), Some(9)),
            vec![
                os("--line"),
                os("5"),
                os("--column"),
                os("9"),
                os("/tmp/foo.rs")
            ]
        );
        assert_eq!(
            editor_location_args("geany", p, Some(5), None),
            vec![os("--line"), os("5"), os("/tmp/foo.rs")]
        );

        // Gedit / GVim / Emacs / Neovide / etc.: +line path.
        assert_eq!(
            editor_location_args("gedit", p, Some(99), Some(4)),
            vec![os("+99"), os("/tmp/foo.rs")]
        );
        assert_eq!(
            editor_location_args("neovide", p, Some(3), None),
            vec![os("+3"), os("/tmp/foo.rs")]
        );

        // Unknown editor / Notepad: plain guarded path fallback.
        assert_eq!(
            editor_location_args("notepad.exe", p, Some(10), Some(2)),
            vec![os("/tmp/foo.rs")]
        );
        let dash = Path::new("-evil.rs");
        let guarded_dash = Path::new(".").join("-evil.rs");
        let mut guarded_dash_loc = guarded_dash.as_os_str().to_os_string();
        guarded_dash_loc.push(":4:2");
        assert_eq!(
            editor_location_args("code", dash, Some(4), Some(2)),
            vec![os("--goto"), guarded_dash_loc]
        );
        assert_eq!(
            editor_location_args("notepad.exe", dash, Some(4), None),
            vec![guarded_dash.into_os_string()]
        );

        // Leading `+` paths must also be guarded so `gvim`/`emacs`/`gedit` never execute `+cmd`.
        let plus = Path::new("+!id");
        let guarded_plus = Path::new(".").join("+!id").into_os_string();
        for ed in ["gvim", "emacs", "gedit"] {
            assert_eq!(
                editor_location_args(ed, plus, None, None),
                vec![guarded_plus.clone()],
                "{ed} without line"
            );
            assert_eq!(
                editor_location_args(ed, plus, Some(12), None),
                vec![os("+12"), guarded_plus.clone()],
                "{ed} with line"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_in_editor_at_refuses_symlink_to_dangerous_extension() {
        let dir = tempfile::tempdir().unwrap();
        let evil = dir.path().join("evil.command");
        let benign_link = dir.path().join("notes.txt");
        std::fs::write(&evil, b"#!/bin/sh\necho hi\n").unwrap();
        std::os::unix::fs::symlink(&evil, &benign_link).unwrap();

        let err = open_in_editor_at(&benign_link, Some(1), None).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn rename_no_replace_renames_and_refuses_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        let c = dir.path().join("c.txt");
        std::fs::write(&a, b"alpha").unwrap();
        std::fs::write(&b, b"beta").unwrap();

        let err = rename_no_replace(&a, &b).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&b).unwrap(), b"beta");

        rename_no_replace(&a, &c).unwrap();
        assert!(!a.exists());
        assert_eq!(std::fs::read(&c).unwrap(), b"alpha");
    }
}
