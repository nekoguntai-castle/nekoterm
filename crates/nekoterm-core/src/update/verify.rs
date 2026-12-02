//! The signature check. This is rule 1: nothing is installed or run that the built-in key did not
//! sign for exactly this file name and exactly this version.
//!
//! A release file `F` has a minisign signature file `F.minisig`. minisign signs the file's
//! BLAKE2b-512 hash ("pre-hashed" mode; the default of every current minisign) and then signs
//! that signature together with the **trusted comment**, so the comment cannot be changed without
//! the key. NekoTerm requires the trusted comment to be exactly
//!
//! ```text
//! file:<asset name> version:<version>      (<version> is X.Y.Z or X.Y.Z-rc.N)
//! ```
//!
//! (one space between the two fields, nothing before or after; for example
//! `file:NekoTerm-Setup-1.2.3-arm64.exe version:1.2.3`) and compares both to what the app
//! expected for the release it is installing. Without that, a genuinely signed old installer (or
//! the installer of another architecture) could be served as the new version. A signature with any
//! other trusted comment is refused, however valid it is.
//!
//! Legacy (non pre-hashed) signatures are refused: the streaming verifier does not accept them,
//! and a 400 MB file is not read into memory.

use super::config::Config;
use super::error::UpdateError;
use super::version::Version;
use minisign_verify::{Error as MsError, Signature};
use std::io::Read;

/// The trusted comment a release signature must carry for `name` at `version`.
pub fn expected_trusted_comment(name: &str, version: &Version) -> String {
    format!("file:{name} version:{version}")
}

fn refused(why: &str) -> UpdateError {
    UpdateError::Refused(why.to_string())
}

/// Decode a signature file and check its trusted comment against what is expected. This does not
/// check the signature itself; [`verify_reader`] does, and calls this first.
pub(crate) fn decode_expected(
    signature_text: &str,
    name: &str,
    version: &Version,
) -> Result<Signature, UpdateError> {
    let sig = Signature::decode(signature_text)
        .map_err(|_| refused("the signature file is not a valid signature"))?;
    if sig.trusted_comment() != expected_trusted_comment(name, version) {
        return Err(refused(
            "the signature is for a different file or version than this update",
        ));
    }
    Ok(sig)
}

/// The start of a verification by the first trusted key that matches the signature's key id.
fn trusted_stream<'a>(
    cfg: &'a Config,
    sig: &'a Signature,
) -> Result<minisign_verify::StreamVerifier<'a>, UpdateError> {
    for key in cfg.keys() {
        match key.verify_stream(sig) {
            Ok(s) => return Ok(s),
            Err(MsError::UnexpectedKeyId) => continue,
            Err(_) => return Err(refused("the signature is not of a kind NekoTerm accepts")),
        }
    }
    Err(refused(
        "the file is signed by a key NekoTerm does not trust",
    ))
}

/// Everything that can be decided from the signature file alone, before one installer byte is
/// fetched: it decodes, it names exactly this file and version, and a trusted key made it.
pub(crate) fn precheck(
    cfg: &Config,
    signature_text: &str,
    name: &str,
    version: &Version,
) -> Result<(), UpdateError> {
    let sig = decode_expected(signature_text, name, version)?;
    trusted_stream(cfg, &sig).map(|_| ())
}

