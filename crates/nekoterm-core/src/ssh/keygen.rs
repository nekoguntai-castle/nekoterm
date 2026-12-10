//! Built-in SSH keypair generation and safe `ssh-copy-id` over an established SSH connection.
//!
//! Private keys are written atomically with owner-only permissions (`0600` on Unix, protected
//! owner-only DACL on Windows) and refuse to overwrite existing files unless explicitly requested.
//! Public keys sent to remote `authorized_keys` are strictly validated as a single OpenSSH public
//! key line and transferred over stdin—never interpolated into a shell command.

use super::SshConnection;
use super::error::SshError;
use russh::keys::ssh_key::{Algorithm, EcdsaCurve, HashAlg, LineEnding, PrivateKey, PublicKey};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

/// Supported SSH key algorithms for built-in generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyAlgorithm {
    #[default]
    Ed25519,
    EcdsaP256,
}

impl KeyAlgorithm {
    pub fn default_filename(self) -> &'static str {
        match self {
            KeyAlgorithm::Ed25519 => "id_ed25519",
            KeyAlgorithm::EcdsaP256 => "id_ecdsa",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            KeyAlgorithm::Ed25519 => "Ed25519",
            KeyAlgorithm::EcdsaP256 => "ECDSA P-256",
        }
    }

    fn to_ssh_key(self) -> Algorithm {
        match self {
            KeyAlgorithm::Ed25519 => Algorithm::Ed25519,
            KeyAlgorithm::EcdsaP256 => Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
        }
    }
}

/// Parameters for generating an SSH keypair on disk.
#[derive(Clone)]
pub struct KeygenSpec {
    pub algorithm: KeyAlgorithm,
    pub comment: String,
    pub passphrase: Option<Zeroizing<String>>,
    pub private_path: PathBuf,
    pub overwrite: bool,
}

impl fmt::Debug for KeygenSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeygenSpec")
            .field("algorithm", &self.algorithm)
            .field("comment", &self.comment)
            .field("has_passphrase", &self.passphrase.is_some())
            .field("private_path", &self.private_path)
            .field("overwrite", &self.overwrite)
            .finish()
    }
}

/// Result of generating an SSH keypair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedKey {
    pub private_path: PathBuf,
    pub public_path: PathBuf,
    pub fingerprint: String,
    pub public_key_line: String,
}

/// Result of installing a public key on a remote host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKeyOutcome {
    Added,
    AlreadyPresent,
}

#[derive(Debug)]
pub enum KeygenError {
    InvalidPath(String),
    InvalidComment(String),
    AlreadyExists(PathBuf),
    InvalidPublicKey(String),
    Crypto(String),
    Io(std::io::Error),
    Ssh(SshError),
}

impl fmt::Display for KeygenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeygenError::InvalidPath(msg) => write!(f, "invalid key path: {msg}"),
            KeygenError::InvalidComment(msg) => write!(f, "invalid key comment: {msg}"),
            KeygenError::AlreadyExists(p) => {
                write!(f, "key file already exists: {}", p.display())
            }
            KeygenError::InvalidPublicKey(msg) => write!(f, "invalid public key: {msg}"),
            KeygenError::Crypto(msg) => write!(f, "key generation failed: {msg}"),
            KeygenError::Io(e) => write!(f, "file error: {e}"),
            KeygenError::Ssh(e) => write!(f, "SSH error: {e}"),
        }
    }
}

impl std::error::Error for KeygenError {}

impl From<std::io::Error> for KeygenError {
    fn from(e: std::io::Error) -> Self {
        KeygenError::Io(e)
    }
}

impl From<SshError> for KeygenError {
    fn from(e: SshError) -> Self {
        KeygenError::Ssh(e)
    }
}

/// Default private key path (`~/.ssh/id_ed25519` or `~/.ssh/id_ecdsa`).
pub fn default_key_path(alg: KeyAlgorithm) -> Option<PathBuf> {
    crate::platform::ssh_dir().map(|d| d.join(alg.default_filename()))
}

