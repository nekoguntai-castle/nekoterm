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

pub(super) fn expand_path(path: &Path) -> PathBuf {
    match path.to_str() {
        Some(s) => super::util::expand_tilde(s),
        None => path.to_path_buf(),
    }
}

pub(super) fn read_bounded(path: &Path) -> Result<Zeroizing<Vec<u8>>, KeyInspectError> {
    let pre_meta = std::fs::metadata(path).map_err(KeyInspectError::Io)?;
    if !pre_meta.is_file() {
        return Err(KeyInspectError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        )));
    }
    if pre_meta.len() > MAX_KEY_INSPECT_BYTES as u64 {
        return Err(KeyInspectError::TooLarge {
            limit: MAX_KEY_INSPECT_BYTES,
        });
    }
    let mut file = crate::platform::open_regular_readonly(path).map_err(KeyInspectError::Io)?;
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

fn info_from_certificate(cert: &Certificate) -> KeyFileInfo {
    let alg = cert.algorithm();
    let pk = PublicKey::new(cert.public_key().clone(), "");
    KeyFileInfo {
        algorithm: alg.to_certificate_type(),
        fingerprint: pk.fingerprint(HashAlg::Sha256).to_string(),
        is_security_key: is_security_key_algorithm(&alg),
        sk_application: sk_application_from_key_data(cert.public_key()),
        encrypted: false,
    }
}

fn info_from_public_key(pk: &PublicKey, encrypted: bool) -> KeyFileInfo {
    if let KeyData::Certificate(cert) = pk.key_data() {
        return info_from_certificate(cert);
    }
    let alg = pk.algorithm();
    KeyFileInfo {
        algorithm: alg.as_str().to_string(),
        fingerprint: pk.fingerprint(HashAlg::Sha256).to_string(),
        is_security_key: is_security_key_algorithm(&alg),
        sk_application: sk_application_from_key_data(pk.key_data()),
        encrypted,
    }
}

/// The Argon2 cost a format 3 `.ppk` asks for, as the file states it (nothing is derived).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PpkArgon2 {
    pub memory_kib: u64,
    pub passes: u64,
    pub parallelism: u64,
}

/// Limits for the Argon2 cost of a `.ppk` NekoTerm will open (PuTTYgen's own defaults are about
/// 8 MiB, 13 passes, 1 lane): a file asking for more is refused rather than left to use the
/// memory and time of the machine.
pub const PPK_MAX_ARGON2_MEMORY_KIB: u64 = 256 * 1024;
pub const PPK_MAX_ARGON2_PASSES: u64 = 64;
pub const PPK_MAX_ARGON2_PARALLELISM: u64 = 16;

/// What a PuTTY `.ppk` file says about itself before any passphrase is used: its format version,
/// whether the private part is encrypted, the comment and the public key. Only the unencrypted
/// header fields and the `Public-Lines` section are read; no secret material is touched.
#[derive(Debug, Clone)]
pub struct PpkHeader {
    pub version: u8,
    /// A passphrase protects the private part (any `Encryption` other than `none`).
    pub encrypted: bool,
    /// The `Encryption` value as the file states it (`none`, `aes256-cbc`).
    pub encryption: String,
    pub argon2: Option<PpkArgon2>,
    pub comment: String,
    pub public_key: PublicKey,
}

impl PpkHeader {
    /// Whether the cipher is one NekoTerm reads (the only one PuTTY writes: `aes256-cbc`).
    pub fn cipher_supported(&self) -> bool {
        matches!(self.encryption.as_str(), "none" | "aes256-cbc")
    }

    /// A plain sentence when the file cannot be opened safely or at all, from its header alone.
    pub fn problem(&self) -> Option<String> {
        if !self.cipher_supported() {
            return Some(
                "PuTTY key file uses an encryption NekoTerm does not support; convert it with PuTTYgen (Conversions > Export OpenSSH key)"
                    .to_string(),
            );
        }
        if let Some(a) = self.argon2
            && (a.memory_kib > PPK_MAX_ARGON2_MEMORY_KIB
                || a.passes > PPK_MAX_ARGON2_PASSES
                || a.parallelism > PPK_MAX_ARGON2_PARALLELISM)
        {
            return Some(format!(
                "PuTTY key file asks for too much to open safely (Argon2: {} MiB, {} passes, {} lanes); the limits are {} MiB, {} passes, {} lanes",
                a.memory_kib / 1024,
                a.passes,
                a.parallelism,
                PPK_MAX_ARGON2_MEMORY_KIB / 1024,
                PPK_MAX_ARGON2_PASSES,
                PPK_MAX_ARGON2_PARALLELISM
            ));
        }
        None
    }
}

