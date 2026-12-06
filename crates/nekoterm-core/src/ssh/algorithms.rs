//! Algorithm preference lists. The README lists exactly these.

use russh::keys::{Algorithm, EcdsaCurve, HashAlg};
use russh::{Preferred, cipher, compression, kex, mac};
use std::borrow::Cow;

/// Names offered in each category, most preferred first (for display and docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlgorithmNames {
    pub kex: Vec<String>,
    pub host_key: Vec<String>,
    pub cipher: Vec<String>,
    pub mac: Vec<String>,
    pub compression: Vec<String>,
}

fn kex_list(legacy: bool) -> Vec<kex::Name> {
    let mut v = vec![
        kex::MLKEM768X25519_SHA256,
        kex::SNTRUP761X25519_SHA512,
        kex::SNTRUP761X25519_SHA512_OPENSSH,
        kex::MLKEM768NISTP256_SHA256,
        kex::MLKEM1024NISTP384_SHA384,
        kex::CURVE25519,
        kex::CURVE25519_PRE_RFC_8731,
        kex::ECDH_SHA2_NISTP256,
        kex::ECDH_SHA2_NISTP384,
        kex::ECDH_SHA2_NISTP521,
        kex::DH_GEX_SHA256,
        kex::DH_G18_SHA512,
        kex::DH_G17_SHA512,
        kex::DH_G16_SHA512,
        kex::DH_G15_SHA512,
        kex::DH_G14_SHA256,
    ];
    if legacy {
        v.extend([kex::DH_GEX_SHA1, kex::DH_G14_SHA1, kex::DH_G1_SHA1]);
    }
    // Protocol extensions, not algorithms: ext-info (rsa-sha2 negotiation) and strict kex.
    v.extend([
        kex::EXTENSION_SUPPORT_AS_CLIENT,
        kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
    ]);
    v
}

fn key_list(legacy: bool) -> Vec<Algorithm> {
    let mut v = vec![
        Algorithm::Ed25519,
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP256,
        },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP384,
        },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP521,
        },
        Algorithm::Rsa {
            hash: Some(HashAlg::Sha512),
        },
        Algorithm::Rsa {
            hash: Some(HashAlg::Sha256),
        },
        Algorithm::MlDsa44Ed25519,
        Algorithm::MlDsa87P384,
    ];
    if legacy {
        v.extend([Algorithm::Rsa { hash: None }, Algorithm::Dsa]);
    }
    v
}

fn cipher_list(legacy: bool) -> Vec<cipher::Name> {
    let mut v = vec![
        cipher::CHACHA20_POLY1305,
        cipher::AES_256_GCM,
        cipher::AES_128_GCM,
        cipher::AES_256_CTR,
        cipher::AES_192_CTR,
        cipher::AES_128_CTR,
    ];
    if legacy {
        v.extend([
            cipher::AES_256_CBC,
            cipher::AES_192_CBC,
            cipher::AES_128_CBC,
            cipher::TRIPLE_DES_CBC,
        ]);
    }
    v
}

fn mac_list(legacy: bool) -> Vec<mac::Name> {
    let mut v = vec![
        mac::HMAC_SHA512_ETM,
        mac::HMAC_SHA256_ETM,
        mac::HMAC_SHA512,
        mac::HMAC_SHA256,
    ];
    if legacy {
        v.extend([mac::HMAC_SHA1_ETM, mac::HMAC_SHA1]);
    }
    v
}

fn compression_list() -> Vec<compression::Name> {
    vec![compression::NONE, compression::ZLIB_LEGACY]
}

