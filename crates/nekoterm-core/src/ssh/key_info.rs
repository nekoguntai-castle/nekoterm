//! Bounded, UI-free inspection of OpenSSH key files (`.pub`, certificates, and OpenSSH private
//! key public headers) to detect FIDO2 hardware security keys (`sk-ssh-ed25519@openssh.com`,
//! `sk-ecdsa-sha2-nistp256@openssh.com`, and their certificate variants) without decrypting or
//! prompting for passphrases.

use russh::keys::ssh_key::public::KeyData;
use russh::keys::ssh_key::{Algorithm, Certificate, HashAlg, PrivateKey, PublicKey};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// Upper bound on bytes read when inspecting a key file (64 KiB).
pub const MAX_KEY_INSPECT_BYTES: usize = 64 * 1024;

/// Metadata extracted from a key file's public section without decrypting any private material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFileInfo {
    pub algorithm: String,
    pub fingerprint: String,
    pub is_security_key: bool,
    pub sk_application: Option<String>,
    pub encrypted: bool,
}

/// Errors returned by [`inspect_key_file`].
#[derive(Debug)]
pub enum KeyInspectError {
    TooLarge { limit: usize },
    Io(std::io::Error),
    Unrecognized,
}

impl fmt::Display for KeyInspectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyInspectError::TooLarge { limit } => {
                write!(
                    f,
                    "key file exceeds maximum inspection size ({limit} bytes)"
                )
            }
            KeyInspectError::Io(e) => write!(f, "cannot read key file: {e}"),
            KeyInspectError::Unrecognized => write!(f, "unrecognized OpenSSH key format"),
        }
    }
}

impl std::error::Error for KeyInspectError {}

/// Returns `true` if `alg` is a FIDO2/U2F hardware security key algorithm (plain or certificate).
pub fn is_security_key_algorithm(alg: &Algorithm) -> bool {
    matches!(alg, Algorithm::SkEd25519 | Algorithm::SkEcdsaSha2NistP256)
        || matches!(
            alg.as_str(),
            "sk-ssh-ed25519@openssh.com"
                | "sk-ecdsa-sha2-nistp256@openssh.com"
                | "sk-ssh-ed25519-cert-v01@openssh.com"
                | "sk-ecdsa-sha2-nistp256-cert-v01@openssh.com"
        )
}

fn expand_path(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(s) => super::util::expand_tilde(s),
        None => path.to_path_buf(),
    }
}

