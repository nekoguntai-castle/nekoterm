//! Windows half of the platform seam.
//!
//! UNTESTED on Windows: compiles (cross-check from Linux) but nothing here was run.
//! To verify first: `home_dir`/`user_name` on a domain-joined and a local account,
//! and `shell_command` with a real ProxyCommand (for example `ssh.exe -W %h:%p jump`), and that dropping
//! the connection also ends the real proxy process under `cmd.exe` (the `ChildGuard` job object).

use std::path::Path;

#[cfg(test)]
pub(crate) use win_foreground::{directory_of_pid, foreground_now, group_now};
#[path = "win_foreground.rs"]
mod win_foreground;
#[cfg(feature = "ssh")]
#[path = "win_x11peer.rs"]
mod win_x11peer;

pub(super) fn system_locale() -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
    }
    // LOCALE_NAME_MAX_LENGTH is 85 UTF-16 code units including the trailing NUL.
    let mut buf = [0u16; 85];
    // SAFETY: `buf` is valid for `buf.len()` UTF-16 code units.
    let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 1 {
        return None;
    }
    let slice = &buf[..(len as usize - 1).min(buf.len())];
    String::from_utf16(slice)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(super) fn bell() {
    // SAFETY: standard Win32 sound call with a constant flag and no pointers.
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::MessageBeep(0);
    }
}

#[cfg(feature = "resilient")]
pub(super) fn quiet_udp(socket: &std::net::UdpSocket) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SIO_UDP_CONNRESET, SOCKET, WSAIoctl};
    let report: windows_sys::core::BOOL = 0;
    let mut returned = 0u32;
    // SAFETY: the socket is open for the whole call; the input buffer is a BOOL of the size given, there is no output
    // buffer, and the call is not overlapped.
    let r = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as SOCKET,
            SIO_UDP_CONNRESET,
            std::ptr::from_ref(&report).cast(),
            size_of_val(&report) as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    match r {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

pub(super) fn user_name() -> Option<String> {
    std::env::var("USERNAME").ok().filter(|u| !u.is_empty())
}

/// The foreground of the shell's ConPTY (see `win_foreground`).
pub(super) fn foreground(shell_pid: u32) -> Option<super::Foreground> {
    win_foreground::foreground(shell_pid)
}

pub(super) fn foreground_group(shell_pid: u32) -> Option<u32> {
    win_foreground::foreground_group(shell_pid)
}

/// See `platform::shell_in_foreground`.
pub(super) fn shell_in_foreground(shell_pid: u32) -> Option<bool> {
    win_foreground::shell_in_foreground(shell_pid)
}

/// `%USERPROFILE%` unset or empty: ask the OS for the profile directory.
pub(super) fn home_fallback() -> Option<std::path::PathBuf> {
    std::env::home_dir().filter(|h| !h.as_os_str().is_empty())
}

/// Local X server by display number: TCP to `127.0.0.1:6000+number` (the address, never the name
/// `localhost`, which a hosts file or resolver could point elsewhere). A TCP loopback port has no
/// owner of its own, so the connection is checked afterwards: the process listening there must run
/// as the same user ([`connect_x11_tcp`]); another user's listener is refused.
#[cfg(feature = "ssh")]
pub(super) async fn connect_local_x11(number: u32) -> std::io::Result<Box<dyn super::LocalIo>> {
    let port = 6000u32
        .checked_add(number)
        .and_then(|p| u16::try_from(p).ok())
        .ok_or_else(|| std::io::Error::other("display number out of range"))?;
    Ok(Box::new(
        connect_x11_tcp(std::net::Ipv4Addr::LOCALHOST.into(), port).await?,
    ))
}

/// TCP to an X server (`TCP_NODELAY` set). When the server is on loopback, the process holding its
/// end of this very connection must run as the current user, else the stream is dropped and
/// an error returned. A server on another machine is the user's explicit choice and is not
/// checked. IPv6 loopback is refused (the table lookup is IPv4 only). The table lookup runs on a
/// blocking thread; the caller bounds the whole call with its own timeout.
#[cfg(feature = "ssh")]
pub(super) async fn connect_x11_tcp(
    ip: std::net::IpAddr,
    port: u16,
) -> std::io::Result<tokio::net::TcpStream> {
    // An IPv4-mapped address is connected to as the IPv4 address it carries.
    let s = tokio::net::TcpStream::connect((ip.to_canonical(), port)).await?;
    let _ = s.set_nodelay(true);
    match super::x11_peer::plan(s.peer_addr()?, s.local_addr()?) {
        super::x11_peer::Plan::NotChecked => {}
        super::x11_peer::Plan::Check(server, client) => {
            tokio::task::spawn_blocking(move || win_x11peer::check_owner(server, client))
                .await
                .map_err(|e| {
                    std::io::Error::other(format!("the owner check did not finish: {e}"))
                })??;
        }
        super::x11_peer::Plan::UnsupportedV6(port) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "the X server on port {port} could not be checked over IPv6 loopback; \
                     use 127.0.0.1 (for example DISPLAY=localhost:N) instead"
                ),
            ));
        }
    }
    Ok(s)
}

