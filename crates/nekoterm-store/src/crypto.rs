//! Crypto primitives shared by the vault and the encrypted export section.
//!
//! * KDF: Argon2id (RFC 9106), 32-byte output.
//! * AEAD: XChaCha20-Poly1305 with a fresh random 192-bit nonce per message, so
//!   random nonces are safe without a counter. The associated data binds each
//!   ciphertext to its location (owner and slot), so rows cannot be swapped.

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::error::{Error, Result};
use crate::util::random_bytes;

pub const KEY_LEN: usize = 32;
pub const SALT_LEN: usize = 16;
pub const NONCE_LEN: usize = 24;

pub type Key = Zeroizing<[u8; KEY_LEN]>;

/// Argon2id cost parameters. They are stored next to the salt, so they can be
/// raised later without breaking existing data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

impl Default for KdfParams {
    /// 64 MiB, 3 passes, 1 lane: well above the OWASP minimum, ~0.1-0.3 s on a desktop.
    fn default() -> Self {
        KdfParams {
            m_kib: 64 * 1024,
            t: 3,
            p: 1,
        }
    }
}

impl KdfParams {
    /// Cheap parameters for unit tests only.
    pub const fn weak_for_tests() -> Self {
        KdfParams {
            m_kib: 8,
            t: 1,
            p: 1,
        }
    }

    /// Upper bounds accepted for parameters that come from a file (database
    /// row or imported document): 256 MiB, 10 passes, 8 lanes. Our own default
    /// is 64 MiB / 3 / 1, so there is ample headroom, and a hostile file cannot
    /// make us allocate a gigabyte or spin for minutes.
    pub const MAX_M_KIB: u32 = 256 * 1024;
    pub const MAX_T: u32 = 10;
    pub const MAX_P: u32 = 8;

    /// Reject absurd values (denial-of-service guard). Applied to every
    /// derivation, so values read from the database or an import are covered.
    pub fn validate(&self) -> Result<()> {
        if self.m_kib < 8
            || self.m_kib > Self::MAX_M_KIB
            || self.t == 0
            || self.t > Self::MAX_T
            || self.p == 0
            || self.p > Self::MAX_P
        {
            return Err(Error::Crypto(
                "KDF parameters out of the accepted range".into(),
            ));
        }
        Ok(())
    }
}

pub fn derive_key(password: &str, salt: &[u8], params: KdfParams) -> Result<Key> {
    params.validate()?;
    let p = Params::new(params.m_kib, params.t, params.p, Some(KEY_LEN))
        .map_err(|e| Error::Crypto(e.to_string()))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, p);
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    argon
        .hash_password_into(password.as_bytes(), salt, out.as_mut_slice())
        .map_err(|e| Error::Crypto(e.to_string()))?;
    Ok(out)
}

pub fn new_salt() -> Result<[u8; SALT_LEN]> {
    random_bytes::<SALT_LEN>()
}

fn cipher(key: &Key) -> Result<XChaCha20Poly1305> {
    XChaCha20Poly1305::new_from_slice(key.as_slice())
        .map_err(|_| Error::Crypto("bad key length".into()))
}

/// Encrypt; returns `(nonce, ciphertext || tag)`.
pub fn seal(key: &Key, aad: &[u8], plaintext: &[u8]) -> Result<([u8; NONCE_LEN], Vec<u8>)> {
    let nonce_bytes = random_bytes::<NONCE_LEN>()?;
    let nonce = XNonce::from(nonce_bytes);
    let ct = cipher(key)?
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| Error::Crypto("encryption failed".into()))?;
    Ok((nonce_bytes, ct))
}

/// Decrypt and authenticate. Any failure is [`Error::Tampered`]; callers that
/// know the cause is a wrong key map it themselves.
pub fn open(key: &Key, aad: &[u8], nonce: &[u8], ct: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| Error::Tampered)?;
    let nonce = XNonce::from(nonce);
    cipher(key)?
        .decrypt(&nonce, Payload { msg: ct, aad })
        .map(Zeroizing::new)
        .map_err(|_| Error::Tampered)
}

/// AAD for a secret at `(owner, slot)`. Both fields are length-prefixed
/// (u32 little endian), so no choice of owner/slot text, including NUL bytes,
/// can make two different locations produce the same AAD.
pub fn secret_aad(owner: &str, slot: &str) -> Vec<u8> {
    let mut v = b"nekoterm-secret-v2".to_vec();
    v.extend_from_slice(&(owner.len() as u32).to_le_bytes());
    v.extend_from_slice(owner.as_bytes());
    v.extend_from_slice(&(slot.len() as u32).to_le_bytes());
    v.extend_from_slice(slot.as_bytes());
    v
}