/// Verify that everything `reader` yields is signed by one of the trusted keys, for exactly
/// `name` and `version`. Nothing is trusted until this returns `Ok`.
pub fn verify_reader(
    cfg: &Config,
    reader: &mut dyn Read,
    signature_text: &str,
    name: &str,
    version: &Version,
) -> Result<(), UpdateError> {
    let sig = decode_expected(signature_text, name, version)?;
    let mut stream = trusted_stream(cfg, &sig)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| UpdateError::Io(super::error::short(&e.to_string())))?;
        if n == 0 {
            break;
        }
        stream.update(&buf[..n]);
    }
    stream
        .finalize()
        .map_err(|_| refused("the signature does not match the file"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use minisign::KeyPair;

    fn v(a: u32, b: u32, c: u32) -> Version {
        Version::new(a, b, c)
    }

    fn sign(kp: &KeyPair, data: &[u8], comment: &str) -> String {
        minisign::sign(Some(&kp.pk), &kp.sk, data, Some(comment), None)
            .map(|b| b.into_string())
            .unwrap_or_default()
    }

    fn cfg_for(kp: &KeyPair) -> Config {
        Config::for_test("http://127.0.0.1:1", Some(&kp.pk.to_base64())).unwrap()
    }

    #[test]
    fn a_correct_signature_for_this_file_and_version_passes() {
        let kp = KeyPair::generate_unencrypted_keypair().unwrap();
        let data = b"installer bytes";
        for (name, ver, comment) in [
            (
                "NekoTerm-Setup-1.2.3-x64.exe",
                v(1, 2, 3),
                "file:NekoTerm-Setup-1.2.3-x64.exe version:1.2.3",
            ),
            (
                "NekoTerm-1.2.3-macos-arm64.dmg",
                v(1, 2, 3),
                "file:NekoTerm-1.2.3-macos-arm64.dmg version:1.2.3",
            ),
            (
                "NekoTerm-1.2.3-rc.4-linux-x64.tar.gz",
                Version {
                    rc: Some(4),
                    ..v(1, 2, 3)
                },
                "file:NekoTerm-1.2.3-rc.4-linux-x64.tar.gz version:1.2.3-rc.4",
            ),
        ] {
            assert_eq!(expected_trusted_comment(name, &ver), comment);
            let sig = sign(&kp, data, comment);
            let r = verify_reader(&cfg_for(&kp), &mut &data[..], &sig, name, &ver);
            assert_eq!(r, Ok(()), "{name}");
        }
    }

    #[test]
    fn refused_when_the_key_is_not_trusted() {
        let kp = KeyPair::generate_unencrypted_keypair().unwrap();
        let other = KeyPair::generate_unencrypted_keypair().unwrap();
        let data = b"x";
        let sig = sign(&other, data, "file:A version:1.0.1");
        let r = verify_reader(&cfg_for(&kp), &mut &data[..], &sig, "A", &v(1, 0, 1));
        assert!(matches!(r, Err(UpdateError::Refused(_))), "{r:?}");
    }

    #[test]
    fn refused_when_the_trusted_comment_names_another_file_or_version() {
        let kp = KeyPair::generate_unencrypted_keypair().unwrap();
        let data = b"x";
        for comment in [
            "file:B version:1.0.1",
            "file:A version:1.0.0",
            "file:A version:1.0.2",
            "file:A version:1.0.1 ",
            " file:A version:1.0.1",
            "file:A  version:1.0.1",
            "version:1.0.1 file:A",
            "file:A version:1.0.1 extra",
            "timestamp:1 file:A version:1.0.1",
            "",
        ] {
            let sig = sign(&kp, data, comment);
            let r = verify_reader(&cfg_for(&kp), &mut &data[..], &sig, "A", &v(1, 0, 1));
            assert!(
                matches!(r, Err(UpdateError::Refused(_))),
                "{comment:?}: {r:?}"
            );
        }
    }

    #[test]
    fn refused_when_the_file_differs_by_one_byte_or_is_shorter_or_longer() {
        let kp = KeyPair::generate_unencrypted_keypair().unwrap();
        let data = b"0123456789".to_vec();
        let sig = sign(&kp, &data, "file:A version:1.0.1");
        let cfg = cfg_for(&kp);
        let mut flipped = data.clone();
        flipped[4] ^= 1;
        for bad in [flipped, data[..9].to_vec(), [&data[..], b"0"].concat()] {
            let r = verify_reader(&cfg, &mut &bad[..], &sig, "A", &v(1, 0, 1));
            assert!(matches!(r, Err(UpdateError::Refused(_))), "{r:?}");
        }
    }

    #[test]
    fn refused_when_the_trusted_comment_was_edited_after_signing() {
        let kp = KeyPair::generate_unencrypted_keypair().unwrap();
        let data = b"x";
        let sig = sign(&kp, data, "file:A version:1.0.0");
        // The attacker rewrites the comment line to the expected text; the global signature no
        // longer covers it.
        let forged = sig.replace("version:1.0.0", "version:1.0.1");
        assert_ne!(forged, sig);
        let r = verify_reader(&cfg_for(&kp), &mut &data[..], &forged, "A", &v(1, 0, 1));
        assert!(matches!(r, Err(UpdateError::Refused(_))), "{r:?}");
    }

    #[test]
    fn refused_when_there_is_no_signature_or_junk() {
        let kp = KeyPair::generate_unencrypted_keypair().unwrap();
        for junk in [
            "",
            "hello",
            "untrusted comment: x\n!!!!\n",
            "<html>404</html>",
        ] {
            let r = verify_reader(&cfg_for(&kp), &mut &b"x"[..], junk, "A", &v(1, 0, 1));
            assert!(matches!(r, Err(UpdateError::Refused(_))), "{junk:?}");
        }
    }

    #[test]
    fn production_config_refuses_a_throwaway_key() {
        let kp = KeyPair::generate_unencrypted_keypair().unwrap();
        let sig = sign(&kp, b"x", "file:A version:1.0.1");
        let r = verify_reader(
            &Config::production(),
            &mut &b"x"[..],
            &sig,
            "A",
            &v(1, 0, 1),
        );
        assert!(matches!(r, Err(UpdateError::Refused(_))), "{r:?}");
    }
}
