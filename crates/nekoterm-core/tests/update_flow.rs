//! The update module against a local server and a throwaway key. The point is what it refuses:
//! each test is named for the rule it proves. After every refusal the `updates` directory holds no
//! file. Needs the cargo feature `update-test-hooks` (the dev-dependency in `Cargo.toml` turns it
//! on for `cargo test`).
#![cfg(feature = "update-test-hooks")]

mod update_support;

use minisign::KeyPair;
use nekoterm_core::update::{
    CheckOutcome, NoUpdate, Offer, Progress, UpdateError, VerifiedFile, Version, check,
    download_and_verify,
};
use std::sync::atomic::{AtomicBool, Ordering};
use update_support::{API_PATH, Fixture, Resp, TARGET, count, payload};

const CURRENT: Version = Version {
    major: 0,
    minor: 1,
    patch: 0,
};

fn offer(fx: &Fixture) -> Offer {
    match check(&fx.cfg, &CURRENT, TARGET) {
        Ok(CheckOutcome::Available(o)) => o,
        other => panic!("expected an offer, got {other:?}"),
    }
}

fn download(fx: &Fixture, o: &Offer) -> Result<VerifiedFile, UpdateError> {
    download_and_verify(
        &fx.cfg,
        "0.1.0",
        o,
        &fx.updates_dir(),
        &Progress::new(),
        &AtomicBool::new(false),
    )
}

/// Check, then download: must be refused somewhere, and leave nothing behind.
fn refused(fx: &Fixture) -> UpdateError {
    let err = match check(&fx.cfg, &CURRENT, TARGET) {
        Err(e) => e,
        Ok(CheckOutcome::Available(o)) => match download(fx, &o) {
            Err(e) => e,
            Ok(f) => panic!("accepted {:?}", f.path()),
        },
        Ok(other) => panic!("neither refused nor offered: {other:?}"),
    };
    assert_eq!(count(&fx.updates_dir()), 0, "files left after {err:?}");
    err
}

fn no_update(fx: &Fixture) -> NoUpdate {
    match check(&fx.cfg, &CURRENT, TARGET) {
        Ok(CheckOutcome::NoUpdate(n)) => n,
        other => panic!("expected no update, got {other:?}"),
    }
}

#[test]
fn a_correctly_signed_newer_release_is_offered_and_its_download_verifies() {
    let fx = Fixture::new();
    let data = payload(300_000);
    let name = fx.publish_good("0.2.0", &data);
    let o = offer(&fx);
    assert_eq!(
        o.version,
        Version {
            major: 0,
            minor: 2,
            patch: 0
        }
    );
    // The check downloaded nothing but the release document.
    assert_eq!(fx.server.paths(), vec![API_PATH.to_string()]);
    assert_eq!(count(&fx.updates_dir()), 0);

    let progress = Progress::new();
    let f = download_and_verify(
        &fx.cfg,
        "0.1.0",
        &o,
        &fx.updates_dir(),
        &progress,
        &AtomicBool::new(false),
    )
    .expect("verified");
    assert_eq!(f.path(), fx.updates_dir().join(&name));
    assert_eq!(std::fs::read(f.path()).expect("read"), data);
    assert_eq!(count(&fx.updates_dir()), 1, "only the final file");
    assert_eq!((progress.done(), progress.total()), (300_000, 300_000));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(f.path())
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(m, 0o400, "owner read only");
        let d = std::fs::metadata(fx.updates_dir())
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(d, 0o700, "owner only directory");
    }
}

#[test]
fn the_check_sends_only_a_user_agent_and_the_standard_request_headers() {
    let fx = Fixture::new();
    fx.publish_good("0.2.0", &payload(10));
    let _ = offer(&fx);
    let reqs = fx.server.requests();
    assert_eq!(reqs.len(), 1);
    let names: Vec<&str> = reqs[0].headers.iter().map(|(k, _)| k.as_str()).collect();
    for n in &names {
        assert!(
            ["host", "user-agent", "accept"].contains(n),
            "unexpected header {n}: {names:?}"
        );
    }
    let ua = &reqs[0]
        .headers
        .iter()
        .find(|(k, _)| k == "user-agent")
        .expect("ua")
        .1;
    assert_eq!(ua, "NekoTerm/0.1.0");
}

