//! Windows only: who owns the server end of a loopback TCP connection to the local X server.
//!
//! A TCP display (`127.0.0.1:6000+n`) has no owner check of its own: on a machine with several
//! users, another user's process could be listening there and would receive the X traffic, the
//! authorization cookie included. After the connection is made, this looks up the server side of
//! that very connection in the TCP table (so there is no check-then-connect race), takes its
//! owning process and compares that process's user SID with ours. Anything that cannot be
//! established is a refusal.

use std::io;
use std::net::SocketAddrV4;

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

use super::acl;
use crate::platform::x11_peer::{Owner, TcpRow, server_owner};
use crate::winjob::OwnedHandle;

/// Reads of the table that may find it too small (it can grow between the size query and the read).
const MAX_TABLE_TRIES: usize = 8;
/// Room added to a reported size for connections that appear meanwhile.
const SLACK_ROWS: usize = 64;

/// The server of `client`'s connection (`server` is the address it connected to) must be owned by
/// the user this process runs as.
pub(super) fn check_owner(server: SocketAddrV4, client: SocketAddrV4) -> io::Result<()> {
    let refuse = |why: &str| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "the X server on port {} belongs to another user or could not be checked ({why})",
                server.port()
            ),
        )
    };
    let rows = tcp_rows().map_err(|e| refuse(&format!("reading the TCP table: {e}")))?;
    let pid = match server_owner(&rows, server, client) {
        Owner::Pid(p) => p,
        Owner::Gone => {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the X server closed the connection before it could be checked",
            ));
        }
        Owner::Ambiguous => return Err(refuse("several processes claim this connection")),
    };
    let theirs = process_user(pid).map_err(|e| refuse(&e.to_string()))?;
    let mine = acl::current_user().map_err(|e| refuse(&format!("our own user: {e}")))?;
    if theirs.equals(&mine) {
        Ok(())
    } else {
        Err(refuse("another account owns the listener"))
    }
}

/// The user SID of process `pid`; fails when the process or its token cannot be opened (another
/// user's process usually gives access denied; so does an elevated process, for a normal one).
fn process_user(pid: u32) -> io::Result<acl::Sid> {
    // SAFETY: plain call; the returned handle (or null) is owned by the guard.
    let process =
        OwnedHandle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) });
    if !process.is_valid() {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(
            e.kind(),
            format!("opening process {pid}: {e}"),
        ));
    }
    let mut token = std::ptr::null_mut();
    // SAFETY: `process` is a valid process handle; `token` receives a handle we own.
    if unsafe { OpenProcessToken(process.raw(), TOKEN_QUERY, &mut token) } == 0 {
        let e = io::Error::last_os_error();
        let msg = if e.raw_os_error() == i32::try_from(ERROR_ACCESS_DENIED).ok() {
            format!(
                "reading the token of process {pid}: access denied; an X server running as \
                 administrator cannot be checked from a normal process: start it without \
                 \"Run as administrator\""
            )
        } else {
            format!("reading the token of process {pid}: {e}")
        };
        return Err(io::Error::new(e.kind(), msg));
    }
    let token = OwnedHandle::new(token);
    acl::token_user(&token)
}

