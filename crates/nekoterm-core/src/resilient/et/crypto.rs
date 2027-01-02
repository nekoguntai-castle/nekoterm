//! The secretbox (XSalsa20-Poly1305) of the packets and the keyed BLAKE2b-256 proofs of the handshake.

use blake2::Blake2bMac;
use blake2::digest::consts::U32;
use blake2::digest::{KeyInit, Mac};
use poly1305::Poly1305;
use salsa20::XSalsa20;
use salsa20::cipher::{KeyIvInit, StreamCipher};
use zeroize::Zeroizing;

const TAG: usize = 16;
/// A direction ends here, far below where a nonce could repeat.
const LIMIT: u64 = 1 << 62;

type Mac256 = Blake2bMac<U32>;

/// The last byte of the nonce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    ToServer = 0,
    ToClient = 1,
}

/// One direction of a session: the key and the count of packets that used it. Only [`Cipher::seal`] and a successful
/// [`Cipher::open`] raise the count, so it is also the number of packets sent or received.
pub(super) struct Cipher {
    base: Zeroizing<[u8; 32]>,
    key: Zeroizing<[u8; 32]>,
    direction: Direction,
    count: u64,
}

fn stream(key: &[u8; 32], nonce: &[u8; 24]) -> (XSalsa20, Zeroizing<[u8; 32]>) {
    let mut cipher = XSalsa20::new(key.into(), nonce.into());
    let mut first = Zeroizing::new([0u8; 32]);
    cipher.apply_keystream(first.as_mut());
    (cipher, first)
}