/// Corresponding `.pub` path for a private key path.
pub fn public_path_for(private_path: &Path) -> PathBuf {
    let mut os = private_path.as_os_str().to_os_string();
    os.push(".pub");
    PathBuf::from(os)
}

fn is_bidi_char(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

fn sanitize_comment(comment: &str) -> Result<String, KeygenError> {
    let trimmed = comment.trim();
    if trimmed.len() > 256 {
        return Err(KeygenError::InvalidComment(
            "comment must be at most 256 bytes".into(),
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || has_shell_meta(c) || is_bidi_char(c))
    {
        return Err(KeygenError::InvalidComment(
            "comment contains control or disallowed characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn has_shell_meta(c: char) -> bool {
    matches!(
        c,
        '`' | '$'
            | ';'
            | '|'
            | '&'
            | '>'
            | '<'
            | '('
            | ')'
            | '{'
            | '}'
            | '\\'
            | '\''
            | '"'
            | '*'
            | '?'
            | '['
            | ']'
            | '~'
            | '!'
            | '#'
    )
}

/// Strictly validate an OpenSSH public key line before copying or trusting it.
///
/// Rejects multiline strings, control characters, shell metacharacters, and anything that fails
/// `ssh_key::PublicKey::from_openssh`.
pub fn validate_openssh_pubkey(line: &str) -> Result<String, KeygenError> {
    if line.len() > 16 * 1024 {
        return Err(KeygenError::InvalidPublicKey(
            "public key line is too long".into(),
        ));
    }
    if line.contains('\n') || line.contains('\r') {
        return Err(KeygenError::InvalidPublicKey(
            "public key must be a single line".into(),
        ));
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(KeygenError::InvalidPublicKey("public key is empty".into()));
    }
    if trimmed.chars().any(|c| c.is_control() || is_bidi_char(c)) {
        return Err(KeygenError::InvalidPublicKey(
            "public key contains control or disallowed characters".into(),
        ));
    }
    if trimmed.chars().any(has_shell_meta) {
        return Err(KeygenError::InvalidPublicKey(
            "public key contains disallowed characters".into(),
        ));
    }
    let parsed = PublicKey::from_openssh(trimmed)
        .map_err(|e| KeygenError::InvalidPublicKey(e.to_string()))?;
    let formatted = parsed
        .to_openssh()
        .map_err(|e| KeygenError::InvalidPublicKey(e.to_string()))?;
    if formatted.contains('\n')
        || formatted.contains('\r')
        || formatted.chars().any(char::is_control)
    {
        return Err(KeygenError::InvalidPublicKey(
            "formatted public key is not a clean single line".into(),
        ));
    }
    Ok(formatted)
}

fn temp_sibling(target: &Path, suffix: &str) -> Result<PathBuf, KeygenError> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| KeygenError::InvalidPath("path has no parent directory".into()))?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| KeygenError::InvalidPath("path has no file name".into()))?;
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce)
        .map_err(|e| KeygenError::Crypto(format!("random source failed: {e}")))?;
    let hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    Ok(parent.join(format!(".{file_name}.{suffix}.{hex}.tmp")))
}

fn write_temp_file(path: &Path, data: &[u8], private: bool) -> Result<(), KeygenError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    if private {
        crate::platform::private_file(&mut opts);
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o644);
        }
    }
    let mut file = opts.open(path)?;
    if private && let Err(e) = crate::platform::restrict_file(path) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(KeygenError::Io(e));
    }
    if let Err(e) = file.write_all(data).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(KeygenError::Io(e));
    }
    Ok(())
}

