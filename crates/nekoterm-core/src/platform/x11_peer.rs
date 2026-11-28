//! The pure half of the owner check on a loopback TCP connection to the local X server: reading
//! the fields of a TCP table row (`MIB_TCPROW_OWNER_PID` on Windows) and finding the row of the
//! server side of one connection. Compiled on every OS so the rules are tested on Linux CI; only
//! the Windows backend calls it.

use std::net::{Ipv4Addr, SocketAddrV4};

/// One row of the owner-PID TCP table, fields as the OS stores them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TcpRow {
    /// IPv4 address, network byte order held in a `u32` (the first octet is the first byte in memory).
    pub local_addr: u32,
    /// Port in network byte order in the low 16 bits (the high 16 bits are not meaningful).
    pub local_port: u32,
    pub remote_addr: u32,
    pub remote_port: u32,
    pub pid: u32,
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

/// The owning process of the server side of the connection from `client` to `server`: the row
/// whose local endpoint is `server` and whose remote endpoint is `client`. `None`: no such row
/// (the listener's own row has no remote endpoint, the client's own row is the mirror image).
pub(crate) fn server_pid(
    rows: &[TcpRow],
    server: SocketAddrV4,
    client: SocketAddrV4,
) -> Option<u32> {
    rows.iter()
        .find(|r| {
            addr_of(r.local_addr) == *server.ip()
                && port_of(r.local_port) == server.port()
                && addr_of(r.remote_addr) == *client.ip()
                && port_of(r.remote_port) == client.port()
        })
        .map(|r| r.pid)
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
        TcpRow {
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
        assert_eq!(server_pid(&rows, sock(6000), sock(50000)), Some(300));
        assert_eq!(server_pid(&rows, sock(6000), sock(50001)), Some(301));
    }

    #[test]
    fn no_row_means_no_owner() {
        let rows = [
            row([127, 0, 0, 1], 50000, [127, 0, 0, 1], 6000, 200),
            row([0, 0, 0, 0], 6000, [0, 0, 0, 0], 0, 100),
        ];
        assert_eq!(server_pid(&rows, sock(6000), sock(50000)), None);
        assert_eq!(server_pid(&rows, sock(6001), sock(50000)), None);
        assert_eq!(server_pid(&[], sock(6000), sock(50000)), None);
        // A different address does not match even when the ports do.
        let other = [row([10, 0, 0, 5], 6000, [127, 0, 0, 1], 50000, 9)];
        assert_eq!(server_pid(&other, sock(6000), sock(50000)), None);
    }
}