#[cfg(feature = "ssh")]
pub(super) async fn connect_x11_socket(_path: &Path) -> std::io::Result<Box<dyn super::LocalIo>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Unix-socket X displays do not exist on Windows",
    ))
}

#[cfg(feature = "ssh")]
pub(super) async fn connect_agent_stream(
    endpoint: &super::AgentEndpoint,
) -> std::io::Result<Box<dyn super::LocalIo>> {
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

    match endpoint {
        super::AgentEndpoint::NamedPipe(path) => {
            let local_pipe = super::validated_local_pipe(path)?;
            let mut attempts = 0u32;
            loop {
                match ClientOptions::new().open(&local_pipe) {
                    Ok(client) => return Ok(Box::new(client)),
                    Err(e)
                        if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && attempts < 200 =>
                    {
                        attempts += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        super::AgentEndpoint::Pageant => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Pageant does not provide a stream endpoint for agent forwarding; use OpenSSH ssh-agent or a named pipe",
        )),
        super::AgentEndpoint::UnixSocket(_) => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unix domain agent sockets are not supported on Windows",
        )),
    }
}

#[cfg(feature = "ssh")]
pub(super) fn open_nonblocking(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

pub(super) fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// No umask on Windows.
pub(super) fn umask() -> u32 {
    0
}

/// No mode bits on Windows: the file is created with the parent's inherited ACL, and callers that
/// create a secret file then call [`restrict_file`] to replace it with the protected DACL.
pub(super) fn private_file(opts: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    opts
}

/// Make `opts` create the file with FILE_ATTRIBUTE_HIDDEN, for helper files such as a lock file
/// that should not clutter a folder listing. Only applies when the call creates the file.
pub(super) fn hidden_file(opts: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    opts.attributes(FILE_ATTRIBUTE_HIDDEN)
}

/// Give a directory we created the protected DACL (current user, SYSTEM, Administrators; full
/// control, inheritable so files created inside carry it). Errors are ignored, as on Unix.
pub(super) fn restrict_dir(path: &Path) {
    let _ = acl::apply(path, true);
}

/// Windows access is by ACL, which is not inspected here: a folder is never reported as shared.
pub(super) fn dir_is_shared(_path: &Path) -> bool {
    false
}

/// The one argument Explorer gets for `dir`: the absolute path in double quotes (so a space does
/// not split it), passed as is (`raw_arg`). Explorer reads a comma as a separator between its
/// own switches even inside a path, so a path with one is refused, as is a relative path
/// (Explorer would resolve it against its own folder) and one with a double quote. Trailing
/// separators are dropped; a drive root goes unquoted (`C:\`), as a quote right after its
/// backslash would read as an escaped quote.
fn explorer_arg(dir: &Path) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind};
    let refuse = |why: &str| Err(Error::new(ErrorKind::InvalidInput, why.to_string()));
    if !dir.is_absolute() {
        return refuse("not an absolute path");
    }
    let Some(s) = dir.to_str() else {
        return refuse("the path is not valid Unicode");
    };
    if s.contains(',') {
        return refuse("Explorer cannot open a folder whose path has a comma");
    }
    if s.contains('"') {
        return refuse("the path has a double quote");
    }
    let s = s.replace('/', "\\");
    let trimmed = s.trim_end_matches('\\');
    if trimmed.ends_with(':') && !trimmed.contains('\\') {
        return Ok(format!("{trimmed}\\"));
    }
    Ok(format!("\"{trimmed}\""))
}