/// The keyed digest that ties a secret's value to its place: HMAC-SHA-256 over the owner, slot,
/// destination and value, each length-prefixed (`binding.rs`).
pub fn binding_mac(
    key: &[u8; KEY_LEN],
    owner: &str,
    slot: &str,
    dest: &str,
    value: &str,
) -> Result<Vec<u8>> {
    use hmac::{Hmac, KeyInit, Mac};
    let mut m = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(key)
        .map_err(|_| Error::Crypto("bad MAC key".into()))?;
    m.update(b"nekoterm-binding-v1");
    for part in [owner, slot, dest, value] {
        m.update(&(part.len() as u64).to_le_bytes());
        m.update(part.as_bytes());
    }
    Ok(m.finalize().into_bytes().to_vec())
}

/// Constant-time comparison of two digests.
pub fn macs_equal(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(pw: &str, salt: &[u8]) -> Key {
        derive_key(pw, salt, KdfParams::weak_for_tests()).unwrap()
    }

    #[test]
    fn seal_open_round_trip_and_nonce_uniqueness() {
        let k = key("pw", b"0123456789abcdef");
        let (n1, c1) = seal(&k, b"aad", b"hello").unwrap();
        let (n2, c2) = seal(&k, b"aad", b"hello").unwrap();
        assert_ne!(n1, n2);
        assert_ne!(c1, c2);
        assert_eq!(open(&k, b"aad", &n1, &c1).unwrap().as_slice(), b"hello");
    }

    #[test]
    fn wrong_key_wrong_aad_and_bitflip_fail() {
        let k = key("pw", b"0123456789abcdef");
        let (n, c) = seal(&k, b"aad", b"hello").unwrap();
        assert!(open(&key("other", b"0123456789abcdef"), b"aad", &n, &c).is_err());
        assert!(open(&k, b"AAD", &n, &c).is_err());
        for i in 0..c.len() {
            let mut bad = c.clone();
            bad[i] ^= 1;
            assert!(open(&k, b"aad", &n, &bad).is_err(), "flip at {i}");
        }
        let mut bad_n = n;
        bad_n[0] ^= 1;
        assert!(open(&k, b"aad", &bad_n, &c).is_err());
        assert!(open(&k, b"aad", &n[..10], &c).is_err());
    }

    #[test]
    fn kdf_is_deterministic_and_salted() {
        let a = key("pw", b"0123456789abcdef");
        let b = key("pw", b"0123456789abcdef");
        let c = key("pw", b"fedcba9876543210");
        assert_eq!(a.as_slice(), b.as_slice());
        assert_ne!(a.as_slice(), c.as_slice());
    }

    #[test]
    fn argon2id_matches_rfc9106_test_vector() {
        // RFC 9106 section 5.3 (Argon2id): proves the primitive we depend on is
        // the real algorithm, independent of our own wrapper.
        use argon2::{AssociatedData, ParamsBuilder};
        let params = ParamsBuilder::new()
            .m_cost(32)
            .t_cost(3)
            .p_cost(4)
            .data(AssociatedData::new(&[4u8; 12]).unwrap())
            .output_len(32)
            .build()
            .unwrap();
        let argon = Argon2::new_with_secret(&[3u8; 8], Algorithm::Argon2id, Version::V0x13, params)
            .unwrap();
        let mut out = [0u8; 32];
        argon
            .hash_password_into(&[1u8; 32], &[2u8; 16], &mut out)
            .unwrap();
        let hex: String = out.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659"
        );
    }

    #[test]
    fn derive_key_regression_anchor() {
        // Output of derive_key() for fixed inputs, recorded when the vault format
        // was defined. If a dependency upgrade changes it, existing vaults would
        // stop unlocking, so this must fail loudly.
        let k = derive_key(
            "password",
            b"somesaltsomesalt",
            KdfParams {
                m_kib: 32,
                t: 2,
                p: 1,
            },
        )
        .unwrap();
        let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "2130cc7fe0b1aeb77ebbe70ff2904cda096a72c81720489d79f7c3afef619fdf"
        );
    }

    #[test]
    fn aad_is_unambiguous_even_with_nul_bytes() {
        assert_ne!(secret_aad("a", "b\0c"), secret_aad("a\0b", "c"));
        assert_ne!(secret_aad("ab", "c"), secret_aad("a", "bc"));
        assert_ne!(secret_aad("", "x"), secret_aad("x", ""));
        assert_eq!(secret_aad("o", "s"), secret_aad("o", "s"));
    }

    #[test]
    fn param_validation() {
        assert!(KdfParams {
            m_kib: 512 * 1024,
            t: 1,
            p: 1
        }
        .validate()
        .is_err());
        assert!(KdfParams {
            m_kib: 8,
            t: 11,
            p: 1
        }
        .validate()
        .is_err());
        assert!(KdfParams {
            m_kib: 8,
            t: 1,
            p: 9
        }
        .validate()
        .is_err());
        assert!(KdfParams {
            m_kib: 4,
            t: 1,
            p: 1
        }
        .validate()
        .is_err());
        assert!(KdfParams {
            m_kib: 8,
            t: 0,
            p: 1
        }
        .validate()
        .is_err());
        assert!(KdfParams {
            m_kib: u32::MAX,
            t: 1,
            p: 1
        }
        .validate()
        .is_err());
        assert!(KdfParams::default().validate().is_ok());
    }
}