fn read_bounded(path: &Path) -> Result<Zeroizing<Vec<u8>>, KeyInspectError> {
    let mut file = std::fs::File::open(path).map_err(KeyInspectError::Io)?;
    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_KEY_INSPECT_BYTES as u64
    {
        return Err(KeyInspectError::TooLarge {
            limit: MAX_KEY_INSPECT_BYTES,
        });
    }
    let mut buf = Zeroizing::new(Vec::new());
    file.by_ref()
        .take((MAX_KEY_INSPECT_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(KeyInspectError::Io)?;
    if buf.len() > MAX_KEY_INSPECT_BYTES {
        return Err(KeyInspectError::TooLarge {
            limit: MAX_KEY_INSPECT_BYTES,
        });
    }
    Ok(buf)
}

fn sk_application_from_key_data(kd: &KeyData) -> Option<String> {
    match kd {
        KeyData::SkEd25519(sk) => Some(sk.application().to_string()),
        KeyData::SkEcdsaSha2NistP256(sk) => Some(sk.application().to_string()),
        KeyData::Certificate(cert) => sk_application_from_key_data(cert.public_key()),
        _ => None,
    }
}

fn info_from_public_key(pk: &PublicKey, encrypted: bool) -> KeyFileInfo {
    let alg = pk.algorithm();
    KeyFileInfo {
        algorithm: alg.as_str().to_string(),
        fingerprint: pk.fingerprint(HashAlg::Sha256).to_string(),
        is_security_key: is_security_key_algorithm(&alg),
        sk_application: sk_application_from_key_data(pk.key_data()),
        encrypted,
    }
}

/// Inspect a `.pub`, OpenSSH certificate, or OpenSSH private key file without prompting for a
/// passphrase or decrypting private key material.
pub fn inspect_key_file(path: &Path) -> Result<KeyFileInfo, KeyInspectError> {
    let expanded = expand_path(path);
    let buf = read_bounded(&expanded)?;

    if let Ok(text) = std::str::from_utf8(&buf) {
        let trimmed = text.trim();
        if let Ok(pk) = PublicKey::from_openssh(trimmed) {
            return Ok(info_from_public_key(&pk, false));
        }
        if let Ok(cert) = Certificate::from_openssh(trimmed) {
            let alg = cert.algorithm();
            let algorithm = alg.to_certificate_type();
            let pk = PublicKey::new(cert.public_key().clone(), "");
            return Ok(KeyFileInfo {
                algorithm,
                fingerprint: pk.fingerprint(HashAlg::Sha256).to_string(),
                is_security_key: is_security_key_algorithm(&alg),
                sk_application: sk_application_from_key_data(cert.public_key()),
                encrypted: false,
            });
        }
    }

    if let Ok(priv_key) = PrivateKey::from_openssh(&*buf) {
        let alg = priv_key.algorithm();
        let pk = priv_key.public_key();
        let encrypted = priv_key.is_encrypted();
        return Ok(KeyFileInfo {
            algorithm: alg.as_str().to_string(),
            fingerprint: pk.fingerprint(HashAlg::Sha256).to_string(),
            is_security_key: is_security_key_algorithm(&alg),
            sk_application: sk_application_from_key_data(pk.key_data()),
            encrypted,
        });
    }

    Err(KeyInspectError::Unrecognized)
}

fn parse_public_key_bytes(buf: &[u8]) -> Option<PublicKey> {
    let text = std::str::from_utf8(buf).ok()?.trim();
    if let Ok(pk) = PublicKey::from_openssh(text) {
        return Some(pk);
    }
    if let Ok(cert) = Certificate::from_openssh(text) {
        return Some(PublicKey::new(cert.public_key().clone(), cert.comment()));
    }
    None
}

/// Extract a [`PublicKey`] for `path` by trying:
/// 1. `path` itself as an OpenSSH `.pub` (or certificate),
/// 2. sibling `<path>.pub`,
/// 3. the unencrypted public-key header of an OpenSSH private key file at `path`.
///
/// All reads are bounded by [`MAX_KEY_INSPECT_BYTES`] and never prompt for a passphrase.
pub fn extract_public_key_from_path(path: &Path) -> Option<PublicKey> {
    let expanded = expand_path(path);
    let primary_buf = read_bounded(&expanded).ok();

    if let Some(buf) = primary_buf.as_deref()
        && let Some(pk) = parse_public_key_bytes(buf)
    {
        return Some(pk);
    }

    let mut sibling = expanded.as_os_str().to_os_string();
    sibling.push(".pub");
    if let Ok(buf) = read_bounded(Path::new(&sibling))
        && let Some(pk) = parse_public_key_bytes(&buf)
    {
        return Some(pk);
    }

    if let Some(buf) = primary_buf.as_deref()
        && let Ok(priv_key) = PrivateKey::from_openssh(buf)
    {
        return Some(priv_key.public_key().clone());
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::ssh_key::LineEnding;
    use russh::keys::ssh_key::private::{KeypairData, SkEd25519 as PrivateSkEd25519};
    use russh::keys::ssh_key::public::{Ed25519PublicKey, SkEd25519 as PublicSkEd25519};

    fn sample_sk_ed25519_private_key() -> PrivateKey {
        let pub_sk = PublicSkEd25519::new(Ed25519PublicKey([0x42; 32]), "ssh:");
        let priv_sk = PrivateSkEd25519::new(pub_sk, 0x01, vec![1, 2, 3, 4]).expect("sk handle");
        PrivateKey::new(KeypairData::SkEd25519(priv_sk), "yubikey@test").expect("private key")
    }

    #[test]
    fn is_security_key_algorithm_detects_plain_and_cert_variants() {
        assert!(is_security_key_algorithm(&Algorithm::SkEd25519));
        assert!(is_security_key_algorithm(&Algorithm::SkEcdsaSha2NistP256));
        assert!(is_security_key_algorithm(
            &Algorithm::new("sk-ssh-ed25519-cert-v01@openssh.com").expect("alg")
        ));
        assert!(is_security_key_algorithm(
            &Algorithm::new("sk-ecdsa-sha2-nistp256-cert-v01@openssh.com").expect("alg")
        ));
        assert!(is_security_key_algorithm(
            &Algorithm::new_certificate("sk-ssh-ed25519-cert-v01@openssh.com").expect("cert alg")
        ));
        assert!(is_security_key_algorithm(
            &Algorithm::new_certificate("sk-ecdsa-sha2-nistp256-cert-v01@openssh.com")
                .expect("cert alg")
        ));
        assert!(!is_security_key_algorithm(&Algorithm::Ed25519));
        assert!(!is_security_key_algorithm(&Algorithm::Rsa { hash: None }));
        assert!(!is_security_key_algorithm(
            &Algorithm::new("ssh-ed25519-cert-v01@openssh.com").expect("alg")
        ));
    }

    #[test]
    fn inspect_key_file_reads_sk_pub_and_unencrypted_and_encrypted_handles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sk_priv = sample_sk_ed25519_private_key();
        let expected_fp = sk_priv.fingerprint(HashAlg::Sha256).to_string();

        // 1. .pub file
        let pub_path = dir.path().join("id_ed25519_sk.pub");
        std::fs::write(
            &pub_path,
            format!("{}\n", sk_priv.public_key().to_openssh().expect("pub")),
        )
        .expect("write pub");
        let info = inspect_key_file(&pub_path).expect("inspect pub");
        assert_eq!(info.algorithm, "sk-ssh-ed25519@openssh.com");
        assert_eq!(info.fingerprint, expected_fp);
        assert!(info.is_security_key);
        assert_eq!(info.sk_application.as_deref(), Some("ssh:"));
        assert!(!info.encrypted);

        // 2. Unencrypted OpenSSH sk private key handle
        let priv_path = dir.path().join("id_ed25519_sk");
        let pem = sk_priv.to_openssh(LineEnding::LF).expect("pem");
        std::fs::write(&priv_path, pem.as_bytes()).expect("write priv");
        let info = inspect_key_file(&priv_path).expect("inspect unencrypted sk");
        assert_eq!(info.algorithm, "sk-ssh-ed25519@openssh.com");
        assert_eq!(info.fingerprint, expected_fp);
        assert!(info.is_security_key);
        assert_eq!(info.sk_application.as_deref(), Some("ssh:"));
        assert!(!info.encrypted);

        // 3. Encrypted OpenSSH sk private key handle (no passphrase needed!)
        let mut rng = rand::rng();
        let enc = sk_priv
            .encrypt(&mut rng, "top-secret-pin")
            .expect("encrypt");
        let enc_path = dir.path().join("id_ed25519_sk_enc");
        let enc_pem = enc.to_openssh(LineEnding::LF).expect("enc pem");
        std::fs::write(&enc_path, enc_pem.as_bytes()).expect("write enc");
        let info = inspect_key_file(&enc_path).expect("inspect encrypted sk");
        assert_eq!(info.algorithm, "sk-ssh-ed25519@openssh.com");
        assert_eq!(info.fingerprint, expected_fp);
        assert!(info.is_security_key);
        assert_eq!(info.sk_application.as_deref(), Some("ssh:"));
        assert!(info.encrypted);
    }

    #[test]
    fn inspect_key_file_reads_regular_ed25519_and_refuses_oversized_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut rng = rand::rng();
        let regular = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("ed25519");
        let reg_path = dir.path().join("id_ed25519");
        std::fs::write(
            &reg_path,
            regular.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("write regular");

        let info = inspect_key_file(&reg_path).expect("inspect regular");
        assert_eq!(info.algorithm, "ssh-ed25519");
        assert_eq!(
            info.fingerprint,
            regular.fingerprint(HashAlg::Sha256).to_string()
        );
        assert!(!info.is_security_key);
        assert_eq!(info.sk_application, None);
        assert!(!info.encrypted);

        // Oversized (> 64 KiB) file is refused before parsing.
        let huge_path = dir.path().join("huge.key");
        std::fs::write(&huge_path, vec![b'A'; MAX_KEY_INSPECT_BYTES + 1]).expect("write huge");
        assert!(matches!(
            inspect_key_file(&huge_path),
            Err(KeyInspectError::TooLarge {
                limit: MAX_KEY_INSPECT_BYTES
            })
        ));
    }

    #[test]
    fn extract_public_key_from_path_works_without_sibling_pub() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sk_priv = sample_sk_ed25519_private_key();
        let priv_only = dir.path().join("id_ed25519_sk_no_pub");
        std::fs::write(
            &priv_only,
            sk_priv.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("write priv");

        let extracted = extract_public_key_from_path(&priv_only).expect("extracted pubkey");
        assert_eq!(extracted.key_data(), sk_priv.public_key().key_data());
        assert_eq!(extracted.algorithm(), Algorithm::SkEd25519);

        // Encrypted private key without .pub also works.
        let mut rng = rand::rng();
        let enc = sk_priv.encrypt(&mut rng, "pass").expect("encrypt");
        let enc_only = dir.path().join("id_ed25519_sk_enc_no_pub");
        std::fs::write(
            &enc_only,
            enc.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("write enc");
        let extracted_enc = extract_public_key_from_path(&enc_only).expect("extracted enc pubkey");
        assert_eq!(extracted_enc.key_data(), sk_priv.public_key().key_data());
    }
}