/// Show a folder in Explorer.
fn file_manager_command(dir: &Path) -> std::io::Result<std::process::Command> {
    use std::os::windows::process::CommandExt;
    let arg = explorer_arg(dir)?;
    let mut cmd = crate::platform::child_command("explorer");
    cmd.raw_arg(arg);
    Ok(cmd)
}

pub(super) fn open_in_file_manager(dir: &Path) -> std::io::Result<()> {
    file_manager_command(dir)?
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Open a local file strictly in Notepad (never ShellExecute / Explorer).
fn editor_command_at(path: &Path, line: Option<u32>, col: Option<u32>) -> std::process::Command {
    let mut cmd = crate::platform::child_command("notepad.exe");
    cmd.args(super::editor_location_args("notepad.exe", path, line, col));
    cmd
}

pub(super) fn open_in_editor_at(
    path: &Path,
    line: Option<u32>,
    col: Option<u32>,
) -> std::io::Result<()> {
    editor_command_at(path, line, col)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| super::editor_start_error("notepad.exe", e))
}

/// Rename `from` to `to` via `MoveFileExW(from, to, 0)` (no `MOVEFILE_REPLACE_EXISTING` flag —
/// atomically refuses distinct targets even on case-sensitive NTFS while allowing same-file
/// case-only rename on case-insensitive NTFS).
pub(super) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    if from.as_os_str() == to.as_os_str() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    let f: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let t: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: both buffers are NUL-terminated and live for the call.
    if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) } == 0 {
        let e = std::io::Error::last_os_error();
        if matches!(e.raw_os_error(), Some(80 | 183)) {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, e));
        }
        return Err(e);
    }
    Ok(())
}

/// Give a file the protected DACL (current user, SYSTEM, Administrators; full control). A volume
/// without ACL support (`ERROR_NOT_SUPPORTED` / `ERROR_INVALID_FUNCTION`, or any failure on a
/// volume lacking `FILE_PERSISTENT_ACLS`) is accepted as is; any other failure is returned.
pub(super) fn restrict_file(path: &Path) -> std::io::Result<()> {
    acl::apply(path, false)
}

/// No-op: a rewrite through `known_hosts::write_atomic` already carries the protected DACL.
pub(super) fn copy_permissions(
    _reference: &std::fs::Metadata,
    _file: &std::fs::File,
) -> std::io::Result<()> {
    Ok(())
}

/// Keeps a `KILL_ON_JOB_CLOSE` job holding the ProxyCommand child (`cmd /C proxy ...`): when the
/// guard is dropped with the transport, `cmd.exe` and the real proxy process under it are killed
/// (`kill_on_drop` alone would end only `cmd.exe`). The child runs for a moment before it is
/// assigned, so a grandchild it started in that instant would not be covered.
#[cfg(feature = "ssh")]
pub(crate) struct ChildGuard {
    _job: crate::winjob::OwnedHandle,
}

/// The process of a ProxyCommand: the tokio child (waited on and killed through it on Windows).
#[cfg(feature = "ssh")]
pub(crate) type ProxyChild = tokio::process::Child;

