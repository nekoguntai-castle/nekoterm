//! The pure half of the owner check on a loopback TCP connection to the local X server: reading
//! the fields of a TCP table row (`MIB_TCPROW_OWNER_PID` on Windows) and finding the row of the
//! server side of one connection. Compiled on every OS so the rules are tested on Linux CI; only
//! the Windows backend calls it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};

/// One row of the owner-PID TCP table, fields as the OS stores them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TcpRow {
    /// IPv4 address, network byte order held in a `u32` (the first octet is the first byte in memory).
    pub local_addr: u32,
    /// Port in network byte order in the low 16 bits (the high 16 bits are not meaningful).
    pub local_port: u32,
    pub remote_addr: u32,
    pub remote_port: u32,
    /// `MIB_TCP_STATE`: 1 closed, 2 listen, 3 syn sent, 4 syn received, 5 established, 6 fin wait 1,
    /// 7 fin wait 2, 8 close wait, 9 closing, 10 last ack, 11 time wait, 12 delete TCB.
    pub state: u32,
    pub pid: u32,
}

/// A row that stands for a live connection with a real owner: SYN received up to last ACK, and a
/// process id. A closed, listening or TIME_WAIT row (its owner is 0 or a leftover) says nothing
/// about who holds the connection now.
fn is_live(r: &TcpRow) -> bool {
    r.pid != 0 && (4..=10).contains(&r.state)
}

/// What the table says about one connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// The one process that holds the server end.
    Pid(u32),
    /// No live row: the server closed the connection (or it never was there).
    Gone,
    /// Live rows of different processes: not decidable, so refused.
    Ambiguous,
}

/// What to do about a connection to the X server (pure; the Windows backend acts on it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Not loopback: a remote X server is the user's explicit choice.
    NotChecked,
    /// Look up who owns `server` for the connection from `client`.
    Check(SocketAddrV4, SocketAddrV4),
    /// Loopback over IPv6: the lookup is IPv4 only.
    UnsupportedV6(u16),
}

/// `server` and `client` are the two ends of a connected socket. IPv4-mapped IPv6 addresses
/// count as the IPv4 address they carry.
pub(crate) fn plan(server: SocketAddr, client: SocketAddr) -> Plan {
    let ip = server.ip().to_canonical();
    if !ip.is_loopback() {
        return Plan::NotChecked;
    }
    match (ip, client.ip().to_canonical()) {
        (IpAddr::V4(s), IpAddr::V4(c)) => Plan::Check(
            SocketAddrV4::new(s, server.port()),
            SocketAddrV4::new(c, client.port()),
        ),
        _ => Plan::UnsupportedV6(server.port()),
    }
}

/// The port of a table field: network order in the low 16 bits.
pub(crate) fn port_of(field: u32) -> u16 {
    let b = field.to_ne_bytes();
    u16::from_be_bytes([b[0], b[1]])
}

/// The address of a table field: the four bytes in memory are the octets.
pub(crate) fn addr_of(field: u32) -> Ipv4Addr {
    Ipv4Addr::from(field.to_ne_bytes())
}