/// Read the public header of a `.ppk` file (format 2 or 3). `None` when `text` is not one.
pub fn parse_ppk_header(text: &str) -> Option<PpkHeader> {
    use base64::Engine as _;
    let mut lines = clean_openssh_text(text).lines();
    let first = lines.next()?.trim_end();
    let (version, _alg) = first
        .strip_prefix("PuTTY-User-Key-File-")?
        .split_once(": ")?;
    let version: u8 = version.parse().ok().filter(|v| matches!(v, 2 | 3))?;
    let mut encryption = None;
    let mut comment = String::new();
    let mut public = None;
    let (mut memory, mut passes, mut lanes) = (None, None, None);
    while let Some(line) = lines.next() {
        let line = line.trim_end();
        let Some((key, value)) = line.split_once(": ") else {
            continue;
        };
        match key {
            "Encryption" => encryption = Some(value.to_string()),
            "Comment" => comment = value.to_string(),
            "Argon2-Memory" => memory = value.parse::<u64>().ok(),
            "Argon2-Passes" => passes = value.parse::<u64>().ok(),
            "Argon2-Parallelism" => lanes = value.parse::<u64>().ok(),
            "Public-Lines" => {
                let n: usize = value.parse().ok().filter(|n| *n <= 64)?;
                let mut b64 = String::new();
                for _ in 0..n {
                    b64.push_str(lines.next()?.trim());
                }
                let blob = base64::engine::general_purpose::STANDARD
                    .decode(b64.as_bytes())
                    .ok()?;
                public = PublicKey::from_bytes(&blob).ok();
            }
            "Private-Lines" => break,
            _ => {}
        }
    }
    let mut public_key = public?;
    public_key.set_comment(comment.clone());
    let encryption = encryption?;
    let argon2 = match (memory, passes, lanes) {
        (Some(memory_kib), Some(passes), Some(parallelism)) => Some(PpkArgon2 {
            memory_kib,
            passes,
            parallelism,
        }),
        _ => None,
    };
    Some(PpkHeader {
        version,
        encrypted: encryption != "none",
        encryption,
        argon2,
        comment,
        public_key,
    })
}

fn clean_openssh_text(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text).trim()
}

