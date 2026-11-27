//! The first bytes an X client sends: the connection setup (X11 protocol, "Connection Setup").
//!
//! ```text
//!  1  byte order: 'B' (0x42, big endian) or 'l' (0x6c, little endian)
//!  1  unused
//!  2  protocol major version        (in that byte order)
//!  2  protocol minor version
//!  2  n, length of the authorization protocol name
//!  2  d, length of the authorization protocol data
//!  2  unused
//!  n  name, padded to a multiple of 4
//!  d  data, padded to a multiple of 4
//! ```
//!
//! A remote client sends the *fake* cookie here. [`parse`] reads it with hard limits, [`check`]
//! compares it in constant time, and [`rewrite`] builds the setup that goes to the local X
//! server with the real authorization in its place. Everything after the setup is left alone.
//! Pure functions, no I/O.

use std::fmt;
use zeroize::Zeroizing;

pub(crate) const COOKIE_PROTOCOL: &[u8] = b"MIT-MAGIC-COOKIE-1";
/// Longest authorization protocol name and data a setup may carry. A real one is 18 and 16
/// bytes; anything near these limits is not an X client.
pub(crate) const MAX_NAME: usize = 256;
pub(crate) const MAX_DATA: usize = 256;
const HEADER: usize = 12;
/// No setup is longer than this.
pub(crate) const MAX_SETUP: usize = HEADER + MAX_NAME + MAX_DATA;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ByteOrder {
    Big,
    Little,
}

impl ByteOrder {
    fn u16(self, b: [u8; 2]) -> u16 {
        match self {
            ByteOrder::Big => u16::from_be_bytes(b),
            ByteOrder::Little => u16::from_le_bytes(b),
        }
    }
    fn put(self, v: u16) -> [u8; 2] {
        match self {
            ByteOrder::Big => v.to_be_bytes(),
            ByteOrder::Little => v.to_le_bytes(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SetupError {
    /// The first byte is neither 'B' nor 'l': not an X11 client.
    BadByteOrder(u8),
    NameTooLong(usize),
    DataTooLong(usize),
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SetupError::BadByteOrder(b) => write!(f, "not an X11 setup (first byte {b:#04x})"),
            SetupError::NameTooLong(n) => {
                write!(f, "authorization protocol name of {n} bytes is too long")
            }
            SetupError::DataTooLong(n) => {
                write!(f, "authorization data of {n} bytes is too long")
            }
        }
    }
}

/// A parsed setup. The data is what the client presented as its cookie: zeroed on drop and
/// never printed.
pub(crate) struct Setup {
    pub order: ByteOrder,
    /// Bytes 0..6 of the setup as sent (byte order, unused, protocol version).
    head: [u8; 6],
    pub name: Vec<u8>,
    pub data: Zeroizing<Vec<u8>>,
    /// How many bytes of the input the setup occupied; what follows is protocol traffic.
    pub len: usize,
}

impl fmt::Debug for Setup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Setup")
            .field("order", &self.order)
            .field("name_len", &self.name.len())
            .field("data", &"***")
            .field("len", &self.len)
            .finish()
    }
}

fn pad4(n: usize) -> usize {
    (n + 3) & !3
}

/// Parse a setup from the start of `buf`. `Ok(None)` means more bytes are needed; an error means
/// the bytes can never become an acceptable setup (decided as early as the bytes allow, so a
/// client cannot make us buffer a large "setup").
pub(crate) fn parse(buf: &[u8]) -> Result<Option<Setup>, SetupError> {
    let order = match buf.first() {
        None => return Ok(None),
        Some(b'B') => ByteOrder::Big,
        Some(b'l') => ByteOrder::Little,
        Some(b) => return Err(SetupError::BadByteOrder(*b)),
    };
    if buf.len() < HEADER {
        return Ok(None);
    }
    let n = usize::from(order.u16([buf[6], buf[7]]));
    let d = usize::from(order.u16([buf[8], buf[9]]));
    if n > MAX_NAME {
        return Err(SetupError::NameTooLong(n));
    }
    if d > MAX_DATA {
        return Err(SetupError::DataTooLong(d));
    }
    let total = HEADER + pad4(n) + pad4(d);
    if buf.len() < total {
        return Ok(None);
    }
    let name_at = HEADER;
    let data_at = HEADER + pad4(n);
    let mut head = [0u8; 6];
    head.copy_from_slice(&buf[..6]);
    Ok(Some(Setup {
        order,
        head,
        name: buf[name_at..name_at + n].to_vec(),
        data: Zeroizing::new(buf[data_at..data_at + d].to_vec()),
        len: total,
    }))
}

