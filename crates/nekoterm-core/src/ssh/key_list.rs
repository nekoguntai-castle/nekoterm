//! A read-only list of the SSH keys this computer has: private key files (`~/.ssh/id_*` and the
//! files bookmarks point at) and the keys the SSH agent offers. UI-free.
//!
//! Nothing is decrypted to make the list. The public part comes from the `.pub` file next to the
//! key, from the public header of an OpenSSH or PuTTY private key file (both are readable without
//! the passphrase), or from an unencrypted private key. A key that offers none of these (an
//! encrypted legacy PEM without a `.pub`) is listed without a fingerprint.

use super::key_info::{self, parse_ppk_header};
use russh::keys::ssh_key::public::KeyData;
use russh::keys::ssh_key::{Algorithm, EcdsaCurve, HashAlg, PrivateKey, PublicKey};
use std::path::{Path, PathBuf};

/// Most key files listed (a directory with thousands of `id_*` files is not a key store).
pub const MAX_LISTED_FILES: usize = 64;

/// Where a listed key comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// A private key file.
    File(PathBuf),
    /// The SSH agent (or Pageant).
    Agent,
}

/// One row of the key list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEntry {
    pub source: KeySource,
    /// The type as `ssh-keygen -l` names it: `RSA`, `ED25519`, `ECDSA`, `DSA`, `ED25519-SK`, ...
    /// Empty when the public part is not available.
    pub kind: String,
    pub bits: Option<u32>,
    /// `SHA256:...`, as `ssh-keygen -lf` prints it.
    pub fingerprint: Option<String>,
    pub comment: String,
    /// Whether the private key file is protected by a passphrase. `None` for agent keys.
    pub passphrase: Option<bool>,
    /// The key as one OpenSSH line (`ssh-ed25519 AAAA... comment`), for "Copy public key".
    pub public_line: Option<String>,
}

impl KeyEntry {
    /// The line `ssh-keygen -lf` prints: `256 SHA256:... comment (ED25519)`.
    pub fn keygen_line(&self) -> Option<String> {
        let fp = self.fingerprint.as_ref()?;
        let bits = self
            .bits
            .map(|b| b.to_string())
            .unwrap_or_else(|| "?".into());
        let comment = if self.comment.is_empty() {
            "no comment"
        } else {
            &self.comment
        };
        Some(format!("{bits} {fp} {comment} ({})", self.kind))
    }
}

/// The key type as `ssh-keygen -l` prints it in parentheses.
pub fn key_type_label(alg: &Algorithm) -> String {
    match alg {
        Algorithm::Rsa { .. } => "RSA".into(),
        Algorithm::Dsa => "DSA".into(),
        Algorithm::Ecdsa { .. } => "ECDSA".into(),
        Algorithm::Ed25519 => "ED25519".into(),
        Algorithm::SkEcdsaSha2NistP256 => "ECDSA-SK".into(),
        Algorithm::SkEd25519 => "ED25519-SK".into(),
        other => other.as_str().to_string(),
    }
}

/// The key size in bits, for the types where `ssh-keygen -l` shows one.
pub fn key_bits(key: &PublicKey) -> Option<u32> {
    match key.key_data() {
        KeyData::Rsa(k) => Some(k.key_size()),
        KeyData::Dsa(_) => Some(1024),
        KeyData::Ecdsa(k) => Some(match k.curve() {
            EcdsaCurve::NistP256 => 256,
            EcdsaCurve::NistP384 => 384,
            EcdsaCurve::NistP521 => 521,
        }),
        KeyData::Ed25519(_) | KeyData::SkEd25519(_) | KeyData::SkEcdsaSha2NistP256(_) => Some(256),
        _ => None,
    }
}

