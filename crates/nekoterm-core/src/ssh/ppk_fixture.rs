//! Test-only PuTTY `.ppk` encoder (unencrypted keys, format v2 and v3), written from the format
//! description (PuTTY manual, appendix C), plus published known-answer files.
//!
//! The known-answer files in `testdata/ppk/` come from the `ssh-key` crate's test examples
//! (Apache-2.0 OR MIT); the passphrase of every `*_enc*` file is `123`.

use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::ssh_key::{Algorithm, PrivateKey, private::KeypairData};
use sha1::{Digest, Sha1};
use sha2::Sha256;

pub(crate) const PASSPHRASE: &str = "123";
pub(crate) const ED25519_V3: &str = include_str!("testdata/ppk/id_ed25519.ppk");
pub(crate) const ED25519_V3_ENC: &str = include_str!("testdata/ppk/id_ed25519_enc.ppk");
pub(crate) const P256_V3: &str = include_str!("testdata/ppk/id_ecdsa_p256.ppk");
pub(crate) const P256_V3_ENC: &str = include_str!("testdata/ppk/id_ecdsa_p256_enc.ppk");
pub(crate) const RSA_V3: &str = include_str!("testdata/ppk/id_rsa_3072.ppk");
pub(crate) const RSA_V3_ENC: &str = include_str!("testdata/ppk/id_rsa_3072_enc.ppk");
pub(crate) const RSA_V2: &str = include_str!("testdata/ppk/id_rsa_3072.ppk2");
pub(crate) const RSA_V2_ENC: &str = include_str!("testdata/ppk/id_rsa_3072_enc.ppk2");
/// Public key of the Ed25519 known-answer files.
pub(crate) const ED25519_KAT_PUBLIC: [u8; 32] = [
    0xb3, 0x3e, 0xae, 0xf3, 0x7e, 0xa2, 0xdf, 0x7c, 0xaa, 0x01, 0x0d, 0xef, 0xde, 0xa3, 0x4e, 0x24,
    0x1f, 0x65, 0xf1, 0xb5, 0x29, 0xa4, 0xf4, 0x3e, 0xd1, 0x43, 0x27, 0xf5, 0xc5, 0x4a, 0xab, 0x62,
];

pub(crate) fn string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

pub(crate) fn mpint(out: &mut Vec<u8>, be: &[u8]) {
    let start = be.iter().position(|b| *b != 0).unwrap_or(be.len());
    let be = &be[start..];
    let mut v = Vec::new();
    if be.first().is_some_and(|b| b & 0x80 != 0) {
        v.push(0);
    }
    v.extend_from_slice(be);
    string(out, &v);
}

/// The private blob of a PPK file: what PuTTY stores in `Private-Lines`.
fn private_blob(key: &PrivateKey) -> Vec<u8> {
    let mut out = Vec::new();
    match key.key_data() {
        KeypairData::Ed25519(k) => string(&mut out, k.private.as_ref()),
        KeypairData::Ecdsa(k) => mpint(&mut out, k.private_key_bytes()),
        other => panic!("fixture encoder: unsupported key {other:?}"),
    }
    out
}

fn lines(blob: &[u8]) -> Vec<String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(blob);
    b64.as_bytes()
        .chunks(64)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect()
}

/// An unencrypted `.ppk` of `key`, format version 2 or 3.
pub(crate) fn encode_unencrypted(key: &PrivateKey, version: u8, comment: &str) -> String {
    encode_unencrypted_with_private(key, version, comment, private_blob(key))
}

/// Like [`encode_unencrypted`] with the private blob given (to build a file whose MAC is right
/// but whose key part is not a valid key).
pub(crate) fn encode_unencrypted_with_private(
    key: &PrivateKey,
    version: u8,
    comment: &str,
    private: Vec<u8>,
) -> String {
    let alg = key.algorithm();
    let alg = alg.as_str();
    let public = key.public_key().to_bytes().expect("public blob");
    let mut mac_data = Vec::new();
    string(&mut mac_data, alg.as_bytes());
    string(&mut mac_data, b"none");
    string(&mut mac_data, comment.as_bytes());
    string(&mut mac_data, &public);
    string(&mut mac_data, &private);
    let mac = match version {
        3 => {
            let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(&[]).expect("hmac key");
            m.update(&mac_data);
            m.finalize().into_bytes().to_vec()
        }
        2 => {
            let k = Sha1::digest(b"putty-private-key-file-mac-key");
            let mut m = <Hmac<Sha1> as KeyInit>::new_from_slice(&k).expect("hmac key");
            m.update(&mac_data);
            m.finalize().into_bytes().to_vec()
        }
        v => panic!("version {v}"),
    };
    let pub_lines = lines(&public);
    let priv_lines = lines(&private);
    let mut s = format!(
        "PuTTY-User-Key-File-{version}: {alg}\nEncryption: none\nComment: {comment}\nPublic-Lines: {}\n",
        pub_lines.len()
    );
    for l in pub_lines {
        s.push_str(&l);
        s.push('\n');
    }
    s.push_str(&format!("Private-Lines: {}\n", priv_lines.len()));
    for l in priv_lines {
        s.push_str(&l);
        s.push('\n');
    }
    s.push_str(&format!("Private-MAC: {}\n", hex(&mac)));
    s
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A key of this algorithm (ECDSA and Ed25519; RSA known-answer keys come from files).
pub(crate) fn random_key(alg: Algorithm) -> PrivateKey {
    PrivateKey::random(&mut rand::rng(), alg).expect("random key")
}