#[test]
fn refused_when_there_is_no_signature() {
    let fx = Fixture::new();
    let name = fx.publish_good("0.2.0", &payload(1000));
    let sig = format!("{name}.minisig");
    fx.server
        .route(&fx.asset_route("0.2.0", &sig), Resp::status(404));
    assert!(matches!(refused(&fx), UpdateError::Status(404)));
    // The installer itself was never requested.
    assert!(!fx.server.paths().iter().any(|p| p.ends_with(".exe")));
    // An empty or junk signature file is refused too.
    for junk in [&b""[..], b"not a signature", b"<html>x</html>"] {
        fx.server
            .route(&fx.asset_route("0.2.0", &sig), Resp::ok(junk.to_vec()));
        assert!(matches!(refused(&fx), UpdateError::Refused(_)));
    }
}

#[test]
fn refused_when_the_signature_is_by_another_key() {
    let fx = Fixture::new();
    let data = payload(5000);
    let name = fx.publish_good("0.2.0", &data);
    let other = KeyPair::generate_unencrypted_keypair().expect("kp");
    let sig = Fixture::sign_with(&other, &data, &format!("file:{name} version:0.2.0"));
    fx.server.route(
        &fx.asset_route("0.2.0", &format!("{name}.minisig")),
        Resp::ok(sig),
    );
    assert!(matches!(refused(&fx), UpdateError::Refused(_)));
}

#[test]
fn refused_when_the_trusted_comment_names_another_file() {
    let fx = Fixture::new();
    let data = payload(5000);
    let name = fx.publish_good("0.2.0", &data);
    // A genuine signature, by the right key, of the same bytes, for the other architecture's file.
    let sig = fx.sign(&data, "file:NekoTerm-Setup-0.2.0-arm64.exe version:0.2.0");
    fx.server.route(
        &fx.asset_route("0.2.0", &format!("{name}.minisig")),
        Resp::ok(sig),
    );
    assert!(matches!(refused(&fx), UpdateError::Refused(_)));
}

#[test]
fn refused_when_the_trusted_comment_carries_an_older_or_different_version() {
    // The replay: an old, genuinely signed installer served as the new version.
    let fx = Fixture::new();
    let old = payload(7000);
    let name = fx.publish_good("0.2.0", &old);
    for version in ["0.1.9", "0.1.0", "0.2.1", "0.3.0", "0.2.0 "] {
        let sig = fx.sign(&old, &format!("file:{name} version:{version}"));
        fx.server.route(
            &fx.asset_route("0.2.0", &format!("{name}.minisig")),
            Resp::ok(sig),
        );
        assert!(matches!(refused(&fx), UpdateError::Refused(_)), "{version}");
    }
    // The old installer's own, correct signature (file name and version of the old release).
    let old_name = "NekoTerm-Setup-0.1.9-x64.exe";
    let sig = fx.sign(&old, &format!("file:{old_name} version:0.1.9"));
    fx.server.route(
        &fx.asset_route("0.2.0", &format!("{name}.minisig")),
        Resp::ok(sig),
    );
    assert!(matches!(refused(&fx), UpdateError::Refused(_)));
}

#[test]
fn refused_when_the_file_is_altered_by_one_byte() {
    let fx = Fixture::new();
    let data = payload(100_000);
    let name = fx.publish_good("0.2.0", &data);
    let mut bad = data.clone();
    bad[50_000] ^= 1;
    fx.server
        .route(&fx.asset_route("0.2.0", &name), Resp::ok(bad));
    assert!(matches!(refused(&fx), UpdateError::Refused(_)));
}

