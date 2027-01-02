//! The datagram layer: `seq ‖ AES-128-OCB3(plaintext) ‖ tag`.
//!
//! The nonce is four zero bytes and the eight bytes of `seq`: its top bit is the direction, the rest counts up from 0.
//! The counter belongs to [`Cipher`], and only [`Cipher::seal`] moves it, so a nonce is not used twice however often the
//! socket under it changes.

use crate::resilient::SessionKey;
use aes::Aes128;
use ocb3::Ocb3;
use ocb3::aead::{Aead, KeyInit, consts::U12};

/// `seq`, then the tag after the ciphertext.
pub(super) const OVERHEAD: usize = 8 + 16;
/// The direction bit of `seq`: set on what the server sends.
const FROM_SERVER: u64 = 1 << 63;
/// After this many datagrams the session ends. Far beyond any real session.
const SEQ_LIMIT: u64 = 1 << 62;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    Client,
    /// Tests play the server.
    #[cfg_attr(not(test), allow(dead_code))]
    Server,
}

/// No datagram can be made any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Exhausted;

pub(super) struct Cipher {
    ocb: Ocb3<Aes128, U12>,
    side: Side,
    next: u64,
}

fn nonce(seq: [u8; 8]) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&seq);
    n
}

impl Cipher {
    pub fn new(key: &SessionKey, side: Side) -> Self {
        Cipher {
            ocb: Ocb3::new(&(*key.bytes()).into()),
            side,
            next: 0,
        }
    }

    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, Exhausted> {
        if self.next >= SEQ_LIMIT {
            return Err(Exhausted);
        }
        let direction = match self.side {
            Side::Client => 0,
            Side::Server => FROM_SERVER,
        };
        let seq = (self.next | direction).to_be_bytes();
        // Taken before anything can fail: a number is spent once it has been chosen.
        self.next += 1;
        let sealed = self
            .ocb
            .encrypt(&nonce(seq).into(), plaintext)
            .map_err(|_| Exhausted)?;
        let mut out = Vec::with_capacity(8 + sealed.len());
        out.extend_from_slice(&seq);
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    /// The counter of `seq` and the plaintext, if this is an authentic datagram from the other side. Nothing of it is
    /// read before the tag is checked.
    pub fn open(&self, datagram: &[u8]) -> Option<(u64, Vec<u8>)> {
        if datagram.len() < OVERHEAD {
            return None;
        }
        let (seq_bytes, sealed) = datagram.split_first_chunk::<8>()?;
        let seq = u64::from_be_bytes(*seq_bytes);
        let from_server = seq & FROM_SERVER != 0;
        if from_server != (self.side == Side::Client) {
            return None;
        }
        let plain = self.ocb.decrypt(&nonce(*seq_bytes).into(), sealed).ok()?;
        Some((seq & !FROM_SERVER, plain))
    }

    #[cfg(test)]
    pub fn set_next(&mut self, next: u64) {
        self.next = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    fn key() -> SessionKey {
        SessionKey::new(*b"0123456789abcdef")
    }

    /// RFC 7253, appendix A, sample results without associated data.
    #[test]
    fn the_primitive_matches_rfc_7253() {
        let ocb: Ocb3<Aes128, U12> =
            Ocb3::new_from_slice(&hex("000102030405060708090A0B0C0D0E0F")).unwrap();
        for (nonce, plain, sealed) in [
            (
                "BBAA99887766554433221100",
                "",
                "785407BFFFC8AD9EDCC5520AC9111EE6",
            ),
            (
                "BBAA99887766554433221103",
                "0001020304050607",
                "45DD69F8F5AAE72414054CD1F35D82760B2CD00D2F99BFA9",
            ),
        ] {
            let n: [u8; 12] = hex(nonce).try_into().unwrap();
            let got = ocb.encrypt(&n.into(), hex(plain).as_slice()).unwrap();
            assert_eq!(got, hex(sealed));
        }
    }

    #[test]
    fn a_datagram_opens_only_on_the_other_side_and_unchanged() {
        let mut client = Cipher::new(&key(), Side::Client);
        let server = Cipher::new(&key(), Side::Server);
        let d = client.seal(b"hello").unwrap();
        assert_eq!(d.len(), 5 + OVERHEAD);
        assert_eq!(server.open(&d), Some((0, b"hello".to_vec())));
        // A datagram of our own sent back to us.
        assert_eq!(client.open(&d), None);
        for at in [0, 7, 8, d.len() - 1] {
            let mut bad = d.clone();
            bad[at] ^= 1;
            assert_eq!(server.open(&bad), None, "byte {at}");
        }
        for len in 0..OVERHEAD {
            assert_eq!(server.open(&d[..len]), None);
        }
        let other = Cipher::new(&SessionKey::new([9; 16]), Side::Server);
        assert_eq!(other.open(&d), None);
    }

    #[test]
    fn the_counter_only_rises_and_ends() {
        let mut c = Cipher::new(&key(), Side::Client);
        let seqs: Vec<u64> = (0..3)
            .map(|_| u64::from_be_bytes(c.seal(b"").unwrap()[..8].try_into().unwrap()))
            .collect();
        assert_eq!(seqs, [0, 1, 2]);
        c.set_next(SEQ_LIMIT - 1);
        assert!(c.seal(b"").is_ok());
        assert_eq!(c.seal(b""), Err(Exhausted));
        assert_eq!(c.seal(b""), Err(Exhausted));
    }
}