/// The owner of the server side of the connection from `client` to `server`: the live rows whose
/// local endpoint is `server` and whose remote endpoint is `client` (the listener's own row has no
/// remote endpoint, the client's own row is the mirror image). Dead rows (TIME_WAIT, process id 0)
/// are skipped; if several live rows remain they must all name the same process.
pub(crate) fn server_owner(rows: &[TcpRow], server: SocketAddrV4, client: SocketAddrV4) -> Owner {
    let mut found: Option<u32> = None;
    for r in rows.iter().filter(|r| {
        is_live(r)
            && addr_of(r.local_addr) == *server.ip()
            && port_of(r.local_port) == server.port()
            && addr_of(r.remote_addr) == *client.ip()
            && port_of(r.remote_port) == client.port()
    }) {
        match found {
            None => found = Some(r.pid),
            Some(p) if p == r.pid => {}
            Some(_) => return Owner::Ambiguous,
        }
    }
    found.map_or(Owner::Gone, Owner::Pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A field as the OS stores an address or a port, built without the functions under test.
    fn field_addr(a: [u8; 4]) -> u32 {
        u32::from_ne_bytes(a)
    }
    fn field_port(p: u16) -> u32 {
        let b = p.to_be_bytes();
        u32::from_ne_bytes([b[0], b[1], 0, 0])
    }
    fn row(la: [u8; 4], lp: u16, ra: [u8; 4], rp: u16, pid: u32) -> TcpRow {
        row_in(la, lp, ra, rp, 5, pid)
    }
    fn row_in(la: [u8; 4], lp: u16, ra: [u8; 4], rp: u16, state: u32, pid: u32) -> TcpRow {
        TcpRow {
            state,
            local_addr: field_addr(la),
            local_port: field_port(lp),
            remote_addr: field_addr(ra),
            remote_port: field_port(rp),
            pid,
        }
    }
    fn sock(p: u16) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, p)
    }

    #[test]
    fn ports_are_network_order_in_the_low_16_bits() {
        // 6000 = 0x1770: in memory 0x17 0x70.
        assert_eq!(port_of(u32::from_ne_bytes([0x17, 0x70, 0, 0])), 6000);
        // The high 16 bits are ignored.
        assert_eq!(port_of(u32::from_ne_bytes([0x17, 0x70, 0xff, 0xff])), 6000);
        assert_eq!(port_of(field_port(49152)), 49152);
        assert_eq!(port_of(field_port(1)), 1);
        assert_eq!(
            addr_of(u32::from_ne_bytes([127, 0, 0, 1])),
            Ipv4Addr::LOCALHOST
        );
    }

    #[test]
    fn the_server_side_row_of_this_connection_is_found() {
        let rows = [
            // The listener (no remote endpoint).
            row([0, 0, 0, 0], 6000, [0, 0, 0, 0], 0, 100),
            // The client's own row of this connection: local and remote swapped.
            row([127, 0, 0, 1], 50000, [127, 0, 0, 1], 6000, 200),
            // The server's row of this connection.
            row([127, 0, 0, 1], 6000, [127, 0, 0, 1], 50000, 300),
            // Another client of the same server.
            row([127, 0, 0, 1], 6000, [127, 0, 0, 1], 50001, 301),
        ];
        assert_eq!(
            server_owner(&rows, sock(6000), sock(50000)),
            Owner::Pid(300)
        );
        assert_eq!(
            server_owner(&rows, sock(6000), sock(50001)),
            Owner::Pid(301)
        );
    }

    #[test]
    fn no_row_means_no_owner() {
        let rows = [
            row([127, 0, 0, 1], 50000, [127, 0, 0, 1], 6000, 200),
            row([0, 0, 0, 0], 6000, [0, 0, 0, 0], 0, 100),
        ];
        assert_eq!(server_owner(&rows, sock(6000), sock(50000)), Owner::Gone);
        assert_eq!(server_owner(&rows, sock(6001), sock(50000)), Owner::Gone);
        assert_eq!(server_owner(&[], sock(6000), sock(50000)), Owner::Gone);
        // A different address does not match even when the ports do.
        let other = [row([10, 0, 0, 5], 6000, [127, 0, 0, 1], 50000, 9)];
        assert_eq!(server_owner(&other, sock(6000), sock(50000)), Owner::Gone);
    }

    #[test]
    fn dead_rows_are_skipped_and_the_live_one_wins() {
        let l = [127, 0, 0, 1];
        let rows = [
            // A TIME_WAIT leftover of an earlier connection on the same ports (owner 0).
            row_in(l, 6000, l, 50000, 11, 0),
            // The same, with a stale pid.
            row_in(l, 6000, l, 50000, 11, 77),
            // Process id 0 on an otherwise live row.
            row_in(l, 6000, l, 50000, 5, 0),
            row_in(l, 6000, l, 50000, 5, 300),
        ];
        assert_eq!(
            server_owner(&rows, sock(6000), sock(50000)),
            Owner::Pid(300)
        );
        // Several live rows of one process are fine.
        let same = [
            row(l, 6000, l, 50000, 300),
            row_in(l, 6000, l, 50000, 8, 300),
        ];
        assert_eq!(
            server_owner(&same, sock(6000), sock(50000)),
            Owner::Pid(300)
        );
        // Only dead rows: gone.
        let dead = [
            row_in(l, 6000, l, 50000, 11, 0),
            row_in(l, 6000, l, 50000, 11, 77),
            row_in(l, 6000, l, 50000, 5, 0),
        ];
        assert_eq!(server_owner(&dead, sock(6000), sock(50000)), Owner::Gone);
    }

    #[test]
    fn live_rows_of_different_processes_are_refused() {
        let l = [127, 0, 0, 1];
        let rows = [row(l, 6000, l, 50000, 300), row(l, 6000, l, 50000, 301)];
        assert_eq!(
            server_owner(&rows, sock(6000), sock(50000)),
            Owner::Ambiguous
        );
    }

    #[test]
    fn only_loopback_is_checked_and_mapped_addresses_count_as_ipv4() {
        let sa = |s: &str| s.parse::<SocketAddr>().expect("test address");
        // A remote server: no lookup.
        assert_eq!(
            plan(sa("192.0.2.1:6000"), sa("192.0.2.9:50000")),
            Plan::NotChecked
        );
        assert_eq!(
            plan(sa("[2001:db8::1]:6000"), sa("[2001:db8::2]:50000")),
            Plan::NotChecked
        );
        // Loopback.
        assert_eq!(
            plan(sa("127.0.0.1:6000"), sa("127.0.0.1:50000")),
            Plan::Check(
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 6000),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 50000)
            )
        );
        // The whole 127/8 is loopback.
        assert!(matches!(
            plan(sa("127.1.2.3:6001"), sa("127.1.2.3:50000")),
            Plan::Check(..)
        ));
        // IPv4-mapped IPv6 is the IPv4 address it carries.
        assert_eq!(
            plan(
                sa("[::ffff:127.0.0.1]:6000"),
                sa("[::ffff:127.0.0.1]:50000")
            ),
            plan(sa("127.0.0.1:6000"), sa("127.0.0.1:50000"))
        );
        // IPv6 loopback cannot be looked up.
        assert_eq!(
            plan(sa("[::1]:6000"), sa("[::1]:50000")),
            Plan::UnsupportedV6(6000)
        );
    }
}