/// Constant-time equality of two byte strings of public length.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Accept,
    /// The client did not use `MIT-MAGIC-COOKIE-1` (including: no authorization at all).
    WrongProtocol,
    /// The cookie is not the one we handed to the server.
    WrongCookie,
}

/// Does the setup present our fake cookie?
pub(crate) fn check(setup: &Setup, fake: &[u8]) -> Verdict {
    if setup.name != COOKIE_PROTOCOL {
        return Verdict::WrongProtocol;
    }
    // The protocol name is not secret and a wrong one returns early, above. Only the cookie
    // comparison needs to take the same time wherever the first differing byte is.
    if ct_eq(&setup.data, fake) {
        Verdict::Accept
    } else {
        Verdict::WrongCookie
    }
}

/// The setup for the local X server: the client's byte order and protocol version, with `name`
/// and `data` as the authorization. Zeroed on drop (it carries the real cookie).
pub(crate) fn rewrite(setup: &Setup, name: &[u8], data: &[u8]) -> Zeroizing<Vec<u8>> {
    build(setup.order, setup.head, name, data)
}

/// A fresh setup (the SECURITY extension client): protocol 11.0 in little-endian order.
pub(crate) fn build_new(name: &[u8], data: &[u8]) -> Zeroizing<Vec<u8>> {
    build(ByteOrder::Little, [b'l', 0, 11, 0, 0, 0], name, data)
}