#[cfg(feature = "ssh")]
pub(super) fn spawn_proxy(mut command: tokio::process::Command) -> std::io::Result<super::Proxy> {
    command.kill_on_drop(true);
    let mut child = command.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("ProxyCommand has no stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("ProxyCommand has no stdout"))?;
    let stderr = child.stderr.take();
    Ok(super::Proxy {
        child,
        stdin,
        stdout,
        stderr,
    })
}

#[cfg(feature = "ssh")]
pub(super) fn guard_child(
    child: &tokio::process::Child,
) -> Result<(ChildGuard, ChildWaiter), String> {
    let process = child
        .raw_handle()
        .ok_or("the ProxyCommand process has already exited")?;
    let job = crate::winjob::new_kill_on_close_job()?;
    crate::winjob::assign(&job, process)?;
    Ok((ChildGuard { _job: job }, ChildWaiter))
}

/// Windows leaves waiting and killing to the tokio `Child`.
#[cfg(feature = "ssh")]
pub(crate) struct ChildWaiter;

#[cfg(feature = "ssh")]
impl ChildWaiter {
    pub(crate) async fn wait(
        &mut self,
        child: &mut tokio::process::Child,
    ) -> std::io::Result<std::process::ExitStatus> {
        child.wait().await
    }

    pub(crate) async fn kill(&mut self, child: &mut tokio::process::Child) {
        let _ = child.kill().await;
    }
}

#[cfg(feature = "ssh")]
pub(super) fn release_child(child: tokio::process::Child) {
    drop(child);
}

#[cfg(feature = "ssh")]
pub(super) fn shell_command(line: &str) -> Result<tokio::process::Command, String> {
    let raw = super::cmd_exe_raw_args(line)?;
    let comspec = std::env::var_os("ComSpec")
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "cmd.exe".into());
    let mut c = tokio::process::Command::from(crate::platform::child_command(comspec));
    c.raw_arg(raw);
    // Do not flash a console window for the helper.
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    Ok(c)
}