#[test]
fn refused_when_the_file_is_truncated() {
    let fx = Fixture::new();
    let data = payload(100_000);
    let name = fx.publish_good("0.2.0", &data);
    let route = fx.asset_route("0.2.0", &name);
    // The body ends early and the connection closes, with no length announced.
    let mut short = Resp::ok(data[..99_000].to_vec());
    short.declare_len = None;
    fx.server.route(&route, short);
    assert!(matches!(refused(&fx), UpdateError::SizeMismatch(_)));
    // The same, announcing the full length and then stopping.
    let mut lie = Resp::ok(data[..99_000].to_vec());
    lie.declare_len = Some(100_000);
    fx.server.route(&route, lie);
    assert!(refused(&fx) != UpdateError::Cancelled);
}

#[test]
fn refused_when_the_file_is_larger_than_declared() {
    let fx = Fixture::new();
    let data = payload(100_000);
    let name = fx.publish_good("0.2.0", &data);
    let route = fx.asset_route("0.2.0", &name);
    let mut long = data.clone();
    long.extend_from_slice(&[0u8; 10]);
    // No length announced: the stream is cut at the declared size plus one.
    let mut r = Resp::ok(long.clone());
    r.declare_len = None;
    fx.server.route(&route, r);
    assert!(matches!(refused(&fx), UpdateError::SizeMismatch(_)));
    // A length that differs from the declared size is refused before the body is read.
    fx.server.route(&route, Resp::ok(long));
    assert!(matches!(refused(&fx), UpdateError::SizeMismatch(_)));
}

#[test]
fn refused_when_the_declared_size_is_over_the_cap() {
    let fx = Fixture::new();
    let tag = "v0.2.0";
    let name = "NekoTerm-Setup-0.2.0-x64.exe";
    let json = fx.release_json(
        tag,
        false,
        false,
        "big",
        "",
        &[
            (name, 400 * 1024 * 1024 + 1),
            (&format!("{name}.minisig"), 300),
        ],
    );
    fx.server.route(API_PATH, Resp::ok(json));
    let o = offer(&fx);
    assert!(
        o.installer.is_none(),
        "an installer over the cap is not offered"
    );
    assert_eq!(download(&fx, &o).map(|_| ()), Err(UpdateError::NoInstaller));
    assert!(!fx.server.paths().iter().any(|p| p.ends_with(".exe")));
    assert_eq!(count(&fx.updates_dir()), 0);
}

#[test]
fn refused_when_a_redirect_leaves_https_or_the_accepted_hosts() {
    let fx = Fixture::new();
    let data = payload(2000);
    let name = fx.publish_good("0.2.0", &data);
    let route = fx.asset_route("0.2.0", &name);
    // To plain http on another host.
    fx.server
        .route(&route, Resp::redirect("http://example.invalid/evil.exe"));
    assert!(matches!(refused(&fx), UpdateError::BadRedirect(_)));
    // To another host (same machine, a different name for it).
    let other = format!("http://localhost:{}/x.exe", fx.server.port);
    fx.server.route(&route, Resp::redirect(&other));
    assert!(matches!(refused(&fx), UpdateError::BadRedirect(_)));
    // To another port.
    fx.server
        .route(&route, Resp::redirect("http://127.0.0.1:1/x.exe"));
    assert!(matches!(refused(&fx), UpdateError::BadRedirect(_)));
    // With a user name in front of the accepted host.
    let tricky = format!("http://127.0.0.1:{}@example.invalid/x.exe", fx.server.port);
    fx.server.route(&route, Resp::redirect(&tricky));
    assert!(matches!(refused(&fx), UpdateError::BadRedirect(_)));
    // Protocol-relative and relative addresses.
    fx.server
        .route(&route, Resp::redirect("//example.invalid/x.exe"));
    assert!(matches!(refused(&fx), UpdateError::BadRedirect(_)));
    fx.server.route(&route, Resp::redirect("x.exe"));
    assert!(matches!(refused(&fx), UpdateError::BadRedirect(_)));
    // Nothing was fetched from anywhere else (the server saw only its own paths).
    assert!(
        fx.server
            .paths()
            .iter()
            .all(|p| p.starts_with("/nekoguntai-castle") || p == API_PATH)
    );
}