fn build(order: ByteOrder, head: [u8; 6], name: &[u8], data: &[u8]) -> Zeroizing<Vec<u8>> {
    // Lengths come from our own sources (a constant, the authority file with its own cap), so
    // the conversion cannot fail; a clamp keeps it total anyway.
    let n = u16::try_from(name.len()).unwrap_or(u16::MAX);
    let d = u16::try_from(data.len()).unwrap_or(u16::MAX);
    let mut out = Zeroizing::new(Vec::with_capacity(
        HEADER + pad4(name.len()) + pad4(data.len()),
    ));
    out.extend_from_slice(&head);
    out.extend_from_slice(&order.put(n));
    out.extend_from_slice(&order.put(d));
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(name);
    out.resize(HEADER + pad4(name.len()), 0);
    out.extend_from_slice(data);
    let end = out.len().div_ceil(4) * 4;
    out.resize(end, 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];

    fn client_setup(order: ByteOrder, name: &[u8], data: &[u8]) -> Vec<u8> {
        let head = match order {
            ByteOrder::Big => [b'B', 0, 0, 11, 0, 0],
            ByteOrder::Little => [b'l', 0, 11, 0, 0, 0],
        };
        build(order, head, name, data).to_vec()
    }

    #[test]
    fn both_byte_orders_parse_with_padding() {
        for order in [ByteOrder::Big, ByteOrder::Little] {
            let wire = client_setup(order, COOKIE_PROTOCOL, &FAKE);
            // 12 + 20 (18 padded) + 16.
            assert_eq!(wire.len(), 48);
            let s = parse(&wire).expect("ok").expect("complete");
            assert_eq!(s.order, order);
            assert_eq!(s.name, COOKIE_PROTOCOL);
            assert_eq!(&s.data[..], &FAKE);
            assert_eq!(s.len, 48);
            assert_eq!(check(&s, &FAKE), Verdict::Accept);
        }
    }

    #[test]
    fn odd_lengths_are_padded_to_four() {
        let wire = client_setup(ByteOrder::Little, b"abc", b"12345");
        // 12 + 4 + 8
        assert_eq!(wire.len(), 24);
        let s = parse(&wire).expect("ok").expect("complete");
        assert_eq!(s.name, b"abc");
        assert_eq!(&s.data[..], b"12345");
    }

    #[test]
    fn trailing_protocol_bytes_are_not_part_of_the_setup() {
        let mut wire = client_setup(ByteOrder::Big, COOKIE_PROTOCOL, &FAKE);
        let setup_len = wire.len();
        wire.extend_from_slice(&[0x62, 0, 4, 0, 1, 2, 3, 4]);
        let s = parse(&wire).expect("ok").expect("complete");
        assert_eq!(s.len, setup_len);
    }

    #[test]
    fn every_truncation_asks_for_more_and_never_panics() {
        for order in [ByteOrder::Big, ByteOrder::Little] {
            let wire = client_setup(order, COOKIE_PROTOCOL, &FAKE);
            for cut in 0..wire.len() {
                assert!(
                    parse(&wire[..cut])
                        .expect("a prefix is not an error")
                        .is_none(),
                    "cut at {cut}"
                );
            }
            assert!(parse(&wire).expect("ok").is_some());
        }
    }

    #[test]
    fn empty_authorization_parses_and_is_refused_by_check() {
        let wire = client_setup(ByteOrder::Little, b"", b"");
        assert_eq!(wire.len(), 12);
        let s = parse(&wire).expect("ok").expect("complete");
        assert_eq!(check(&s, &FAKE), Verdict::WrongProtocol);
    }

    #[test]
    fn oversize_is_refused_from_the_header_alone() {
        for order in [ByteOrder::Big, ByteOrder::Little] {
            let mut h = vec![0u8; 12];
            h[0] = if order == ByteOrder::Big { b'B' } else { b'l' };
            h[6..8].copy_from_slice(&order.put(MAX_NAME as u16 + 1));
            assert!(matches!(
                parse(&h),
                Err(SetupError::NameTooLong(n)) if n == MAX_NAME + 1
            ));
            let mut h = vec![0u8; 12];
            h[0] = if order == ByteOrder::Big { b'B' } else { b'l' };
            h[8..10].copy_from_slice(&order.put(65535));
            assert!(matches!(parse(&h), Err(SetupError::DataTooLong(65535))));
        }
        // The limit itself is fine.
        let wire = client_setup(ByteOrder::Little, &[b'x'; MAX_NAME], &[7; MAX_DATA]);
        assert_eq!(wire.len(), MAX_SETUP);
        assert!(parse(&wire).expect("ok").is_some());
    }

    #[test]
    fn not_an_x_client() {
        assert_eq!(
            parse(b"GET / HTTP/1.1\r\n").err(),
            Some(SetupError::BadByteOrder(b'G'))
        );
        assert_eq!(parse(&[0u8; 20]).err(), Some(SetupError::BadByteOrder(0)));
        assert!(matches!(parse(b""), Ok(None)));
    }

    #[test]
    fn wrong_cookie_and_wrong_protocol() {
        let mut bad = FAKE;
        bad[15] ^= 1;
        let s = parse(&client_setup(ByteOrder::Little, COOKIE_PROTOCOL, &bad))
            .expect("ok")
            .expect("c");
        assert_eq!(check(&s, &FAKE), Verdict::WrongCookie);
        // Right cookie, wrong protocol name.
        let s = parse(&client_setup(
            ByteOrder::Little,
            b"XDM-AUTHORIZATION-1",
            &FAKE,
        ))
        .expect("ok")
        .expect("c");
        assert_eq!(check(&s, &FAKE), Verdict::WrongProtocol);
        // A cookie of another length, and a prefix of the right one.
        for data in [&FAKE[..15], &[FAKE.as_slice(), &[0]].concat()[..]] {
            let s = parse(&client_setup(ByteOrder::Little, COOKIE_PROTOCOL, data))
                .expect("ok")
                .expect("c");
            assert_eq!(check(&s, &FAKE), Verdict::WrongCookie);
        }
    }

    #[test]
    fn rewrite_replaces_only_the_authorization() {
        for order in [ByteOrder::Big, ByteOrder::Little] {
            let real = [0xAAu8; 16];
            let wire = client_setup(order, COOKIE_PROTOCOL, &FAKE);
            let s = parse(&wire).expect("ok").expect("c");
            let out = rewrite(&s, COOKIE_PROTOCOL, &real);
            let back = parse(&out).expect("ok").expect("c");
            assert_eq!(back.order, order);
            assert_eq!(&back.data[..], &real);
            assert_eq!(back.name, COOKIE_PROTOCOL);
            // Version bytes carried over.
            assert_eq!(out[..6], wire[..6]);
            // The fake cookie is gone.
            assert!(!out.windows(16).any(|w| w == FAKE));
            // No authorization at all.
            let none = rewrite(&s, b"", b"");
            assert_eq!(none.len(), 12);
            let back = parse(&none).expect("ok").expect("c");
            assert!(back.name.is_empty() && back.data.is_empty());
        }
    }

    #[test]
    fn debug_hides_the_cookie() {
        let s = parse(&client_setup(ByteOrder::Little, COOKIE_PROTOCOL, &FAKE))
            .expect("ok")
            .expect("c");
        let text = format!("{s:?}");
        assert!(text.contains("***"));
        assert!(!text.contains("[1, 2, 3"));
    }

    #[test]
    fn constant_time_compare_semantics() {
        assert!(ct_eq(b"", b""));
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }
}