/// The protected DACL for secret files: three allow ACEs with full control (the user of the
/// process token, SYSTEM, BUILTIN\Administrators; what the user profile carries and what
/// Win32-OpenSSH accepts), with inheritance from the parent blocked.
mod acl {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAceEx, CONTAINER_INHERIT_ACE,
        CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetLengthSid, GetTokenInformation,
        InitializeAcl, OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION,
        SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid,
        WinLocalSystemSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ALL_ACCESS, GetVolumeInformationW, GetVolumePathNameW,
    };
    use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use crate::winjob::OwnedHandle;

    /// `path` as a NUL-terminated wide string in extended-length form (`\\?\C:\...`,
    /// `\\?\UNC\server\share\...`), so the Win32 security calls are not held to MAX_PATH. The
    /// path is made absolute lexically (no file system access); an already prefixed path is kept.
    pub(crate) fn wide_path(path: &Path) -> std::io::Result<Vec<u16>> {
        let abs = std::path::absolute(path)?;
        let mut w: Vec<u16> = abs.as_os_str().encode_wide().collect();
        if w.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path contains NUL",
            ));
        }
        let bs = u16::from(b'\\');
        let q = u16::from(b'?');
        let dot = u16::from(b'.');
        let prefixed =
            w.len() >= 4 && w[0] == bs && w[1] == bs && (w[2] == q || w[2] == dot) && w[3] == bs;
        if !prefixed {
            let (prefix, skip): (&str, usize) = if w.len() >= 2 && w[0] == bs && w[1] == bs {
                (r"\\?\UNC\", 2)
            } else {
                (r"\\?\", 0)
            };
            let mut ext: Vec<u16> = prefix.encode_utf16().collect();
            ext.extend_from_slice(&w[skip..]);
            w = ext;
        }
        w.push(0);
        Ok(w)
    }

    /// SID bytes, 8-aligned so the buffer can be used as a `PSID`.
    pub(super) struct Sid(Vec<u64>);

    impl Sid {
        pub(super) fn ptr(&self) -> *mut c_void {
            self.0.as_ptr().cast_mut().cast()
        }
        fn len(&self) -> usize {
            // SAFETY: `ptr` points at a valid SID that we filled in.
            unsafe { GetLengthSid(self.ptr()) as usize }
        }
        pub(super) fn equals(&self, other: &Sid) -> bool {
            // SAFETY: both point at valid SIDs.
            unsafe { EqualSid(self.ptr(), other.ptr()) != 0 }
        }
    }

    fn well_known(kind: i32) -> std::io::Result<Sid> {
        let mut buf = vec![0u64; (SECURITY_MAX_SID_SIZE as usize).div_ceil(8)];
        let mut size = SECURITY_MAX_SID_SIZE;
        // SAFETY: `buf` holds `size` writable bytes; a null domain SID is allowed for these kinds.
        let ok = unsafe {
            CreateWellKnownSid(
                kind,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Sid(buf))
    }

    /// The user SID of the current process token.
    pub(super) fn current_user() -> std::io::Result<Sid> {
        let mut token = std::ptr::null_mut();
        // SAFETY: the pseudo handle is always valid; `token` receives a handle we own.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        token_user(&OwnedHandle::new(token))
    }

    /// The user SID of `token` (needs `TOKEN_QUERY`).
    pub(super) fn token_user(token: &OwnedHandle) -> std::io::Result<Sid> {
        let mut needed = 0u32;
        // SAFETY: a size query with a null buffer; fails with ERROR_INSUFFICIENT_BUFFER and sets `needed`.
        unsafe {
            GetTokenInformation(token.raw(), TokenUser, std::ptr::null_mut(), 0, &mut needed)
        };
        if needed == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: `buf` holds at least `needed` writable, 8-aligned bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.raw(),
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the buffer now holds a TOKEN_USER whose SID points inside `buf`.
        let user_sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: `user_sid` is a valid SID inside `buf`.
        let len = unsafe { GetLengthSid(user_sid) } as usize;
        let mut copy = vec![0u64; len.div_ceil(8)];
        // SAFETY: both ranges are `len` bytes and do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(
                user_sid.cast::<u8>(),
                copy.as_mut_ptr().cast::<u8>(),
                len,
            )
        };
        Ok(Sid(copy))
    }

    /// The SIDs that get access, without duplicates (the user may already be SYSTEM).
    fn principals() -> std::io::Result<Vec<Sid>> {
        let mut out: Vec<Sid> = Vec::with_capacity(3);
        for sid in [
            current_user()?,
            well_known(WinLocalSystemSid)?,
            well_known(WinBuiltinAdministratorsSid)?,
        ] {
            if !out.iter().any(|s| s.equals(&sid)) {
                out.push(sid);
            }
        }
        Ok(out)
    }

    pub(super) fn apply(path: &Path, inheritable: bool) -> std::io::Result<()> {
        let sids = principals()?;
        let flags = if inheritable {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        };
        let ace_overhead = std::mem::size_of::<ACCESS_ALLOWED_ACE>() - std::mem::size_of::<u32>();
        let size =
            std::mem::size_of::<ACL>() + sids.iter().map(|s| ace_overhead + s.len()).sum::<usize>();
        let size = size.next_multiple_of(4);
        let mut buf = vec![0u32; size / 4];
        let acl = buf.as_mut_ptr().cast::<ACL>();
        // SAFETY: `buf` is a writable, 4-aligned block of `size` bytes.
        if unsafe { InitializeAcl(acl, size as u32, ACL_REVISION) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        for sid in &sids {
            // SAFETY: `acl` was initialised above with room for every ACE; `sid` is valid.
            if unsafe {
                AddAccessAllowedAceEx(acl, ACL_REVISION, flags, FILE_ALL_ACCESS, sid.ptr())
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        let wide = wide_path(path)?;
        // SAFETY: `wide` is NUL-terminated; `acl` is a valid ACL that outlives the call (the
        // system copies it). Owner, group and SACL are left alone (null).
        let rc = unsafe {
            SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl,
                std::ptr::null_mut(),
            )
        };
        // ERROR_INVALID_FUNCTION / ERROR_NOT_SUPPORTED: the volume has no ACLs (FAT, exFAT, some
        // network shares). Nothing can be set, as with chmod on vfat on Unix, so this is not an error.
        if rc == 1 || rc == 50 {
            return Ok(());
        }
        if rc != 0 {
            // Other codes (access denied on a share, whatever FAT/exFAT returns) are fatal only
            // on a volume that does have persistent ACLs (NTFS, ReFS).
            if matches!(volume_supports_acls(path), Some(false)) {
                return Ok(());
            }
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        Ok(())
    }

    /// Whether the volume holding `path` keeps persistent ACLs (`FILE_PERSISTENT_ACLS`).
    /// `None` when that cannot be determined, which callers treat as "supported".
    pub(super) fn volume_supports_acls(path: &Path) -> Option<bool> {
        let wide = wide_path(path).ok()?;
        let mut root = vec![0u16; 32768];
        // SAFETY: `wide` is NUL-terminated; `root` has the `root.len()` writable u16s we pass.
        if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return None;
        }
        let mut flags = 0u32;
        // SAFETY: `root` is NUL-terminated by the call above; unused outputs are null with size 0.
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut flags,
                std::ptr::null_mut(),
                0,
            )
        };
        if ok == 0 {
            return None;
        }
        Some(flags & FILE_PERSISTENT_ACLS != 0)
    }
}