/// The russh preference lists for a mode. `known_first` are host key
/// algorithms already recorded in known_hosts for the target; they move to the
/// front (as OpenSSH does) so a server cannot silently switch key type.
pub fn preferred(legacy: bool, known_first: &[Algorithm]) -> Preferred {
    let mut keys = key_list(legacy);
    let mut front: Vec<Algorithm> = Vec::new();
    for k in known_first {
        // RSA entries in known_hosts are algorithm-less; every RSA variant matches.
        for cand in &keys {
            let same = match (k, cand) {
                (Algorithm::Rsa { .. }, Algorithm::Rsa { .. }) => true,
                (a, b) => a == b,
            };
            if same && !front.contains(cand) {
                front.push(cand.clone());
            }
        }
    }
    keys.retain(|k| !front.contains(k));
    front.extend(keys);
    Preferred {
        kex: Cow::Owned(kex_list(legacy)),
        key: Cow::Owned(front),
        host_key_certificates: Cow::Owned(Vec::new()),
        cipher: Cow::Owned(cipher_list(legacy)),
        mac: Cow::Owned(mac_list(legacy)),
        compression: Cow::Owned(compression_list()),
    }
}

/// Names offered in a mode, for display.
pub fn names(legacy: bool) -> AlgorithmNames {
    AlgorithmNames {
        kex: kex_list(legacy)
            .iter()
            .map(|n| n.as_ref().to_string())
            .collect(),
        host_key: key_list(legacy)
            .iter()
            .map(|a| a.as_str().to_string())
            .collect(),
        cipher: cipher_list(legacy)
            .iter()
            .map(|n| n.as_ref().to_string())
            .collect(),
        mac: mac_list(legacy)
            .iter()
            .map(|n| n.as_ref().to_string())
            .collect(),
        compression: compression_list()
            .iter()
            .map(|n| n.as_ref().to_string())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modern_has_no_sha1_or_cbc() {
        let n = names(false);
        for list in [&n.kex, &n.host_key, &n.cipher, &n.mac] {
            assert!(list.iter().all(|a| !a.contains("sha1")
                && !a.contains("cbc")
                && !a.contains("3des")
                && a != "ssh-rsa"
                && a != "ssh-dss"));
        }
    }

    #[test]
    fn legacy_is_a_superset() {
        let (m, l) = (names(false), names(true));
        for (a, b) in [
            (&m.kex, &l.kex),
            (&m.host_key, &l.host_key),
            (&m.cipher, &l.cipher),
            (&m.mac, &l.mac),
        ] {
            assert!(a.iter().all(|x| b.contains(x)));
            assert!(b.len() > a.len());
        }
    }

    #[test]
    fn known_key_types_move_first() {
        let p = preferred(false, &[Algorithm::Rsa { hash: None }]);
        assert!(matches!(p.key[0], Algorithm::Rsa { .. }));
        assert!(matches!(p.key[1], Algorithm::Rsa { .. }));
    }

    #[test]
    fn modern_offers_post_quantum_kex_and_keys() {
        let n = names(false);
        let pq_kex = [
            "mlkem768x25519-sha256",
            "sntrup761x25519-sha512",
            "sntrup761x25519-sha512@openssh.com",
            "mlkem768nistp256-sha256",
            "mlkem1024nistp384-sha384",
        ];
        let curve_pos = n
            .kex
            .iter()
            .position(|k| k == "curve25519-sha256")
            .expect("curve25519-sha256 present");
        for k in pq_kex {
            let pos = n
                .kex
                .iter()
                .position(|x| x == k)
                .unwrap_or_else(|| panic!("missing PQ kex {k}"));
            assert!(
                pos < curve_pos,
                "{k} should be preferred over classical curve25519"
            );
        }
        assert!(n.host_key.iter().any(|k| k == "ssh-mldsa44-ed25519"));
        assert!(n.host_key.iter().any(|k| k == "ssh-mldsa87-p384"));
    }

    #[test]
    fn print_lists() {
        for legacy in [false, true] {
            let n = names(legacy);
            println!(
                "legacy={legacy}\n kex: {}\n host key: {}\n cipher: {}\n mac: {}\n compression: {}",
                n.kex.join(","),
                n.host_key.join(","),
                n.cipher.join(","),
                n.mac.join(","),
                n.compression.join(",")
            );
        }
    }
}