#[test]
fn refused_when_there_are_too_many_redirects() {
    let fx = Fixture::new();
    let data = payload(2000);
    let name = fx.publish_good("0.2.0", &data);
    let route = fx.asset_route("0.2.0", &name);
    for i in 0..12 {
        let next = if i == 11 {
            route.clone()
        } else {
            format!("/hop{}", i + 1)
        };
        let from = if i == 0 {
            route.clone()
        } else {
            format!("/hop{i}")
        };
        fx.server.route(&from, Resp::redirect(&next));
    }
    assert_eq!(refused(&fx), UpdateError::TooManyRedirects);
}

#[test]
fn a_redirect_on_the_accepted_host_is_followed() {
    let fx = Fixture::new();
    let data = payload(20_000);
    let name = fx.publish_good("0.2.0", &data);
    let route = fx.asset_route("0.2.0", &name);
    fx.server.route("/cdn/final", Resp::ok(data.clone()));
    fx.server.route(&route, Resp::redirect("/cdn/final"));
    let o = offer(&fx);
    let f = download(&fx, &o).expect("verified");
    assert_eq!(std::fs::read(f.path()).expect("read"), data);
}

#[test]
fn oversized_or_malformed_release_documents_are_refused() {
    let fx = Fixture::new();
    // Over 1 MB, declared.
    fx.server
        .route(API_PATH, Resp::ok(vec![b' '; 1024 * 1024 + 10]));
    assert_eq!(refused(&fx), UpdateError::TooLarge);
    // Over 1 MB, not declared (the connection just keeps sending).
    let mut r = Resp::ok(vec![b'['; 3 * 1024 * 1024]);
    r.declare_len = None;
    fx.server.route(API_PATH, r);
    assert_eq!(refused(&fx), UpdateError::TooLarge);
    for bad in [
        &b"{"[..],
        b"[]",
        b"{\"tag_name\":1}",
        b"<html>rate limited</html>",
        b"",
    ] {
        fx.server.route(API_PATH, Resp::ok(bad.to_vec()));
        assert!(
            matches!(refused(&fx), UpdateError::BadResponse(_)),
            "{bad:?}"
        );
    }
    fx.server.route(API_PATH, Resp::status(403));
    assert_eq!(refused(&fx), UpdateError::Status(403));
}

#[test]
fn a_tag_that_is_not_vxyz_is_no_update() {
    let fx = Fixture::new();
    for tag in [
        "0.2.0",
        "v0.2",
        "v0.2.0-rc1",
        "V0.2.0",
        "latest",
        "v0.2.0.1",
        "v00.2.0",
        "v0.2.x",
    ] {
        let json = fx.release_json(tag, false, false, "x", "", &[]);
        fx.server.route(API_PATH, Resp::ok(json));
        assert_eq!(no_update(&fx), NoUpdate::UnrecognisedTag, "{tag}");
    }
}

#[test]
fn the_same_version_and_a_lower_version_are_no_update() {
    let fx = Fixture::new();
    fx.server.route(
        API_PATH,
        Resp::ok(fx.release_json("v0.1.0", false, false, "x", "", &[])),
    );
    assert_eq!(no_update(&fx), NoUpdate::Same);
    fx.server.route(
        API_PATH,
        Resp::ok(fx.release_json("v0.0.9", false, false, "x", "", &[])),
    );
    assert_eq!(no_update(&fx), NoUpdate::Older);
}