fn install_temp_file(tmp: &Path, dst: &Path, overwrite: bool) -> Result<(), KeygenError> {
    if !overwrite {
        match std::fs::hard_link(tmp, dst) {
            Ok(()) => {
                let _ = std::fs::remove_file(tmp);
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(tmp);
                return Err(KeygenError::AlreadyExists(dst.to_path_buf()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                if dst.symlink_metadata().is_ok() {
                    let _ = std::fs::remove_file(tmp);
                    return Err(KeygenError::AlreadyExists(dst.to_path_buf()));
                }
            }
            Err(e) => {
                let _ = std::fs::remove_file(tmp);
                return Err(KeygenError::Io(e));
            }
        }
    }
    std::fs::rename(tmp, dst).map_err(|e| {
        let _ = std::fs::remove_file(tmp);
        KeygenError::Io(e)
    })
}

/// Move an existing private key out of the way. `None`: there was nothing there.
fn backup_private(private_path: &Path) -> Result<Option<PathBuf>, KeygenError> {
    match private_path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(KeygenError::Io(e)),
        // Only a regular file is a key to keep: a directory or a link is not moved around.
        Ok(md) if md.is_file() => {}
        Ok(_) => {
            return Err(KeygenError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "{} exists and is not a regular file; it was not touched",
                    private_path.display()
                ),
            )));
        }
    }
    let backup = temp_sibling(private_path, "old")?;
    std::fs::rename(private_path, &backup)?;
    Ok(Some(backup))
}

/// Put the moved-aside private key back. `Ok(true)`: restored; `Ok(false)`: there was none.
fn restore_private(backup: Option<&Path>, private_path: &Path) -> Result<bool, std::io::Error> {
    match backup {
        Some(b) => std::fs::rename(b, private_path).map(|()| true),
        None => Ok(false),
    }
}

/// The error of a failed install, saying what became of the previous key pair.
fn with_restore_note(
    e: KeygenError,
    what: &str,
    backup: Option<&Path>,
    restored: Result<bool, std::io::Error>,
) -> KeygenError {
    let note = match (restored, backup) {
        (Ok(true), _) => "the previous key pair was restored and is unchanged".to_string(),
        (Err(r), Some(b)) => format!(
            "the previous private key could not be put back ({r}); it is still at {}",
            b.display()
        ),
        // Nothing was moved aside: this is the plain failure, as before.
        _ => return e,
    };
    KeygenError::Io(std::io::Error::other(format!(
        "could not install the new {what}: {e}; {note}"
    )))
}

/// Generate an SSH keypair and write the private key (`0600` / restricted DACL) and `.pub` file
/// (`0644`) atomically to disk.
pub fn generate_and_write(spec: &KeygenSpec) -> Result<GeneratedKey, KeygenError> {
    if spec.private_path.as_os_str().is_empty() {
        return Err(KeygenError::InvalidPath("path is empty".into()));
    }
    let private_path = super::util::expand_tilde(&spec.private_path.to_string_lossy());
    let public_path = public_path_for(&private_path);
    let comment = sanitize_comment(&spec.comment)?;

    if !spec.overwrite {
        if private_path.symlink_metadata().is_ok() {
            return Err(KeygenError::AlreadyExists(private_path));
        }
        if public_path.symlink_metadata().is_ok() {
            return Err(KeygenError::AlreadyExists(public_path));
        }
    }

    let parent = private_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| KeygenError::InvalidPath("path has no parent directory".into()))?;
    if !parent.exists() {
        std::fs::create_dir_all(parent)?;
        crate::platform::restrict_dir(parent);
    }

    let mut rng = rand::rng();
    let mut key = PrivateKey::random(&mut rng, spec.algorithm.to_ssh_key())
        .map_err(|e| KeygenError::Crypto(e.to_string()))?;
    if !comment.is_empty() {
        key.set_comment(comment);
    }

    let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
    let pub_line = key
        .public_key()
        .to_openssh()
        .map_err(|e| KeygenError::Crypto(e.to_string()))?;
    let pub_file_contents = format!("{pub_line}\n");

    let encrypted = match spec.passphrase.as_ref().filter(|p| !p.is_empty()) {
        Some(pass) => key
            .encrypt(&mut rng, pass.as_str())
            .map_err(|e| KeygenError::Crypto(e.to_string()))?,
        None => key,
    };
    let priv_pem: Zeroizing<String> = encrypted
        .to_openssh(LineEnding::LF)
        .map_err(|e| KeygenError::Crypto(e.to_string()))?;

    let tmp_priv = temp_sibling(&private_path, "priv")?;
    let tmp_pub = temp_sibling(&public_path, "pub")?;

    write_temp_file(&tmp_priv, priv_pem.as_bytes(), true)?;
    if let Err(e) = write_temp_file(&tmp_pub, pub_file_contents.as_bytes(), false) {
        let _ = std::fs::remove_file(&tmp_priv);
        return Err(e);
    }

    // Overwriting: the old private key is moved aside (not deleted) until both new files are
    // in place. The old .pub needs no copy: a failed rename leaves it where it was.
    let backup = if spec.overwrite {
        match backup_private(&private_path) {
            Ok(b) => b,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_priv);
                let _ = std::fs::remove_file(&tmp_pub);
                return Err(e);
            }
        }
    } else {
        None
    };
    if let Err(e) = install_temp_file(&tmp_priv, &private_path, spec.overwrite) {
        let _ = std::fs::remove_file(&tmp_pub);
        let restored = restore_private(backup.as_deref(), &private_path);
        return Err(with_restore_note(
            e,
            "private key",
            backup.as_deref(),
            restored,
        ));
    }
    if let Err(e) = install_temp_file(&tmp_pub, &public_path, spec.overwrite) {
        let _ = std::fs::remove_file(&private_path);
        let restored = restore_private(backup.as_deref(), &private_path);
        return Err(with_restore_note(
            e,
            "public key",
            backup.as_deref(),
            restored,
        ));
    }
    if let Some(b) = &backup {
        let _ = std::fs::remove_file(b);
    }

    Ok(GeneratedKey {
        private_path,
        public_path,
        fingerprint,
        public_key_line: pub_line,
    })
}