/// A comment as one line of plain text. Comments come from files and from the agent, so they can
/// hold line breaks and other control characters; one of those in a copied public key would
/// start a second line, and a second key, in an `authorized_keys` file. Each control character
/// becomes a space, and runs of white space are folded.
pub fn clean_comment(comment: &str) -> String {
    let spaced: String = comment
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn entry_from_public(
    source: KeySource,
    key: &PublicKey,
    comment: &str,
    passphrase: Option<bool>,
) -> KeyEntry {
    let comment = clean_comment(comment);
    let comment = comment.as_str();
    let mut shown = key.clone();
    shown.set_comment(comment.to_string());
    KeyEntry {
        source,
        kind: key_type_label(&key.algorithm()),
        bits: key_bits(key),
        fingerprint: Some(key.fingerprint(HashAlg::Sha256).to_string()),
        comment: comment.to_string(),
        passphrase,
        public_line: shown.to_openssh().ok(),
    }
}

/// The key files to list: `id_*` in `ssh_dir` (without `.pub` and certificates) and the paths
/// `referenced` (bookmark key files; `~` is expanded), each once, at most [`MAX_LISTED_FILES`].
pub fn candidate_files(ssh_dir: Option<&Path>, referenced: &[String]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let push = |p: PathBuf, out: &mut Vec<PathBuf>| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    if let Some(dir) = ssh_dir
        && let Ok(rd) = std::fs::read_dir(dir)
    {
        let mut names: Vec<PathBuf> = rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("id_") && !n.ends_with(".pub"))
            })
            .collect();
        names.sort();
        for p in names {
            push(p, &mut out);
        }
    }
    for r in referenced {
        let r = r.trim();
        if r.is_empty() {
            continue;
        }
        push(super::util::expand_tilde(r), &mut out);
    }
    out.truncate(MAX_LISTED_FILES);
    out
}

/// Describe one private key file without decrypting it. `None` when it is not a private key file
/// (a missing file, a directory, a `.pub` file, anything unrecognised).
pub fn describe_key_file(path: &Path) -> Option<KeyEntry> {
    let buf = key_info::read_bounded(&key_info::expand_path(path)).ok()?;
    let text = std::str::from_utf8(&buf).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let sibling = {
        let mut s = path.as_os_str().to_owned();
        s.push(".pub");
        key_info::read_bounded(Path::new(&s))
            .ok()
            .and_then(|b| key_info::parse_public_key_bytes(&b))
    };
    let (public, encrypted) = if let Some(h) = parse_ppk_header(text) {
        (Some(h.public_key), h.encrypted)
    } else if text.contains("PRIVATE KEY-----") {
        match PrivateKey::from_openssh(&*buf) {
            Ok(k) => (Some(k.public_key().clone()), k.is_encrypted()),
            Err(_) => {
                // Legacy PEM or PKCS#8: the text says whether it is encrypted.
                let encrypted = text.contains("ENCRYPTED");
                let public = if encrypted {
                    None
                } else {
                    // Not encrypted: reading it needs no passphrase.
                    russh::keys::decode_secret_key(text, None)
                        .ok()
                        .map(|k| k.public_key().clone())
                };
                (public, encrypted)
            }
        }
    } else {
        return None;
    };
    let public = public.or_else(|| sibling.clone());
    let comment = sibling
        .as_ref()
        .map(|s| s.comment().to_string())
        .filter(|c| !c.is_empty())
        .or_else(|| public.as_ref().map(|p| p.comment().to_string()))
        .map(|c| clean_comment(&c))
        .unwrap_or_default();
    let source = KeySource::File(path.to_path_buf());
    Some(match public {
        Some(p) => entry_from_public(source, &p, &comment, Some(encrypted)),
        None => KeyEntry {
            source,
            kind: String::new(),
            bits: None,
            fingerprint: None,
            comment,
            passphrase: Some(encrypted),
            public_line: None,
        },
    })
}

/// The list of private key files: [`candidate_files`], described, in that order.
pub fn list_key_files(ssh_dir: Option<&Path>, referenced: &[String]) -> Vec<KeyEntry> {
    candidate_files(ssh_dir, referenced)
        .iter()
        .filter_map(|p| describe_key_file(p))
        .collect()
}

/// Most agent keys listed; the rest are only counted.
pub const MAX_LISTED_AGENT_KEYS: usize = 200;

/// The keys an agent offers: the first [`MAX_LISTED_AGENT_KEYS`] as rows, and how many more there
/// were.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentKeys {
    pub keys: Vec<KeyEntry>,
    pub more: usize,
}

fn agent_rows(keys: &[(PublicKey, String)]) -> AgentKeys {
    AgentKeys {
        keys: keys
            .iter()
            .take(MAX_LISTED_AGENT_KEYS)
            .map(|(k, c)| entry_from_public(KeySource::Agent, k, c, None))
            .collect(),
        more: keys.len().saturating_sub(MAX_LISTED_AGENT_KEYS),
    }
}

/// The keys the SSH agent offers (the configured agent, or the platform default: the Windows
/// OpenSSH agent pipe, then Pageant). `Err` is a one-line reason (no agent running, ...).
pub async fn list_agent_keys() -> Result<AgentKeys, String> {
    let choice =
        crate::platform::agent_choice(None)?.ok_or_else(|| "agent: none configured".to_string())?;
    let keys = super::auth::agent_public_keys(choice).await?;
    Ok(agent_rows(&keys))
}