/// Read a DACL back, for tests in this crate.
#[cfg(test)]
pub(crate) mod test_support {
    use std::ffi::c_void;
    use std::path::Path;

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetSecurityDescriptorControl,
        SE_DACL_PROTECTED,
    };

    pub(crate) const OBJECT_INHERIT: u8 = 0x1;
    pub(crate) const CONTAINER_INHERIT: u8 = 0x2;
    pub(crate) const INHERITED: u8 = 0x10;
    const SYSTEM_SID: &str = "S-1-5-18";
    const ADMINS_SID: &str = "S-1-5-32-544";

    #[derive(Debug)]
    pub(crate) struct Ace {
        pub kind: u8,
        pub flags: u8,
        pub mask: u32,
        pub sid: String,
    }

    #[derive(Debug)]
    pub(crate) struct Dacl {
        pub protected: bool,
        pub aces: Vec<Ace>,
    }

    fn sid_string(sid: *mut c_void) -> String {
        let mut s: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` is a valid SID; on success `s` is a LocalAlloc'd NUL-terminated string.
        assert!(unsafe { ConvertSidToStringSidW(sid, &mut s) } != 0);
        // SAFETY: `s` is NUL-terminated.
        let len = (0..).take_while(|&i| unsafe { *s.add(i) } != 0).count();
        // SAFETY: `s` has `len` valid u16s.
        let out = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(s, len) });
        // SAFETY: freeing the buffer ConvertSidToStringSidW allocated.
        unsafe { LocalFree(s.cast()) };
        out
    }

    pub(crate) fn dacl_of(path: &Path) -> Dacl {
        let wide = super::acl::wide_path(path).expect("wide path");
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd: *mut c_void = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated; outputs are valid pointers. `sd` is freed below.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(rc, 0, "GetNamedSecurityInfoW");
        let mut control = 0u16;
        let mut rev = 0u32;
        // SAFETY: `sd` came from GetNamedSecurityInfoW.
        assert!(unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut rev) } != 0);
        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        // SAFETY: `dacl` is valid while `sd` lives; `info` has the size we pass.
        assert!(
            unsafe {
                GetAclInformation(
                    dacl,
                    (&raw mut info).cast(),
                    size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            } != 0
        );
        let mut aces = Vec::new();
        for i in 0..info.AceCount {
            let mut p: *mut c_void = std::ptr::null_mut();
            // SAFETY: `i` is below the ACE count.
            assert!(unsafe { GetAce(dacl, i, &mut p) } != 0);
            let ace = p.cast::<ACCESS_ALLOWED_ACE>();
            // SAFETY: the ACE is an ACCESS_ALLOWED_ACE-shaped record followed by its SID.
            let (kind, flags, mask, sid) = unsafe {
                (
                    (*ace).Header.AceType,
                    (*ace).Header.AceFlags,
                    (*ace).Mask,
                    (&raw mut (*ace).SidStart).cast::<c_void>(),
                )
            };
            aces.push(Ace {
                kind,
                flags,
                mask,
                sid: sid_string(sid),
            });
        }
        // SAFETY: freeing the descriptor GetNamedSecurityInfoW allocated.
        unsafe { LocalFree(sd) };
        Dacl {
            protected: control & SE_DACL_PROTECTED != 0,
            aces,
        }
    }

    /// The SIDs a protected secret file must carry, sorted and without duplicates.
    pub(crate) fn expected_sids() -> Vec<String> {
        let user = super::acl::current_user().expect("user sid");
        let mut v = vec![
            sid_string(user.ptr()),
            SYSTEM_SID.to_string(),
            ADMINS_SID.to_string(),
        ];
        v.sort();
        v.dedup();
        v
    }

    pub(crate) fn sorted_sids(d: &Dacl) -> Vec<String> {
        let mut v: Vec<String> = d.aces.iter().map(|a| a.sid.clone()).collect();
        v.sort();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;

    #[test]
    fn helper_programs_do_not_inherit_the_ai_api_key() {
        let p = std::path::Path::new("C:\\x");
        for cmd in [
            super::file_manager_command(p).expect("an absolute path"),
            super::editor_command_at(p, None, None),
        ] {
            assert!(
                cmd.get_envs()
                    .any(|(k, v)| k == crate::spec::AI_API_KEY_ENV && v.is_none()),
                "{:?} must not inherit the AI API key",
                cmd.get_program()
            );
        }
    }

    #[test]
    fn explorer_gets_one_quoted_folder_and_refuses_what_it_would_split() {
        use std::path::Path;
        let arg = |p: &str| super::explorer_arg(Path::new(p)).ok();
        assert_eq!(
            arg(r"C:\Users\u\My Downloads").as_deref(),
            Some(r#""C:\Users\u\My Downloads""#)
        );
        assert_eq!(arg(r"C:\a\b\").as_deref(), Some(r#""C:\a\b""#));
        assert_eq!(arg("C:/a/b").as_deref(), Some(r#""C:\a\b""#));
        assert_eq!(arg(r"C:\").as_deref(), Some(r"C:\"));
        assert_eq!(
            arg(r"\\server\share\x").as_deref(),
            Some(r#""\\server\share\x""#)
        );
        // A comma Explorer would split on, a relative path, a rooted one without a drive.
        for p in [r"C:\a,b", r"C:\x\,", "dl", r"\tmp", "./x"] {
            assert!(super::explorer_arg(Path::new(p)).is_err(), "{p}");
        }
    }

    #[test]
    fn restrict_works_on_paths_over_260_chars() {
        let t = tempfile::tempdir().expect("tmp");
        let mut dir = t.path().to_path_buf();
        while dir.as_os_str().len() < 300 {
            dir.push("n".repeat(50));
        }
        std::fs::create_dir_all(&dir).expect("long mkdir");
        let file = dir.join("known_hosts");
        std::fs::write(&file, b"").expect("long write");
        super::restrict_dir(&dir);
        super::restrict_file(&file).expect("restrict_file on a long path");
        let expected = expected_sids();
        for p in [&dir, &file] {
            let d = dacl_of(p);
            assert!(d.protected, "{p:?}: {d:?}");
            assert_eq!(sorted_sids(&d), expected, "{p:?}");
        }
    }

    #[test]
    fn the_system_drive_supports_acls() {
        let sys = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .expect("SystemRoot");
        assert_eq!(super::acl::volume_supports_acls(&sys), Some(true));
        let t = tempfile::tempdir().expect("tmp");
        assert_eq!(
            super::acl::volume_supports_acls(&t.path().join("not-yet-created")),
            Some(true)
        );
    }

    #[test]
    fn restrict_dir_and_file_set_a_protected_three_sid_dacl() {
        let t = tempfile::tempdir().expect("tmp");
        let dir = t.path().join("d");
        std::fs::create_dir(&dir).expect("mkdir");
        let file = t.path().join("f");
        std::fs::write(&file, b"x").expect("write");
        super::restrict_dir(&dir);
        super::restrict_file(&file).expect("restrict_file");
        let expected = expected_sids();

        let d = dacl_of(&dir);
        assert!(d.protected, "{d:?}");
        assert_eq!(d.aces.len(), 3, "{d:?}");
        assert_eq!(sorted_sids(&d), expected);
        for a in &d.aces {
            assert_eq!(a.kind, 0, "ACCESS_ALLOWED_ACE_TYPE: {a:?}");
            assert_eq!(
                a.flags & (OBJECT_INHERIT | CONTAINER_INHERIT),
                OBJECT_INHERIT | CONTAINER_INHERIT,
                "{a:?}"
            );
            assert_eq!(
                a.mask,
                windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS,
                "{a:?}"
            );
        }

        let f = dacl_of(&file);
        assert!(f.protected, "{f:?}");
        assert_eq!(f.aces.len(), 3, "{f:?}");
        assert_eq!(sorted_sids(&f), expected);
        for a in &f.aces {
            assert_eq!(a.kind, 0);
            assert_eq!(
                a.flags & (OBJECT_INHERIT | CONTAINER_INHERIT),
                0,
                "file ACEs are not inheritable: {a:?}"
            );
        }
    }

    #[test]
    fn a_file_created_in_a_restricted_dir_inherits_only_the_three_sids() {
        let t = tempfile::tempdir().expect("tmp");
        let dir = t.path().join("d");
        std::fs::create_dir(&dir).expect("mkdir");
        super::restrict_dir(&dir);
        let file = dir.join("inner.db-wal");
        std::fs::write(&file, b"x").expect("write");
        let f = dacl_of(&file);
        assert!(!f.protected, "inherits from the directory: {f:?}");
        assert_eq!(sorted_sids(&f), expected_sids());
        for a in &f.aces {
            assert_eq!(a.kind, 0);
            assert_ne!(a.flags & INHERITED, 0, "{a:?}");
        }
    }
}

/// X11 forwarding is offered here (a TCP loopback display is owner-checked).
pub(super) fn x11_unavailable_reason() -> Option<&'static str> {
    None
}

/// Windows has no process sessions: every live descendant of the shell counts, on its console or
/// not (see `win_foreground::other_procs`).
pub(super) fn session_procs(shell_pid: u32) -> super::SessionProcs {
    win_foreground::other_procs(shell_pid)
}

/// Whether Windows says to keep motion down: Settings > Accessibility > Visual effects >
/// Animation effects off (`SPI_GETCLIENTAREAANIMATION`). A failed query means animations on.
pub(super) fn system_reduce_motion() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut on: windows_sys::core::BOOL = 1;
    // SAFETY: the parameter is a BOOL the call writes; no other pointer is passed.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut on as *mut windows_sys::core::BOOL).cast(),
            0,
        )
    };
    ok != 0 && on == 0
}

/// Whether Windows High Contrast mode is active (`SPI_GETHIGHCONTRAST` + `HCF_HIGHCONTRASTON`).
/// A failed query means high contrast is off.
pub(super) fn system_high_contrast() -> bool {
    use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};
    let mut hc = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: `hc` is a valid, properly sized `HIGHCONTRASTW` struct; the OS only reads `cbSize`
    // and writes `dwFlags` / `lpszDefaultScheme` (pointer into OS-managed static memory).
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            (&mut hc as *mut HIGHCONTRASTW).cast(),
            0,
        )
    };
    ok != 0 && (hc.dwFlags & HCF_HIGHCONTRASTON) != 0
}

pub(super) fn keychain_names() -> super::KeychainNames {
    super::KeychainNames {
        store: "Windows Credential Manager",
        protection: "your Windows sign-in",
        may_ask_unlock: false,
    }
}