/// The IPv4 connection table with owning process ids. The buffer is 8-aligned and sized by the OS
/// (a bounded retry loop: the table can grow between the size query and the read).
fn tcp_rows() -> io::Result<Vec<TcpRow>> {
    let mut buf: Vec<u64> = Vec::new();
    let mut size: u32 = 0;
    for _ in 0..MAX_TABLE_TRIES {
        let ptr = if buf.is_empty() {
            std::ptr::null_mut()
        } else {
            buf.as_mut_ptr().cast()
        };
        // SAFETY: `ptr` is null with `size` 0, or points at `size` writable bytes.
        let r = unsafe {
            GetExtendedTcpTable(
                ptr,
                &mut size,
                0,
                u32::from(AF_INET),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if r == NO_ERROR {
            return parse(&buf, size);
        }
        if r != ERROR_INSUFFICIENT_BUFFER {
            return Err(io::Error::from_raw_os_error(i32::try_from(r).unwrap_or(-1)));
        }
        let want = (size as usize)
            .saturating_add(SLACK_ROWS * std::mem::size_of::<MIB_TCPROW_OWNER_PID>());
        buf = vec![0u64; want.div_ceil(8)];
        size = u32::try_from(buf.len() * 8).unwrap_or(u32::MAX);
    }
    Err(io::Error::other("the TCP table kept changing size"))
}

/// Rows of a `MIB_TCPTABLE_OWNER_PID` in `buf` (`used` bytes valid): a `u32` count, then the rows.
fn parse(buf: &[u64], used: u32) -> io::Result<Vec<TcpRow>> {
    let bad = || io::Error::other("the TCP table is malformed");
    let row_size = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    let used = (used as usize).min(buf.len() * 8);
    if used < 4 {
        return Err(bad());
    }
    let base = buf.as_ptr().cast::<u8>();
    // SAFETY: at least 4 bytes are inside `buf`.
    let count = unsafe { base.cast::<u32>().read_unaligned() } as usize;
    let end = count
        .checked_mul(row_size)
        .and_then(|n| n.checked_add(4))
        .ok_or_else(bad)?;
    if end > used {
        return Err(bad());
    }
    let mut rows = Vec::with_capacity(count);
    for i in 0..count {
        // SAFETY: row `i` lies within the first `end <= used` bytes of `buf`.
        let r = unsafe {
            base.add(4 + i * row_size)
                .cast::<MIB_TCPROW_OWNER_PID>()
                .read_unaligned()
        };
        rows.push(TcpRow {
            local_addr: r.dwLocalAddr,
            local_port: r.dwLocalPort,
            remote_addr: r.dwRemoteAddr,
            remote_port: r.dwRemotePort,
            state: r.dwState,
            pid: r.dwOwningPid,
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    fn v4(a: SocketAddr) -> SocketAddrV4 {
        match a {
            SocketAddr::V4(a) => a,
            SocketAddr::V6(_) => panic!("expected IPv4"),
        }
    }

    #[tokio::test]
    async fn our_own_listener_passes() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let c = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (_s, _) = l.accept().await.unwrap();
        check_owner(v4(c.peer_addr().unwrap()), v4(c.local_addr().unwrap()))
            .expect("this process owns the listener");
    }

    #[tokio::test]
    async fn the_seam_function_passes_for_our_own_listener() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        // Also through the IPv4-mapped spelling.
        let ip = std::net::Ipv4Addr::LOCALHOST;
        let s = crate::platform::connect_x11_tcp(ip.into(), port)
            .await
            .expect("own listener");
        assert!(s.nodelay().unwrap());
        crate::platform::connect_x11_tcp(ip.to_ipv6_mapped().into(), port)
            .await
            .expect("own listener, mapped");
    }

    #[tokio::test]
    async fn an_ipv6_loopback_server_is_refused_with_a_hint() {
        // Skipped where the machine has no IPv6 loopback.
        let Ok(l) = tokio::net::TcpListener::bind("[::1]:0").await else {
            return;
        };
        let port = l.local_addr().unwrap().port();
        let e = crate::platform::connect_x11_tcp(std::net::Ipv6Addr::LOCALHOST.into(), port)
            .await
            .expect_err("IPv6 loopback");
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(e.to_string().contains("127.0.0.1"), "{e}");
    }

    #[tokio::test]
    async fn a_remote_address_is_not_looked_up() {
        // A documentation address (TEST-NET-1) never answers, so the connect itself fails or
        // times out: it must not be turned into an owner-check error.
        let r = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            crate::platform::connect_x11_tcp(std::net::Ipv4Addr::new(192, 0, 2, 1).into(), 6000),
        )
        .await;
        if let Ok(Err(e)) = r {
            assert!(!e.to_string().contains("another user"), "{e}");
        }
    }

    #[tokio::test]
    async fn a_connection_that_is_not_in_the_table_is_refused() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let c = tokio::net::TcpStream::connect(l.local_addr().unwrap())
            .await
            .unwrap();
        // Same server, but a client port that does not exist.
        let server = v4(c.peer_addr().unwrap());
        let mut client = v4(c.local_addr().unwrap());
        client.set_port(if client.port() == 1 { 2 } else { 1 });
        let e = check_owner(server, client).expect_err("no row");
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
        assert!(
            e.to_string()
                .contains("closed the connection before it could be checked"),
            "{e}"
        );
    }

    #[test]
    fn a_pid_that_cannot_be_opened_is_refused_and_named() {
        // Process id 0 is the idle process: OpenProcess refuses it.
        let e = process_user(0).err().expect("pid 0 cannot be opened");
        assert!(e.to_string().contains("opening process 0"), "{e}");
    }

    #[test]
    fn the_system_process_is_not_us() {
        // Process id 4 is System: it cannot be read from a normal process, or it is another user.
        let mine = acl::current_user().expect("own user");
        match process_user(4) {
            Err(_) => {}
            Ok(sid) => assert!(!sid.equals(&mine)),
        }
    }
}