#[cfg(test)]
mod tests {
    use super::super::ppk_fixture as fx;
    use super::*;
    use base64::Engine as _;
    use russh::keys::ssh_key::LineEnding;
    use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};
    use sha2::Digest;

    /// An Ed25519 key made from fixed bytes, and its fingerprint computed here, from the wire
    /// blob, the way `ssh-keygen -lf` does (SHA-256, base64 without padding).
    fn fixed_key(seed_byte: u8) -> (PrivateKey, String) {
        let kp = Ed25519Keypair::from_seed(&[seed_byte; 32]);
        let public = kp.public.0;
        let mut blob = Vec::new();
        blob.extend_from_slice(&11u32.to_be_bytes());
        blob.extend_from_slice(b"ssh-ed25519");
        blob.extend_from_slice(&32u32.to_be_bytes());
        blob.extend_from_slice(&public);
        let fp = format!(
            "SHA256:{}",
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(sha2::Sha256::digest(&blob))
        );
        (
            PrivateKey::new(KeypairData::Ed25519(kp), "fixed@test").expect("key"),
            fp,
        )
    }

    #[test]
    fn the_fingerprint_and_the_keygen_line_match_what_ssh_keygen_prints() {
        let (k, fp) = fixed_key(7);
        let e = entry_from_public(KeySource::Agent, k.public_key(), "fixed@test", None);
        assert_eq!(e.fingerprint.as_deref(), Some(fp.as_str()));
        assert_eq!(e.kind, "ED25519");
        assert_eq!(e.bits, Some(256));
        assert_eq!(
            e.keygen_line().expect("line"),
            format!("256 {fp} fixed@test (ED25519)")
        );
        assert!(
            e.public_line
                .as_deref()
                .is_some_and(|l| l.starts_with("ssh-ed25519 ") && l.ends_with(" fixed@test"))
        );
    }

    #[test]
    fn a_comment_with_line_breaks_cannot_start_a_second_line_in_a_copied_key() {
        let (k, _) = fixed_key(5);
        let evil = "work\nssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEVIL attacker\r\n\u{1b}[31m\u{85}x";
        let e = entry_from_public(KeySource::Agent, k.public_key(), evil, None);
        let line = e.public_line.expect("line");
        assert!(!line.contains(['\n', '\r', '\u{1b}', '\u{85}']), "{line:?}");
        assert_eq!(line.lines().count(), 1);
        assert!(line.starts_with("ssh-ed25519 "));
        assert!(!e.comment.contains(char::is_control), "{:?}", e.comment);
        assert_eq!(clean_comment("  a\tb \n c "), "a b c");
    }

    #[test]
    fn a_comment_in_a_pub_file_is_cleaned_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (k, _) = fixed_key(6);
        let p = dir.path().join("id_c");
        std::fs::write(&p, k.to_openssh(LineEnding::LF).expect("pem").as_bytes()).expect("w");
        let mut with = k.public_key().clone();
        with.set_comment("nice\u{7}name");
        std::fs::write(dir.path().join("id_c.pub"), with.to_openssh().expect("pub")).expect("w");
        let e = describe_key_file(&p).expect("listed");
        assert_eq!(e.comment, "nice name");
    }

    #[test]
    fn only_the_first_agent_keys_are_rows_and_the_rest_are_counted() {
        let (k, _) = fixed_key(8);
        let many: Vec<(PublicKey, String)> = (0..MAX_LISTED_AGENT_KEYS + 7)
            .map(|i| (k.public_key().clone(), format!("k{i}")))
            .collect();
        let r = agent_rows(&many);
        assert_eq!((r.keys.len(), r.more), (MAX_LISTED_AGENT_KEYS, 7));
        assert_eq!(agent_rows(&many[..3]).more, 0);
    }

    #[test]
    fn a_key_without_comment_prints_no_comment_like_ssh_keygen() {
        let (k, fp) = fixed_key(9);
        let e = entry_from_public(KeySource::Agent, k.public_key(), "", None);
        assert_eq!(
            e.keygen_line().expect("line"),
            format!("256 {fp} no comment (ED25519)")
        );
    }

    #[test]
    fn bits_and_type_labels_follow_the_key_type() {
        use russh::keys::ssh_key::EcdsaCurve as C;
        for (curve, bits) in [(C::NistP256, 256), (C::NistP384, 384), (C::NistP521, 521)] {
            let k = fx::random_key(Algorithm::Ecdsa { curve });
            let e = entry_from_public(KeySource::Agent, k.public_key(), "", None);
            assert_eq!((e.kind.as_str(), e.bits), ("ECDSA", Some(bits)));
        }
        let rsa = PublicKey::from_openssh(&describe_key_file_rsa_pub()).expect("rsa");
        let e = entry_from_public(KeySource::Agent, &rsa, "", None);
        assert_eq!((e.kind.as_str(), e.bits), ("RSA", Some(3072)));
    }

    /// The public line of the published 3072-bit RSA PuTTY key.
    fn describe_key_file_rsa_pub() -> String {
        let h = parse_ppk_header(fx::RSA_V3).expect("header");
        h.public_key.to_openssh().expect("line")
    }

    #[test]
    fn files_are_listed_with_passphrase_state_and_without_decrypting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir(&ssh).expect("dir");
        let (plain, plain_fp) = fixed_key(1);
        let (enc_src, enc_fp) = fixed_key(2);
        let enc = enc_src
            .encrypt(&mut rand::rng(), "secret")
            .expect("encrypt");
        std::fs::write(
            ssh.join("id_ed25519"),
            plain.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("w");
        std::fs::write(
            ssh.join("id_ed25519.pub"),
            plain.public_key().to_openssh().expect("pub"),
        )
        .expect("w");
        std::fs::write(
            ssh.join("id_work"),
            enc.to_openssh(LineEnding::LF).expect("pem").as_bytes(),
        )
        .expect("w");
        std::fs::write(ssh.join("id_putty.ppk"), fx::ED25519_V3_ENC).expect("w");
        std::fs::write(ssh.join("known_hosts"), "x").expect("w");
        std::fs::write(ssh.join("id_notakey"), "hello").expect("w");
        let elsewhere = dir.path().join("deploy.ppk");
        std::fs::write(&elsewhere, fx::P256_V3).expect("w");

        let list = list_key_files(
            Some(&ssh),
            &[
                elsewhere.to_string_lossy().into_owned(),
                ssh.join("id_work").to_string_lossy().into_owned(), // listed once
                dir.path().join("missing").to_string_lossy().into_owned(),
            ],
        );
        let by = |name: &str| {
            list.iter()
                .find(|e| matches!(&e.source, KeySource::File(p) if p.file_name().is_some_and(|n| n == name)))
                .unwrap_or_else(|| panic!("{name} not listed in {list:?}"))
        };
        assert_eq!(list.len(), 4, "{list:?}");
        let plain_e = by("id_ed25519");
        assert_eq!(plain_e.fingerprint.as_deref(), Some(plain_fp.as_str()));
        assert_eq!(plain_e.passphrase, Some(false));
        assert_eq!(plain_e.comment, "fixed@test");
        let enc_e = by("id_work");
        assert_eq!(enc_e.fingerprint.as_deref(), Some(enc_fp.as_str()));
        assert_eq!(enc_e.passphrase, Some(true));
        let ppk = by("id_putty.ppk");
        assert_eq!((ppk.passphrase, ppk.kind.as_str()), (Some(true), "ED25519"));
        assert_eq!(ppk.comment, "user@example.com");
        let p256 = by("deploy.ppk");
        assert_eq!((p256.passphrase, p256.bits), (Some(false), Some(256)));
    }

    #[test]
    fn an_encrypted_legacy_pem_without_a_pub_file_is_listed_without_a_fingerprint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("id_rsa");
        std::fs::write(
            &p,
            "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,000102030405060708090a0b0c0d0e0f\n\nAAAA\n-----END RSA PRIVATE KEY-----\n",
        )
        .expect("w");
        let e = describe_key_file(&p).expect("listed");
        assert_eq!(
            (e.passphrase, e.fingerprint.clone(), e.public_line.clone()),
            (Some(true), None, None)
        );
        assert_eq!(e.keygen_line(), None);
    }

    #[test]
    fn listing_never_includes_private_key_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (k, _) = fixed_key(3);
        let p = dir.path().join("id_x");
        std::fs::write(&p, k.to_openssh(LineEnding::LF).expect("pem").as_bytes()).expect("w");
        let e = describe_key_file(&p).expect("listed");
        let shown = format!("{e:?}");
        assert!(!shown.contains("OPENSSH PRIVATE"), "{shown}");
        let seed = [3u8; 32];
        let b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(seed);
        assert!(!shown.contains(&b64), "{shown}");
    }
}