/// Inspect a `.pub`, OpenSSH certificate, OpenSSH private key or PuTTY `.ppk` file without prompting for a
/// passphrase or decrypting private key material.
pub fn inspect_key_file(path: &Path) -> Result<KeyFileInfo, KeyInspectError> {
    let expanded = expand_path(path);
    let buf = read_bounded(&expanded)?;

    if let Ok(text) = std::str::from_utf8(&buf) {
        let trimmed = clean_openssh_text(text);
        if let Ok(cert) = Certificate::from_openssh(trimmed) {
            return Ok(info_from_certificate(&cert));
        }
        if let Ok(pk) = PublicKey::from_openssh(trimmed) {
            return Ok(info_from_public_key(&pk, false));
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

    if let Ok(text) = std::str::from_utf8(&buf)
        && let Some(h) = parse_ppk_header(text)
    {
        return Ok(info_from_public_key(&h.public_key, h.encrypted));
    }

    Err(KeyInspectError::Unrecognized)
}

pub(super) fn parse_public_key_bytes(buf: &[u8]) -> Option<PublicKey> {
    let text = clean_openssh_text(std::str::from_utf8(buf).ok()?);
    if let Ok(cert) = Certificate::from_openssh(text) {
        return Some(PublicKey::new(cert.public_key().clone(), cert.comment()));
    }
    if let Ok(pk) = PublicKey::from_openssh(text) {
        return Some(match pk.key_data() {
            KeyData::Certificate(cert) => PublicKey::new(cert.public_key().clone(), cert.comment()),
            _ => pk,
        });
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

    if let Some(buf) = primary_buf.as_deref()
        && let Ok(text) = std::str::from_utf8(buf)
        && let Some(h) = parse_ppk_header(text)
    {
        return Some(h.public_key);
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

    #[test]
    fn inspect_and_extract_handle_sk_certificate_and_utf8_bom() {
        use russh::keys::ssh_key::certificate;
        use std::time::{SystemTime, UNIX_EPOCH};

        let dir = tempfile::tempdir().expect("tempdir");
        let mut rng = rand::rng();
        let ca_key = PrivateKey::random(&mut rng, Algorithm::Ed25519).expect("ca key");
        let sk_priv = sample_sk_ed25519_private_key();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        let mut builder = certificate::Builder::new_with_random_nonce(
            &mut rng,
            sk_priv.public_key(),
            now.saturating_sub(60),
            now + 3600,
        )
        .expect("cert builder");
        builder.serial(7).expect("serial");
        builder.key_id("sk-user-cert").expect("key_id");
        builder
            .cert_type(certificate::CertType::User)
            .expect("type");
        builder.valid_principal("alice").expect("principal");
        let cert = builder.sign(&ca_key).expect("sign cert");
        let cert_line = cert.to_openssh().expect("cert openssh");

        // 1. Inspect and extract -cert.pub directly.
        let cert_path = dir.path().join("id_ed25519_sk-cert.pub");
        std::fs::write(&cert_path, format!("{cert_line}\n")).expect("write cert");

        let info = inspect_key_file(&cert_path).expect("inspect sk cert");
        assert_eq!(info.algorithm, "sk-ssh-ed25519-cert-v01@openssh.com");
        assert_eq!(
            info.fingerprint,
            sk_priv.fingerprint(HashAlg::Sha256).to_string()
        );
        assert!(info.is_security_key);
        assert_eq!(info.sk_application.as_deref(), Some("ssh:"));
        assert!(!info.encrypted);

        let extracted = extract_public_key_from_path(&cert_path).expect("extract from cert");
        assert_eq!(extracted.key_data(), sk_priv.public_key().key_data());
        assert_eq!(extracted.algorithm(), Algorithm::SkEd25519);

        // 2. UTF-8 BOM prefixed .pub file (e.g. written by Windows editors).
        let bom_path = dir.path().join("bom_id_ed25519_sk.pub");
        let pub_line = sk_priv.public_key().to_openssh().expect("pub line");
        std::fs::write(&bom_path, format!("\u{feff}{pub_line}\r\n")).expect("write bom pub");

        let bom_info = inspect_key_file(&bom_path).expect("inspect bom pub");
        assert_eq!(bom_info.algorithm, "sk-ssh-ed25519@openssh.com");
        assert!(bom_info.is_security_key);
        assert_eq!(bom_info.sk_application.as_deref(), Some("ssh:"));
        let bom_extracted = extract_public_key_from_path(&bom_path).expect("extract bom pub");
        assert_eq!(bom_extracted.key_data(), sk_priv.public_key().key_data());
    }

    #[test]
    fn inspect_and_extract_reject_directories_promptly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = inspect_key_file(dir.path()).expect_err("directory must be rejected");
        assert!(
            matches!(&err, KeyInspectError::Io(io) if io.kind() == std::io::ErrorKind::InvalidInput),
            "expected InvalidInput for directory, got {err:?}"
        );
        assert!(extract_public_key_from_path(dir.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn inspect_and_extract_reject_fifo_without_hanging() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join("id_ed25519_sk_fifo");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).expect("cstr");
        // SAFETY: `c_path` is a valid NUL-terminated path for `mkfifo`.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let t0 = Instant::now();
        let err = inspect_key_file(&fifo).expect_err("fifo must be rejected");
        assert!(
            matches!(&err, KeyInspectError::Io(io) if io.kind() == std::io::ErrorKind::InvalidInput),
            "expected InvalidInput for FIFO, got {err:?}"
        );
        assert!(extract_public_key_from_path(&fifo).is_none());
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "FIFO inspection took too long: {:?}",
            t0.elapsed()
        );
    }
}

#[cfg(test)]
mod ppk_tests {
    use super::super::ppk_fixture as fx;
    use super::*;
    use sha2::Digest;

    /// The fingerprint as `ssh-keygen -lf` prints it, computed here from the wire blob.
    fn expected_fingerprint(blob: &[u8]) -> String {
        use base64::Engine as _;
        let d = sha2::Sha256::digest(blob);
        format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(d)
        )
    }

    fn ed25519_blob(public: &[u8; 32]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&11u32.to_be_bytes());
        b.extend_from_slice(b"ssh-ed25519");
        b.extend_from_slice(&32u32.to_be_bytes());
        b.extend_from_slice(public);
        b
    }

    #[test]
    fn the_header_of_a_published_ed25519_file_is_read_without_the_passphrase() {
        for (text, encrypted) in [(fx::ED25519_V3, false), (fx::ED25519_V3_ENC, true)] {
            let h = parse_ppk_header(text).expect("header");
            assert_eq!(h.encrypted, encrypted);
            assert_eq!(h.version, 3);
            assert_eq!(h.comment, "user@example.com");
            assert_eq!(
                h.public_key.fingerprint(HashAlg::Sha256).to_string(),
                expected_fingerprint(&ed25519_blob(&fx::ED25519_KAT_PUBLIC))
            );
        }
    }

    #[test]
    fn rsa_v2_and_v3_headers_say_whether_a_passphrase_is_needed() {
        for (text, encrypted, version) in [
            (fx::RSA_V2, false, 2),
            (fx::RSA_V2_ENC, true, 2),
            (fx::RSA_V3, false, 3),
            (fx::RSA_V3_ENC, true, 3),
        ] {
            let h = parse_ppk_header(text).expect("header");
            assert_eq!((h.encrypted, h.version), (encrypted, version));
            assert!(h.public_key.algorithm().is_rsa());
        }
    }

    #[test]
    fn text_that_is_not_a_ppk_has_no_header() {
        assert!(parse_ppk_header("").is_none());
        assert!(parse_ppk_header("ssh-ed25519 AAAA x").is_none());
        assert!(parse_ppk_header("PuTTY-User-Key-File-9: ssh-rsa\n").is_none());
        assert!(
            parse_ppk_header("PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: none\n").is_none()
        );
    }

    #[test]
    fn inspecting_a_ppk_file_reports_algorithm_fingerprint_and_passphrase_without_decrypting() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, text, encrypted) in [
            ("a.ppk", fx::ED25519_V3, false),
            ("b.ppk", fx::ED25519_V3_ENC, true),
        ] {
            let p = dir.path().join(name);
            std::fs::write(&p, text).expect("write");
            let info = inspect_key_file(&p).expect("inspect");
            assert_eq!(info.algorithm, "ssh-ed25519");
            assert_eq!(info.encrypted, encrypted);
            assert!(!info.is_security_key);
            assert_eq!(
                info.fingerprint,
                expected_fingerprint(&ed25519_blob(&fx::ED25519_KAT_PUBLIC))
            );
            let pk = extract_public_key_from_path(&p).expect("public key");
            assert_eq!(
                pk.key_data().ed25519().expect("ed").0,
                fx::ED25519_KAT_PUBLIC
            );
        }
    }

    #[test]
    fn a_header_with_a_bad_public_section_is_refused() {
        // A huge line count (not followed by that many lines), a count larger than the lines
        // present, and text that is not base64.
        let base = fx::ED25519_V3.replace("\r\n", "\n");
        let big = base.replace("Public-Lines: 2", "Public-Lines: 99999");
        assert!(parse_ppk_header(&big).is_none());
        let more = base.replace("Public-Lines: 2", "Public-Lines: 40");
        assert!(parse_ppk_header(&more).is_none());
        let b64 = base.replace("AAAAC3NzaC1lZDI1NTE5", "!!!!C3NzaC1lZDI1NTE5");
        assert!(parse_ppk_header(&b64).is_none());
        let no_enc = base.replace("Encryption: none\n", "");
        assert!(parse_ppk_header(&no_enc).is_none());
    }

    #[test]
    fn a_byte_order_mark_and_windows_line_ends_are_accepted() {
        let text = format!(
            "\u{feff}{}",
            fx::ED25519_V3_ENC
                .replace("\r\n", "\n")
                .replace('\n', "\r\n")
        );
        let h = parse_ppk_header(&text).expect("header");
        assert!(h.encrypted);
        assert_eq!(h.comment, "user@example.com");
        assert_eq!(h.encryption, "aes256-cbc");
        assert_eq!(
            h.argon2,
            Some(PpkArgon2 {
                memory_kib: 8192,
                passes: 34,
                parallelism: 1
            })
        );
        assert_eq!(h.problem(), None);
    }

    #[test]
    fn the_header_names_unsupported_ciphers_and_oversized_argon2_costs() {
        let odd = fx::ED25519_V3_ENC.replace("aes256-cbc", "aes128-ctr");
        let h = parse_ppk_header(&odd).expect("header");
        assert!(h.encrypted && !h.cipher_supported());
        assert!(h.problem().expect("problem").contains("does not support"));
        let big = fx::ED25519_V3_ENC.replace("Argon2-Memory: 8192", "Argon2-Memory: 262145");
        let h = parse_ppk_header(&big).expect("header");
        assert!(h.problem().expect("problem").contains("too much"));
    }
}