impl Cipher {
    pub fn new(key: &[u8; 32], direction: Direction) -> Cipher {
        Cipher {
            base: Zeroizing::new(*key),
            key: Zeroizing::new(*key),
            direction,
            count: 0,
        }
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    fn nonce(&self, count: u64) -> [u8; 24] {
        let mut nonce = [0; 24];
        nonce[..8].copy_from_slice(&count.to_le_bytes());
        nonce[23] = self.direction as u8;
        nonce
    }

    /// `tag ‖ ciphertext`. `None`: this key is used up.
    pub fn seal(&mut self, plain: &[u8]) -> Option<Vec<u8>> {
        if self.count >= LIMIT {
            return None;
        }
        self.count += 1;
        let (mut cipher, mac_key) = stream(&self.key, &self.nonce(self.count));
        let mut out = vec![0; TAG + plain.len()];
        out[TAG..].copy_from_slice(plain);
        cipher.apply_keystream(&mut out[TAG..]);
        let tag = Poly1305::new((&*mac_key).into()).compute_unpadded(&out[TAG..]);
        out[..TAG].copy_from_slice(&tag);
        Some(out)
    }

    /// The plaintext of the next packet. `None`: it is not that packet, and nothing changed.
    pub fn open(&mut self, boxed: &[u8]) -> Option<Vec<u8>> {
        if self.count >= LIMIT {
            return None;
        }
        let (tag, body) = boxed.split_at_checked(TAG)?;
        let (mut cipher, mac_key) = stream(&self.key, &self.nonce(self.count + 1));
        let mut want = Poly1305::new((&*mac_key).into()).compute_unpadded(body);
        // Constant time: no early end at the first difference.
        let differ = want.iter().zip(tag).fold(0u8, |acc, (a, b)| acc | (a ^ b));
        want.fill(0);
        if std::hint::black_box(differ) != 0 {
            return None;
        }
        let mut out = body.to_vec();
        cipher.apply_keystream(&mut out);
        self.count += 1;
        Some(out)
    }

    /// A new key from the salt of a reset, counting from 0 again. The caller makes sure that a salt is used once.
    pub fn rekey(&mut self, salt: &[u8]) {
        if let Some(mac) = keyed(&self.base, salt) {
            self.key = Zeroizing::new(mac.finalize().into_bytes().into());
            self.count = 0;
        }
    }
}

fn keyed(key: &[u8; 32], message: &[u8]) -> Option<Mac256> {
    let mut mac = <Mac256 as KeyInit>::new_from_slice(key).ok()?;
    Mac::update(&mut mac, message);
    Some(mac)
}

fn joined(parts: &[&[u8]]) -> Vec<u8> {
    parts.join(&0u8)
}

/// What proves to the server that we hold the passkey.
pub(super) fn connect_proof(key: &[u8; 32], id: &str, challenge: &[u8], reset: bool) -> [u8; 32] {
    let message = joined(&[
        b"EternalTerminal connect auth v2",
        b"6",
        id.len().to_string().as_bytes(),
        id.as_bytes(),
        challenge.len().to_string().as_bytes(),
        challenge,
        if reset { b"1" } else { b"0" },
    ]);
    keyed(key, &message)
        .map(|mac| mac.finalize().into_bytes().into())
        .unwrap_or_default()
}

fn reset_message(id: &str, challenge: &[u8], status: u64, reset: bool, salt: &[u8]) -> Vec<u8> {
    joined(&[
        b"EternalTerminal reset decision v3",
        b"6",
        id.as_bytes(),
        challenge.len().to_string().as_bytes(),
        challenge,
        status.to_string().as_bytes(),
        if reset { b"1" } else { b"0" },
        salt.len().to_string().as_bytes(),
        salt,
    ])
}

/// Whether the server's answer to our challenge proof is from a holder of the passkey. Constant time.
pub(super) fn reset_proof_ok(
    key: &[u8; 32],
    id: &str,
    challenge: &[u8],
    status: u64,
    reset: bool,
    salt: &[u8],
    proof: &[u8],
) -> bool {
    keyed(key, &reset_message(id, challenge, status, reset, salt))
        .is_some_and(|mac| mac.verify_slice(proof).is_ok())
}

/// The proof a server would send, for the tests' stand-in server.
#[cfg(test)]
pub(super) fn reset_proof(
    key: &[u8; 32],
    id: &str,
    challenge: &[u8],
    status: u64,
    reset: bool,
    salt: &[u8],
) -> Vec<u8> {
    keyed(key, &reset_message(id, challenge, status, reset, salt))
        .map(|mac| mac.finalize().into_bytes().to_vec())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";

    #[test]
    fn what_is_sealed_opens_in_order_and_only_once() {
        let mut tx = Cipher::new(KEY, Direction::ToServer);
        let mut rx = Cipher::new(KEY, Direction::ToServer);
        let (a, b) = (tx.seal(b"first").unwrap(), tx.seal(b"first").unwrap());
        assert_ne!(a, b, "the count is the nonce");
        assert_eq!(rx.open(&b), None);
        assert_eq!(rx.open(&a).unwrap(), b"first");
        assert_eq!(rx.open(&a), None);
        let mut broken = b.clone();
        broken[20] ^= 1;
        assert_eq!(rx.open(&broken), None);
        assert_eq!(rx.open(&b[..10]), None);
        assert_eq!(rx.count(), 1);
        assert_eq!(rx.open(&b).unwrap(), b"first");
        assert_eq!((tx.count(), rx.count()), (2, 2));
        // The other direction is another nonce.
        let mut other = Cipher::new(KEY, Direction::ToClient);
        assert_eq!(other.open(&a), None);
    }

    /// Recorded from `etserver` 7.1.1 with a throwaway key: its answer to our proof and its first packet.
    #[test]
    fn the_recorded_vector_of_a_real_server() {
        let vector: std::collections::HashMap<&str, &str> =
            include_str!("testdata/et-7.1.1.vector")
                .lines()
                .filter_map(|l| l.split_once(' '))
                .collect();
        let hex = |name: &str| -> Vec<u8> {
            let s = vector[name];
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        };
        let key: [u8; 32] = vector["passkey"].as_bytes().try_into().unwrap();
        let (id, challenge) = (vector["id"], hex("challenge"));
        let status = vector["status"].parse().unwrap();
        let proof = hex("reset_proof");
        assert!(reset_proof_ok(
            &key,
            id,
            &challenge,
            status,
            false,
            &[],
            &proof
        ));
        assert!(!reset_proof_ok(
            &key,
            id,
            &challenge,
            status,
            true,
            &[],
            &proof
        ));
        assert!(!reset_proof_ok(&key, id, &challenge, 2, false, &[], &proof));
        assert_ne!(
            connect_proof(&key, id, &challenge, false),
            connect_proof(&key, id, &challenge, true)
        );
        // encrypted = 1, type 252 (the initial response), then the box around an empty message.
        let packet = hex("first_packet");
        assert_eq!(packet[..2], [1, 252]);
        let mut server = Cipher::new(&key, Direction::ToClient);
        assert_eq!(server.open(&packet[2..]).unwrap(), b"");
    }

    #[test]
    fn a_reset_gives_a_new_key_from_the_salt() {
        let mut a = Cipher::new(KEY, Direction::ToServer);
        let old = a.seal(b"x").unwrap();
        a.rekey(&[7; 32]);
        assert_eq!(a.count(), 0);
        assert_ne!(a.seal(b"x").unwrap(), old);
        a.rekey(&[7; 32]);
        let mut b = Cipher::new(KEY, Direction::ToServer);
        b.rekey(&[7; 32]);
        assert_eq!(b.open(&a.seal(b"y").unwrap()).unwrap(), b"y");
    }
}