/// Fixed POSIX shell command used to safely install a public key read from stdin.
/// Never contains any user/key data.
pub(crate) fn copy_public_key_command() -> &'static str {
    "sh -c 'umask 077 && mkdir -p \"$HOME/.ssh\" && chmod 700 \"$HOME/.ssh\" && f=\"$HOME/.ssh/authorized_keys\" && touch \"$f\" && chmod 600 \"$f\" && IFS= read -r key && if [ -n \"$key\" ] && grep -qxF -- \"$key\" \"$f\"; then printf \"NEKO_EXISTS\\n\"; elif [ -n \"$key\" ]; then if [ -s \"$f\" ] && [ -n \"$(tail -c 1 \"$f\")\" ]; then printf \"\\n\" >> \"$f\" || exit 1; fi && printf \"%s\\n\" \"$key\" >> \"$f\" && printf \"NEKO_ADDED\\n\"; else exit 1; fi'"
}

const COPY_KEY_TIMEOUT: Duration = Duration::from_secs(10);
const COPY_KEY_MAX_OUTPUT: usize = 4096;

/// Idempotently install `pub_key_line` into `~/.ssh/authorized_keys` over an established SSH
/// connection. The key is strictly validated first and sent over stdin—never on the command line.
pub async fn copy_public_key(
    conn: &SshConnection,
    pub_key_line: &str,
) -> Result<CopyKeyOutcome, KeygenError> {
    let validated = validate_openssh_pubkey(pub_key_line)?;
    let out = tokio::time::timeout(COPY_KEY_TIMEOUT, async {
        let mut ch = conn.open_session_channel().await?;
        ch.exec(copy_public_key_command()).await?;

        let mut io = ch.into_stream();
        let payload = format!("{validated}\n");
        io.write_all(payload.as_bytes())
            .await
            .map_err(|e| SshError::Io(e.to_string()))?;
        io.shutdown()
            .await
            .map_err(|e| SshError::Io(e.to_string()))?;
        let mut out = Vec::with_capacity(64);
        let mut buf = [0u8; 256];
        loop {
            let n = io
                .read(&mut buf)
                .await
                .map_err(|e| SshError::Io(e.to_string()))?;
            if n == 0 {
                break;
            }
            let take = n.min(COPY_KEY_MAX_OUTPUT.saturating_sub(out.len()));
            out.extend_from_slice(&buf[..take]);
            if out.len() >= COPY_KEY_MAX_OUTPUT {
                break;
            }
        }
        Ok::<_, SshError>(out)
    })
    .await
    .map_err(|_| {
        KeygenError::Ssh(SshError::Timeout {
            stage: "installing public key",
        })
    })??;

    let text = String::from_utf8_lossy(&out);
    if text.lines().any(|l| l.trim() == "NEKO_EXISTS") {
        Ok(CopyKeyOutcome::AlreadyPresent)
    } else if text.lines().any(|l| l.trim() == "NEKO_ADDED") {
        Ok(CopyKeyOutcome::Added)
    } else {
        Err(KeygenError::Ssh(SshError::Protocol(
            "remote host did not confirm authorized_keys update".into(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_ed25519_with_owner_only_permissions_and_refuses_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let priv_path = dir.path().join("id_ed25519");
        let spec = KeygenSpec {
            algorithm: KeyAlgorithm::Ed25519,
            comment: "owner@test".into(),
            passphrase: None,
            private_path: priv_path.clone(),
            overwrite: false,
        };
        let generated = generate_and_write(&spec).expect("generate ed25519");
        assert!(generated.fingerprint.starts_with("SHA256:"));
        assert!(generated.public_key_line.starts_with("ssh-ed25519 "));
        assert!(generated.public_key_line.ends_with("owner@test"));
        assert!(generated.private_path.is_file());
        assert!(generated.public_path.is_file());

        let loaded =
            PrivateKey::from_openssh(std::fs::read_to_string(&generated.private_path).unwrap())
                .expect("parse private key");
        assert_eq!(loaded.algorithm(), Algorithm::Ed25519);
        assert_eq!(
            loaded.fingerprint(HashAlg::Sha256).to_string(),
            generated.fingerprint
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let priv_mode = std::fs::metadata(&generated.private_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let pub_mode = std::fs::metadata(&generated.public_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(priv_mode, 0o600);
            // Created as 0644, so under the developer's umask (not changed here: process-wide).
            assert_eq!(pub_mode, 0o644 & !crate::platform::umask());
        }

        // Refuses overwrite when overwrite == false.
        let err = generate_and_write(&spec).unwrap_err();
        assert!(matches!(err, KeygenError::AlreadyExists(_)));

        // Succeeds when overwrite == true.
        let mut overwrite_spec = spec.clone();
        overwrite_spec.overwrite = true;
        let generated2 = generate_and_write(&overwrite_spec).expect("overwrite");
        assert_ne!(generated2.fingerprint, generated.fingerprint);
    }

    #[test]
    fn generates_ecdsa_p256_and_passphrase_encrypted_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let priv_path = dir.path().join("id_ecdsa");
        let pass = Zeroizing::new("correct-horse-battery".to_string());
        let spec = KeygenSpec {
            algorithm: KeyAlgorithm::EcdsaP256,
            comment: "ecdsa@test".into(),
            passphrase: Some(pass.clone()),
            private_path: priv_path.clone(),
            overwrite: false,
        };
        let generated = generate_and_write(&spec).expect("generate ecdsa");
        assert!(
            generated
                .public_key_line
                .starts_with("ecdsa-sha2-nistp256 ")
        );
        assert!(generated.fingerprint.starts_with("SHA256:"));

        let pem = std::fs::read_to_string(&generated.private_path).unwrap();
        let loaded = PrivateKey::from_openssh(&pem).expect("parse encrypted key");
        assert!(loaded.is_encrypted());
        assert!(loaded.decrypt("wrong-passphrase").is_err());
        let decrypted = loaded.decrypt(pass.as_str()).expect("decrypt");
        assert_eq!(
            decrypted.algorithm(),
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256
            }
        );
        assert_eq!(
            decrypted.fingerprint(HashAlg::Sha256).to_string(),
            generated.fingerprint
        );
    }

    #[test]
    fn validate_openssh_pubkey_rejects_injection_and_accepts_valid() {
        let dir = tempfile::tempdir().unwrap();
        let generated = generate_and_write(&KeygenSpec {
            algorithm: KeyAlgorithm::Ed25519,
            comment: "me@host".into(),
            passphrase: None,
            private_path: dir.path().join("id_ed25519"),
            overwrite: false,
        })
        .unwrap();

        let ok = validate_openssh_pubkey(&generated.public_key_line).expect("valid pubkey");
        assert_eq!(ok, generated.public_key_line);

        for bad in [
            "",
            "   ",
            "not-a-key",
            &format!("{}\nssh-ed25519 AAAA", generated.public_key_line),
            &format!("{}\r", generated.public_key_line),
            &format!("{}; rm -rf /", generated.public_key_line),
            &format!("{} $(id)", generated.public_key_line),
            &format!("{} `id`", generated.public_key_line),
            &format!("{} | cat", generated.public_key_line),
            &format!("{}\x00", generated.public_key_line),
            &format!("{} \x1b[31m", generated.public_key_line),
        ] {
            assert!(
                validate_openssh_pubkey(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }

        // Fixed command never interpolates keys.
        assert!(!copy_public_key_command().contains("ssh-ed25519"));
    }

    #[test]
    fn validate_openssh_pubkey_accepts_fido2_security_keys() {
        use russh::keys::ssh_key::public::{
            Ed25519PublicKey, KeyData, SkEcdsaSha2NistP256, SkEd25519,
        };

        let sk_ed = PublicKey::new(
            KeyData::SkEd25519(SkEd25519::new(Ed25519PublicKey([0x11; 32]), "ssh:")),
            "fido-ed@test",
        )
        .to_openssh()
        .expect("format sk-ed25519");
        assert!(sk_ed.starts_with("sk-ssh-ed25519@openssh.com "));
        assert_eq!(
            validate_openssh_pubkey(&sk_ed).expect("accept sk-ed25519"),
            sk_ed
        );
        assert!(validate_openssh_pubkey(&format!("{sk_ed}; id")).is_err());

        // Generate a valid NIST P-256 point via PrivateKey::random and wrap as SkEcdsaSha2NistP256.
        let mut rng = rand::rng();
        let ecdsa = PrivateKey::random(
            &mut rng,
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
        )
        .expect("random ecdsa p256");
        let ec_point = match ecdsa.public_key().key_data() {
            KeyData::Ecdsa(russh::keys::ssh_key::public::EcdsaPublicKey::NistP256(pt)) => *pt,
            other => panic!("expected NistP256 public key, got {other:?}"),
        };
        let sk_ecdsa = PublicKey::new(
            KeyData::SkEcdsaSha2NistP256(SkEcdsaSha2NistP256::new(ec_point, "ssh:")),
            "fido-ecdsa@test",
        )
        .to_openssh()
        .expect("format sk-ecdsa");
        assert!(sk_ecdsa.starts_with("sk-ecdsa-sha2-nistp256@openssh.com "));
        assert_eq!(
            validate_openssh_pubkey(&sk_ecdsa).expect("accept sk-ecdsa"),
            sk_ecdsa
        );
        assert!(validate_openssh_pubkey(&format!("{sk_ecdsa}\nnext")).is_err());
    }

    #[test]
    fn sanitize_comment_rejects_bidi_overrides() {
        assert!(sanitize_comment("user@host").is_ok());
        for bad in ["alice\u{202e}bob", "test\u{2066}rtl", "zero\u{200b}width"] {
            assert!(
                matches!(sanitize_comment(bad), Err(KeygenError::InvalidComment(_))),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_refused_when_overwrite_false() {
        let dir = tempfile::tempdir().unwrap();
        let priv_path = dir.path().join("id_dangling");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &priv_path).unwrap();
        let spec = KeygenSpec {
            algorithm: KeyAlgorithm::Ed25519,
            comment: "me@test".into(),
            passphrase: None,
            private_path: priv_path.clone(),
            overwrite: false,
        };
        assert!(matches!(
            generate_and_write(&spec),
            Err(KeygenError::AlreadyExists(_))
        ));
        assert!(
            priv_path
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // Also refuse when only the .pub target is a dangling symlink.
        let priv2 = dir.path().join("id_dangling_pub");
        let pub2 = public_path_for(&priv2);
        std::os::unix::fs::symlink(dir.path().join("missing-pub"), &pub2).unwrap();
        let spec2 = KeygenSpec {
            private_path: priv2.clone(),
            ..spec
        };
        assert!(matches!(
            generate_and_write(&spec2),
            Err(KeygenError::AlreadyExists(_))
        ));
        assert!(!priv2.exists());
    }

    #[test]
    fn a_failed_pub_install_with_overwrite_restores_the_old_private_key_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let priv_path = dir.path().join("id_pair");
        std::fs::write(&priv_path, b"OLD PRIVATE").unwrap();
        // The .pub target is a directory: renaming the new file over it fails.
        let pub_path = public_path_for(&priv_path);
        std::fs::create_dir(&pub_path).unwrap();
        let spec = KeygenSpec {
            algorithm: KeyAlgorithm::Ed25519,
            comment: "pair@test".into(),
            passphrase: None,
            private_path: priv_path.clone(),
            overwrite: true,
        };
        let err = generate_and_write(&spec).expect_err("the .pub install must fail");
        assert_eq!(
            std::fs::read(&priv_path).unwrap(),
            b"OLD PRIVATE",
            "the old private key is back, not a key without its .pub"
        );
        assert!(pub_path.is_dir(), "the old .pub is untouched");
        let text = err.to_string();
        assert!(
            text.contains("previous") && text.contains("restored"),
            "the error says what happened: {text}"
        );
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(left.is_empty(), "no temporary or backup files: {left:?}");
    }

    #[test]
    fn overwrite_refuses_a_directory_at_the_private_key_path_and_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let priv_path = dir.path().join("id_dir");
        std::fs::create_dir(&priv_path).unwrap();
        std::fs::write(priv_path.join("inner"), b"x").unwrap();
        let spec = KeygenSpec {
            algorithm: KeyAlgorithm::Ed25519,
            comment: "dir@test".into(),
            passphrase: None,
            private_path: priv_path.clone(),
            overwrite: true,
        };
        let err = generate_and_write(&spec).expect_err("a directory is not a key");
        assert!(err.to_string().contains("not a regular file"), "{err}");
        assert!(priv_path.is_dir(), "the directory was not moved aside");
        assert!(priv_path.join("inner").is_file());
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "id_dir")
            .collect();
        assert!(left.is_empty(), "no temp, backup or .pub files: {left:?}");
    }

    #[test]
    fn copy_public_key_command_ensures_trailing_newline_before_append() {
        let cmd = copy_public_key_command();
        assert!(
            cmd.contains("tail -c 1"),
            "missing trailing-newline check: {cmd}"
        );

        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::process::{Command, Stdio};

            let home = tempfile::tempdir().unwrap();
            let ssh_dir = home.path().join(".ssh");
            std::fs::create_dir_all(&ssh_dir).unwrap();
            let auth_keys = ssh_dir.join("authorized_keys");
            // Existing key WITHOUT trailing newline.
            std::fs::write(&auth_keys, "ssh-ed25519 AAAAold existing@host").unwrap();

            let new_key = "ssh-ed25519 AAAAnew new@host";
            let run = |input: &str| {
                let mut child = Command::new("sh")
                    .arg("-c")
                    .arg(cmd.strip_prefix("sh -c ").unwrap().trim_matches('\''))
                    .env("HOME", home.path())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("spawn sh");
                child
                    .stdin
                    .as_mut()
                    .unwrap()
                    .write_all(format!("{input}\n").as_bytes())
                    .unwrap();
                let out = child.wait_with_output().unwrap();
                assert!(
                    out.status.success(),
                    "sh failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };

            assert_eq!(run(new_key), "NEKO_ADDED");
            let content = std::fs::read_to_string(&auth_keys).unwrap();
            assert_eq!(
                content,
                "ssh-ed25519 AAAAold existing@host\nssh-ed25519 AAAAnew new@host\n"
            );

            // Re-running with the same key reports NEKO_EXISTS and doesn't duplicate.
            assert_eq!(run(new_key), "NEKO_EXISTS");
            assert_eq!(std::fs::read_to_string(&auth_keys).unwrap(), content);
        }
    }
}