#[test]
fn prereleases_and_drafts_are_ignored() {
    let fx = Fixture::new();
    fx.server.route(
        API_PATH,
        Resp::ok(fx.release_json("v0.9.0", false, true, "x", "", &[])),
    );
    assert_eq!(no_update(&fx), NoUpdate::Prerelease);
    fx.server.route(
        API_PATH,
        Resp::ok(fx.release_json("v0.9.0", true, false, "x", "", &[])),
    );
    assert_eq!(no_update(&fx), NoUpdate::Draft);
}

#[test]
fn an_asset_for_another_architecture_only_is_not_downloaded() {
    let fx = Fixture::new();
    let name = "NekoTerm-Setup-0.2.0-arm64.exe";
    let json = fx.release_json(
        "v0.2.0",
        false,
        false,
        "x",
        "",
        &[(name, 1000), (&format!("{name}.minisig"), 300)],
    );
    fx.server.route(API_PATH, Resp::ok(json));
    let o = offer(&fx);
    assert!(o.installer.is_none());
    assert_eq!(download(&fx, &o).map(|_| ()), Err(UpdateError::NoInstaller));
    assert_eq!(fx.server.paths(), vec![API_PATH.to_string()]);
}

#[test]
fn cancel_during_the_download_leaves_no_file() {
    let fx = Fixture::new();
    let data = payload(2_000_000);
    let name = fx.publish_good("0.2.0", &data);
    let mut slow = Resp::ok(data);
    slow.slow = Some(std::time::Duration::from_millis(20));
    fx.server.route(&fx.asset_route("0.2.0", &name), slow);
    let o = offer(&fx);
    let progress = std::sync::Arc::new(Progress::new());
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let (cfg, dir) = (fx.cfg.clone(), fx.updates_dir());
    let (p2, c2) = (progress.clone(), cancel.clone());
    let t = std::thread::spawn(move || download_and_verify(&cfg, "0.1.0", &o, &dir, &p2, &c2));
    let start = std::time::Instant::now();
    while progress.done() == 0 && start.elapsed().as_secs() < 20 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(progress.done() > 0, "the download never started");
    // While it runs, the partial file exists under a name that is not the final one.
    assert_eq!(count(&fx.updates_dir()), 1);
    cancel.store(true, Ordering::Relaxed);
    let r = t.join().expect("thread");
    assert_eq!(r.map(|_| ()), Err(UpdateError::Cancelled));
    assert!(progress.done() < 2_000_000);
    assert_eq!(count(&fx.updates_dir()), 0);
}

#[test]
fn hostile_release_notes_are_bounded_and_written_out() {
    let fx = Fixture::new();
    let notes = format!("ok\u{1b}[2J\u{202e}gnp.exe\u{200b}{}", "A".repeat(900_000));
    let json = fx.release_json("v0.2.0", false, false, "\u{202e}Name\nline2", &notes, &[]);
    assert!(json.len() < 1024 * 1024);
    fx.server.route(API_PATH, Resp::ok(json));
    let o = offer(&fx);
    assert!(o.notes.chars().count() < 8_100);
    assert!(o.title.chars().count() <= 81);
    for t in [&o.notes, &o.title] {
        assert!(
            !t.chars()
                .any(|c| (c.is_control() && c != '\n') || c == '\u{202e}' || c == '\u{200b}')
        );
    }
    assert!(o.notes.contains("\\u{1b}") && o.notes.contains("\\u{202e}"));
    assert!(!o.title.contains('\n'));
}

#[test]
fn a_refused_download_leaves_the_directory_empty_and_a_later_good_one_works() {
    let fx = Fixture::new();
    let data = payload(50_000);
    let name = fx.publish_good("0.2.0", &data);
    let route = fx.asset_route("0.2.0", &name);
    let mut bad = data.clone();
    bad[0] ^= 1;
    fx.server.route(&route, Resp::ok(bad));
    assert!(matches!(refused(&fx), UpdateError::Refused(_)));
    fx.server.route(&route, Resp::ok(data.clone()));
    let o = offer(&fx);
    let f = download(&fx, &o).expect("verified");
    assert_eq!(std::fs::read(f.path()).expect("read"), data);
}
