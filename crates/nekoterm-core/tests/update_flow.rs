//! The update module against a local server and a throwaway key. The point is what it refuses:
//! each test is named for the rule it proves. After every refusal the `updates` directory holds no
//! file. Needs the cargo feature `update-test-hooks` (`required-features` in `Cargo.toml`; run with
//! `scripts/test-update-hooks.sh`, in its own target directory: nothing turns the feature on for a
//! normal build).
#![cfg(feature = "update-test-hooks")]

mod update_support;

use minisign::KeyPair;
use nekoterm_core::update::{
    Channel, CheckOutcome, MAX_API_BYTES, MAX_API_LIST_BYTES, NoUpdate, Offer, Progress,
    UpdateError, VerifiedFile, Version, background_asset_name, check, check_on, check_with_timeout,
    download_and_verify, download_and_verify_hooked, download_background,
};
use std::sync::atomic::{AtomicBool, Ordering};
use update_support::{API_PATH, Fixture, LIST_PATH, Resp, TARGET, count, payload};

const CURRENT: Version = Version::new(0, 1, 0);

fn offer(fx: &Fixture) -> Offer {
    match check(&fx.cfg, &CURRENT, TARGET) {
        Ok(CheckOutcome::Available(o)) => o,
        other => panic!("expected an offer, got {other:?}"),
    }
}

/// An offer as an unsupported system gets: a version and no installer.
fn bare_offer() -> Offer {
    Offer {
        version: Version::new(0, 2, 0),
        title: String::new(),
        notes: String::new(),
        installer: None,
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

/// The signature file was looked at and the installer itself was never asked for.
fn installer_never_requested(fx: &Fixture) {
    let paths = fx.server.paths();
    assert!(
        paths.iter().any(|p| p.ends_with(".minisig")),
        "the signature was not even requested: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p.ends_with(".exe")),
        "the installer was requested although the signature was wrong: {paths:?}"
    );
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
    assert_eq!(o.version, Version::new(0, 2, 0));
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
    installer_never_requested(&fx);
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
    // Decided on the signature alone: the installer was never asked for.
    installer_never_requested(&fx);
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
        installer_never_requested(&fx);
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
    assert_eq!(
        refused(&fx),
        UpdateError::SizeMismatch("fewer bytes than declared".into())
    );
    // The same, announcing the full length and then stopping: the stream breaks, which is a
    // network error or a size error (never an accepted file, never a refusal of another kind).
    let mut lie = Resp::ok(data[..99_000].to_vec());
    lie.declare_len = Some(100_000);
    fx.server.route(&route, lie);
    match refused(&fx) {
        UpdateError::SizeMismatch(_) | UpdateError::Network(_) => {}
        other => panic!("a truncated body gave {other:?}"),
    }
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
    assert_eq!(
        refused(&fx),
        UpdateError::SizeMismatch("more bytes than declared".into())
    );
}

#[test]
fn an_endless_body_is_cut_at_the_declared_size_and_never_written_beyond_it() {
    let fx = Fixture::new();
    let data = payload(100_000);
    let name = fx.publish_good("0.2.0", &data);
    fx.server
        .route(&fx.asset_route("0.2.0", &name), Resp::endless());
    let o = offer(&fx);
    let progress = std::sync::Arc::new(Progress::new());
    let (cfg, dir, p2) = (fx.cfg.clone(), fx.updates_dir(), progress.clone());
    let t = std::thread::spawn(move || {
        download_and_verify(&cfg, "0.1.0", &o, &dir, &p2, &AtomicBool::new(false)).map(|_| ())
    });
    // A refusal that waited for the end of an endless body would never come.
    let start = std::time::Instant::now();
    while !t.is_finished() && start.elapsed().as_secs() < 30 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        t.is_finished(),
        "the download of an endless body never ended"
    );
    assert_eq!(
        t.join().expect("thread"),
        Err(UpdateError::SizeMismatch("more bytes than declared".into()))
    );
    // The counter of bytes written never passed the declared size, and nothing is left on disk.
    assert!(
        progress.done() <= 100_000,
        "wrote {} bytes",
        progress.done()
    );
    assert_eq!(count(&fx.updates_dir()), 0);
}

#[test]
fn a_content_length_that_differs_from_the_declared_size_is_refused_before_the_body() {
    let fx = Fixture::new();
    let data = payload(100_000);
    let name = fx.publish_good("0.2.0", &data);
    let route = fx.asset_route("0.2.0", &name);
    // The right bytes under a wrong announcement, in both directions.
    for announced in [100_001usize, 99_999] {
        let mut r = Resp::ok(data.clone());
        r.declare_len = Some(announced);
        fx.server.route(&route, r);
        let o = offer(&fx);
        let progress = Progress::new();
        let r = download_and_verify(
            &fx.cfg,
            "0.1.0",
            &o,
            &fx.updates_dir(),
            &progress,
            &AtomicBool::new(false),
        );
        assert_eq!(
            r.map(|_| ()),
            Err(UpdateError::SizeMismatch(
                "the server announced another size".into()
            )),
            "{announced}"
        );
        // Not one body byte was written: the decision came from the header.
        assert_eq!(progress.done(), 0, "{announced}");
        assert_eq!(count(&fx.updates_dir()), 0);
    }
}

#[test]
fn a_signature_file_over_the_bound_is_refused_and_the_installer_not_requested() {
    let fx = Fixture::new();
    let data = payload(5000);
    let name = fx.publish_good("0.2.0", &data);
    let sig_route = fx.asset_route("0.2.0", &format!("{name}.minisig"));
    // Declared too long (the body is short: only the declared length can refuse it).
    let mut lie = Resp::ok(b"x".to_vec());
    lie.declare_len = Some(5000);
    fx.server.route(&sig_route, lie);
    assert_eq!(refused(&fx), UpdateError::TooLarge);
    installer_never_requested(&fx);
    // Not declared, and endless: the read stops at the bound.
    fx.server.route(&sig_route, Resp::endless());
    assert_eq!(refused(&fx), UpdateError::TooLarge);
    assert!(
        fx.server.bytes_sent() < 5 * 1024 * 1024,
        "the signature read went on and on"
    );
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
    assert_eq!(
        no_update(&fx),
        NoUpdate::NoPackage,
        "an installer over the cap is not offered"
    );
    // Defence in depth: an offer without an installer is still refused by the download.
    let o = bare_offer();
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

/// A chain of `hops` redirects that ends at the real asset.
fn redirect_chain(fx: &Fixture, route: &str, hops: usize) {
    for i in 0..hops {
        let from = if i == 0 {
            route.to_string()
        } else {
            format!("/hop{i}")
        };
        let to = if i == hops - 1 {
            "/cdn/final".to_string()
        } else {
            format!("/hop{}", i + 1)
        };
        fx.server.route(&from, Resp::redirect(&to));
    }
}

#[test]
fn the_redirect_cap_is_exactly_max_redirects() {
    let fx = Fixture::new();
    let data = payload(2000);
    let name = fx.publish_good("0.2.0", &data);
    let route = fx.asset_route("0.2.0", &name);
    fx.server.route("/cdn/final", Resp::ok(data.clone()));
    let max = nekoterm_core::update::MAX_REDIRECTS as usize;
    // MAX_REDIRECTS hops are followed...
    redirect_chain(&fx, &route, max);
    let o = offer(&fx);
    let f = download(&fx, &o).expect("the last allowed hop");
    assert_eq!(std::fs::read(f.path()).expect("read"), data);
    drop(f);
    std::fs::remove_dir_all(fx.updates_dir()).expect("clean");
    // ...one more is refused.
    redirect_chain(&fx, &route, max + 1);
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
    // Over 1 MB, declared and sent.
    fx.server
        .route(API_PATH, Resp::ok(vec![b' '; MAX_API_BYTES as usize + 10]));
    assert_eq!(refused(&fx), UpdateError::TooLarge);
    // Over 1 MB (but still under the 4 MB list cap) by the declared length alone: proves the
    // stable channel still enforces MAX_API_BYTES without waiting for the body.
    let mut lie = Resp::ok(b"{}".to_vec());
    lie.declare_len = Some(MAX_API_BYTES as usize + 1024);
    fx.server.route(API_PATH, lie);
    assert_eq!(refused(&fx), UpdateError::TooLarge);
    // Over 1 MB (and under the 4 MB list cap), not declared (the connection just keeps sending).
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
    assert_eq!(no_update(&fx), NoUpdate::NoPackage);
    let o = bare_offer();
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
    let json = fx.release_json(
        "v0.2.0",
        false,
        false,
        "\u{202e}Name\nline2",
        &notes,
        &[
            ("NekoTerm-Setup-0.2.0-x64.exe", 1000),
            ("NekoTerm-Setup-0.2.0-x64.exe.minisig", 300),
        ],
    );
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

#[test]
fn no_published_release_is_no_update_not_an_error() {
    // GitHub answers 404 to `releases/latest` when the repository has no (non-prerelease) release.
    let fx = Fixture::new();
    fx.server.route(API_PATH, Resp::status(404));
    assert_eq!(no_update(&fx), NoUpdate::NoRelease);
    // Other statuses stay errors.
    for code in [403u16, 429, 500, 503] {
        fx.server.route(API_PATH, Resp::status(code));
        assert_eq!(refused(&fx), UpdateError::Status(code));
    }
    // A 404 on the signature or the installer is an error of the download, not "no update".
    let name = fx.publish_good("0.2.0", &payload(1000));
    fx.server
        .route(&fx.asset_route("0.2.0", &name), Resp::status(404));
    assert_eq!(refused(&fx), UpdateError::Status(404));
}

#[test]
fn one_deadline_covers_every_redirect_hop_of_the_lookup() {
    let fx = Fixture::new();
    fx.publish_good("0.2.0", &payload(100));
    // API -> /h1 -> /h2 -> /h3 -> /final, 600 ms per hop: each hop is quick enough alone.
    let delay = std::time::Duration::from_millis(600);
    for (from, to) in [
        (API_PATH, "/h1"),
        ("/h1", "/h2"),
        ("/h2", "/h3"),
        ("/h3", "/final"),
    ] {
        let mut r = Resp::redirect(to);
        r.delay = Some(delay);
        fx.server.route(from, r);
    }
    let json = fx.release_json(
        "v0.2.0",
        false,
        false,
        "x",
        "",
        &[
            ("NekoTerm-Setup-0.2.0-x64.exe", 1000),
            ("NekoTerm-Setup-0.2.0-x64.exe.minisig", 300),
        ],
    );
    fx.server.route("/final", Resp::ok(json));
    let total = std::time::Duration::from_millis(1500);
    let started = std::time::Instant::now();
    let r = check_with_timeout(&fx.cfg, &CURRENT, TARGET, total);
    assert!(
        matches!(r, Err(UpdateError::Network(ref w)) if w.contains("timed out")),
        "{r:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_millis(2500),
        "took {:?}",
        started.elapsed()
    );
    // With time enough the same chain works (it is the deadline that stopped it).
    let r = check_with_timeout(
        &fx.cfg,
        &CURRENT,
        TARGET,
        std::time::Duration::from_secs(20),
    );
    assert!(matches!(r, Ok(CheckOutcome::Available(_))), "{r:?}");
}

#[test]
fn cancel_wins_until_the_download_commits() {
    let fx = Fixture::new();
    let data = payload(50_000);
    fx.publish_good("0.2.0", &data);
    let o = offer(&fx);
    let cancel = AtomicBool::new(false);
    // The cancel arrives after the signature was checked and before the call returns.
    let r = download_and_verify_hooked(
        &fx.cfg,
        "0.1.0",
        &o,
        &fx.updates_dir(),
        &Progress::new(),
        &cancel,
        &|| cancel.store(true, Ordering::Relaxed),
    );
    assert_eq!(r.map(|_| ()), Err(UpdateError::Cancelled));
    assert_eq!(
        count(&fx.updates_dir()),
        0,
        "a cancelled download left a file"
    );
    // Without a cancel the same download is accepted.
    let ok = download_and_verify_hooked(
        &fx.cfg,
        "0.1.0",
        &o,
        &fx.updates_dir(),
        &Progress::new(),
        &AtomicBool::new(false),
        &|| {},
    );
    assert!(ok.is_ok());
}

#[cfg(unix)]
#[test]
fn a_symlinked_updates_directory_is_replaced_and_the_download_never_goes_through_it() {
    let fx = Fixture::new();
    let data = payload(20_000);
    fx.publish_good("0.2.0", &data);
    let target = fx.tmp.path().join("elsewhere");
    std::fs::create_dir_all(target.join("sub")).expect("dir");
    std::fs::write(target.join("keep.txt"), b"k").expect("file");
    std::fs::write(target.join("sub").join("deep.txt"), b"d").expect("file");
    std::os::unix::fs::symlink(&target, fx.updates_dir()).expect("link");
    let o = offer(&fx);
    let f = download(&fx, &o).expect("verified");
    assert!(
        !std::fs::symlink_metadata(fx.updates_dir())
            .expect("meta")
            .file_type()
            .is_symlink()
    );
    assert!(f.path().starts_with(fx.updates_dir()));
    assert_eq!(count(&target), 2, "something was written through the link");
    assert!(target.join("keep.txt").is_file() && target.join("sub").join("deep.txt").is_file());
}

#[test]
fn a_verified_file_is_revalidated_and_can_be_discarded() {
    let fx = Fixture::new();
    let data = payload(20_000);
    fx.publish_good("0.2.0", &data);
    let o = offer(&fx);
    let f = download(&fx, &o).expect("verified");
    assert_eq!(f.revalidate(), Ok(()));
    let path = f.path().to_path_buf();
    #[cfg(unix)]
    {
        // Deleted behind the app's back (Windows would refuse: the file is held open).
        std::fs::remove_file(&path).expect("remove");
        assert!(f.revalidate().is_err(), "a deleted file is not ready");
        // Replaced by another file of the same size.
        std::fs::write(&path, vec![0u8; 20_000]).expect("write");
        assert!(
            f.revalidate().is_err(),
            "another file is not the verified one"
        );
    }
    f.discard();
    assert!(!path.exists());
}

// ---- the release-candidate channel

const RC: Channel = Channel::ReleaseCandidates;

fn rc(n: u32) -> Version {
    Version {
        rc: Some(n),
        ..Version::new(0, 1, 0)
    }
}

fn check_rc(fx: &Fixture, current: &Version, ch: Channel) -> Result<CheckOutcome, UpdateError> {
    check_on(&fx.cfg, current, TARGET, ch, None)
}

fn offered_on(fx: &Fixture, current: &Version, ch: Channel) -> Offer {
    match check_rc(fx, current, ch) {
        Ok(CheckOutcome::Available(o)) => o,
        other => panic!("expected an offer, got {other:?}"),
    }
}

fn not_offered_on(fx: &Fixture, current: &Version, ch: Channel) {
    match check_rc(fx, current, ch) {
        Ok(CheckOutcome::NoUpdate(_)) => {}
        other => panic!("expected no update, got {other:?}"),
    }
}

#[test]
fn an_rc_build_sees_the_next_rc_on_the_release_candidate_channel_and_installs_it() {
    let fx = Fixture::new();
    let data = payload(5000);
    fx.publish_list(&[("v0.1.0-rc.1", false), ("v0.1.0-rc.2", false)], &data);
    let o = offered_on(&fx, &rc(1), RC);
    assert_eq!(o.version, rc(2));
    assert_eq!(fx.server.paths(), vec![LIST_PATH.to_string()]);
    // The same signed download path: the trusted comment carries the full version.
    let f = download_and_verify(
        &fx.cfg,
        "0.1.0-rc.1",
        &o,
        &fx.updates_dir(),
        &Progress::new(),
        &AtomicBool::new(false),
    )
    .expect("verified");
    assert_eq!(std::fs::read(f.path()).expect("read"), data);
    assert!(f.path().ends_with("NekoTerm-Setup-0.1.0-rc.2-x64.exe"));
}

#[test]
fn the_release_candidate_channel_checks_the_signature_like_the_stable_one() {
    let fx = Fixture::new();
    let data = payload(2000);
    fx.publish_list(&[("v0.1.0-rc.2", false)], &data);
    let o = offered_on(&fx, &rc(1), RC);
    // A signature that names another version in the trusted comment is refused.
    let name = "NekoTerm-Setup-0.1.0-rc.2-x64.exe";
    let sig = fx.sign(&data, &format!("file:{name} version:0.1.0-rc.3"));
    fx.server.route(
        &Fixture::asset_path("v0.1.0-rc.2", &format!("{name}.minisig")),
        Resp::ok(sig),
    );
    let r = download_and_verify(
        &fx.cfg,
        "0.1.0-rc.1",
        &o,
        &fx.updates_dir(),
        &Progress::new(),
        &AtomicBool::new(false),
    );
    assert!(matches!(r, Err(UpdateError::Refused(_))));
    assert_eq!(count(&fx.updates_dir()), 0);
}

#[test]
fn a_stable_build_does_not_see_an_rc_of_the_next_version_unless_opted_in() {
    let fx = Fixture::new();
    fx.publish_list(&[("v0.1.1-rc.1", false), ("v0.1.0", false)], &payload(100));
    let stable = Version::new(0, 1, 0);
    // The stable channel asks `releases/latest` only; the list is never requested.
    fx.server.route(
        API_PATH,
        Resp::ok(fx.release_json("v0.1.0", false, false, "x", "", &[])),
    );
    assert_eq!(no_update(&fx), NoUpdate::Same);
    assert_eq!(fx.server.paths(), vec![API_PATH.to_string()]);
    // Even a document that names an rc as the latest release is refused there.
    fx.server.route(
        API_PATH,
        Resp::ok(fx.release_json("v0.1.1-rc.1", false, true, "x", "", &[])),
    );
    assert_eq!(no_update(&fx), NoUpdate::Prerelease);
    // Opted into release candidates, the same build sees it.
    let o = offered_on(&fx, &stable, RC);
    assert_eq!(
        o.version,
        Version {
            rc: Some(1),
            ..Version::new(0, 1, 1)
        }
    );
}

#[test]
fn drafts_and_malformed_tags_are_skipped_in_the_list() {
    let fx = Fixture::new();
    fx.publish_list(
        &[
            ("v0.1.0-rc.9", true),
            ("latest", false),
            ("v0.1.0-rc1", false),
            ("v0.1.0-beta.1", false),
            ("v0.1.0-rc.3", false),
        ],
        &payload(100),
    );
    assert_eq!(offered_on(&fx, &rc(1), RC).version, rc(3));
    // Only skipped entries are above the running version: no update.
    not_offered_on(&fx, &rc(3), RC);
}

#[test]
fn the_highest_version_wins_whatever_the_order_and_a_final_beats_its_rcs() {
    let fx = Fixture::new();
    fx.publish_list(
        &[
            ("v0.1.0-rc.2", false),
            ("v0.1.0", false),
            ("v0.1.0-rc.3", false),
            ("v0.0.9", false),
        ],
        &payload(100),
    );
    assert_eq!(offered_on(&fx, &rc(1), RC).version, Version::new(0, 1, 0));
    // Never a downgrade: the final build is offered neither rc.3 nor its own version.
    not_offered_on(&fx, &Version::new(0, 1, 0), RC);
    not_offered_on(&fx, &Version::new(0, 1, 5), RC);
}

#[test]
fn a_release_list_over_the_size_bound_is_refused() {
    let fx = Fixture::new();
    let go = |fx: &Fixture| check_rc(fx, &rc(1), RC).unwrap_err();
    // Exact boundary: MAX_API_LIST_BYTES is accepted (declared and undeclared), + 1 is refused.
    let mut exact = vec![0x20u8; MAX_API_LIST_BYTES as usize];
    exact[0] = b'[';
    exact[1] = b']';
    fx.server.route(LIST_PATH, Resp::ok(exact.clone()));
    assert_eq!(
        check_rc(&fx, &rc(1), RC).unwrap(),
        CheckOutcome::NoUpdate(NoUpdate::NoRelease)
    );
    let mut exact_streamed = Resp::ok(exact);
    exact_streamed.declare_len = None;
    fx.server.route(LIST_PATH, exact_streamed);
    assert_eq!(
        check_rc(&fx, &rc(1), RC).unwrap(),
        CheckOutcome::NoUpdate(NoUpdate::NoRelease)
    );
    fx.server.route(
        LIST_PATH,
        Resp::ok(vec![0x20u8; MAX_API_LIST_BYTES as usize + 1]),
    );
    assert_eq!(go(&fx), UpdateError::TooLarge);
    let mut lie = Resp::ok(b"[]".to_vec());
    lie.declare_len = Some(MAX_API_LIST_BYTES as usize + 1);
    fx.server.route(LIST_PATH, lie);
    assert_eq!(go(&fx), UpdateError::TooLarge);
    let mut endless = Resp::ok(vec![0x5bu8; MAX_API_LIST_BYTES as usize + 1024 * 1024]);
    endless.declare_len = None;
    fx.server.route(LIST_PATH, endless);
    assert_eq!(go(&fx), UpdateError::TooLarge);
    for bad in [&b"{"[..], b"{}", b"<html>rate limited</html>", b""] {
        fx.server.route(LIST_PATH, Resp::ok(bad.to_vec()));
        assert!(matches!(go(&fx), UpdateError::BadResponse(_)), "{bad:?}");
    }
    fx.server.route(LIST_PATH, Resp::status(500));
    assert_eq!(go(&fx), UpdateError::Status(500));
}

#[test]
fn a_release_list_over_single_release_bound_within_list_bound_is_accepted() {
    let fx = Fixture::new();
    let data = payload(100);
    let name = "NekoTerm-Setup-0.1.0-rc.2-x64.exe";
    let sig_name = format!("{name}.minisig");
    let sig = fx.sign(&data, &format!("file:{name} version:0.1.0-rc.2"));
    let filler_names: Vec<String> = (0..120)
        .map(|i| format!("NekoTerm-extra-asset-{i:03}-padding-to-grow-release-json.bin"))
        .collect();
    let notes = "A".repeat(120_000);
    let older_assets: Vec<(&str, u64)> = filler_names.iter().map(|s| (s.as_str(), 1024)).collect();
    let older_entry = fx.release_json(
        "v0.1.0-rc.1",
        false,
        true,
        "Release 0.1.0-rc.1",
        &notes,
        &older_assets,
    );
    let mut newer_assets = vec![(name, data.len() as u64), (&sig_name, sig.len() as u64)];
    newer_assets.extend(older_assets);
    let newer_entry = fx.release_json(
        "v0.1.0-rc.2",
        false,
        true,
        "Release 0.1.0-rc.2",
        &notes,
        &newer_assets,
    );
    // 9 older entries first, winning entry 10th: exercises full-list traversal over >1 MiB.
    let mut docs = vec![older_entry; 9];
    docs.push(newer_entry);
    let body = format!("[{}]", docs.join(","));
    assert!(
        body.len() > MAX_API_BYTES as usize && body.len() < MAX_API_LIST_BYTES as usize,
        "unexpected list length: {}",
        body.len()
    );
    // Declared Content-Length.
    fx.server.route(LIST_PATH, Resp::ok(body.clone()));
    let o = offered_on(&fx, &rc(1), RC);
    assert_eq!(o.version, rc(2));
    assert_eq!(o.installer.as_ref().expect("installer").name, name);
    // Undeclared / streamed response (exercises ureq's streaming body limit above MAX_API_BYTES).
    let mut streamed = Resp::ok(body);
    streamed.declare_len = None;
    fx.server.route(LIST_PATH, streamed);
    let o = offered_on(&fx, &rc(1), RC);
    assert_eq!(o.version, rc(2));
    assert_eq!(o.installer.expect("installer").name, name);
}

#[test]
fn the_list_lookup_sends_the_same_headers_and_a_bounded_page() {
    let fx = Fixture::new();
    fx.publish_list(&[("v0.1.0-rc.2", false)], &payload(10));
    let _ = offered_on(&fx, &rc(1), RC);
    let reqs = fx.server.requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].path.ends_with("/releases?per_page=10"));
    for (k, _) in &reqs[0].headers {
        assert!(
            ["host", "user-agent", "accept"].contains(&k.as_str()),
            "{k}"
        );
    }
    let ua = &reqs[0]
        .headers
        .iter()
        .find(|(k, _)| k == "user-agent")
        .expect("ua")
        .1;
    assert_eq!(ua, "NekoTerm/0.1.0-rc.1");
}

#[test]
fn a_404_on_the_list_is_no_release_not_an_error() {
    let fx = Fixture::new();
    fx.server.route(LIST_PATH, Resp::status(404));
    assert_eq!(
        check_rc(&fx, &rc(1), RC).unwrap(),
        CheckOutcome::NoUpdate(NoUpdate::NoRelease)
    );
    fx.server.route(LIST_PATH, Resp::ok(b"[]".to_vec()));
    assert_eq!(
        check_rc(&fx, &rc(1), RC).unwrap(),
        CheckOutcome::NoUpdate(NoUpdate::NoRelease)
    );
}

#[test]
fn an_asset_on_a_foreign_host_in_the_list_is_not_an_installer() {
    let fx = Fixture::new();
    let name = "NekoTerm-Setup-0.1.0-rc.2-x64.exe";
    let sig = format!("{name}.minisig");
    let foreign = |n: &str| {
        serde_json::json!({
            "name": n, "size": 100,
            "browser_download_url": format!("https://evil.test/nekoguntai-castle/nekoterm/releases/download/v0.1.0-rc.2/{n}"),
        })
    };
    let doc = serde_json::json!([{
        "tag_name": "v0.1.0-rc.2", "draft": false, "prerelease": true,
        "name": "x", "body": "", "assets": [foreign(name), foreign(&sig)],
    }]);
    fx.server.route(LIST_PATH, Resp::ok(doc.to_string()));
    assert!(
        matches!(
            check_rc(&fx, &rc(1), RC),
            Ok(CheckOutcome::NoUpdate(NoUpdate::NoPackage))
        ),
        "an installer on another host was accepted"
    );
}

#[test]
fn a_skipped_version_is_passed_over_on_the_list_and_a_manual_check_shows_it() {
    let fx = Fixture::new();
    fx.publish_list(
        &[("v0.1.0-rc.2", false), ("v0.1.0-rc.3", false)],
        &payload(100),
    );
    let skipped = check_on(&fx.cfg, &rc(1), TARGET, RC, Some(rc(3))).unwrap();
    match skipped {
        CheckOutcome::Available(o) => assert_eq!(o.version, rc(2)),
        other => panic!("{other:?}"),
    }
    assert_eq!(offered_on(&fx, &rc(1), RC).version, rc(3));
}

// ---------------------------------------------------------------------------
// The background pictures (the optional pack)
// ---------------------------------------------------------------------------

/// Publish picture `id` of `version` signed with `comment` (a wrong one for the refusal tests).
fn publish_background(fx: &Fixture, version: &Version, id: &str, data: &[u8], comment: &str) {
    let name = background_asset_name(version, id).unwrap();
    let tag = version.tag();
    fx.server
        .route(&Fixture::asset_path(&tag, &name), Resp::ok(data.to_vec()));
    fx.server.route(
        &Fixture::asset_path(&tag, &format!("{name}.minisig")),
        Resp::ok(fx.sign(data, comment)),
    );
}

fn get_background(
    fx: &Fixture,
    version: &Version,
    id: &str,
    cancel: &AtomicBool,
) -> Result<std::path::PathBuf, UpdateError> {
    let dest = fx.tmp.path().join("backgrounds").join(format!("{id}.jpg"));
    download_background(
        &fx.cfg,
        &version.to_string(),
        version,
        id,
        &dest,
        &Progress::new(),
        cancel,
    )
    .map(|()| dest)
}

#[test]
fn a_signed_background_picture_is_saved_under_its_final_name_only() {
    let fx = Fixture::new();
    let v = Version::new(0, 2, 1);
    let data = payload(200_000);
    let name = background_asset_name(&v, "aurora").unwrap();
    publish_background(
        &fx,
        &v,
        "aurora",
        &data,
        &format!("file:{name} version:{v}"),
    );
    let dest = get_background(&fx, &v, "aurora", &AtomicBool::new(false)).expect("download");
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    // Only the picture: no part file next to it.
    assert_eq!(count(dest.parent().unwrap()), 1);
}

#[test]
fn a_background_with_a_signature_for_another_picture_is_refused_and_leaves_nothing() {
    let fx = Fixture::new();
    let v = Version::new(0, 2, 1);
    let data = payload(50_000);
    let other = background_asset_name(&v, "lagoon").unwrap();
    publish_background(
        &fx,
        &v,
        "aurora",
        &data,
        &format!("file:{other} version:{v}"),
    );
    let r = get_background(&fx, &v, "aurora", &AtomicBool::new(false));
    assert!(matches!(r, Err(UpdateError::Refused(_))), "{r:?}");
    assert_eq!(count(&fx.tmp.path().join("backgrounds")), 0);
}

#[test]
fn a_background_changed_after_signing_is_refused_and_an_older_file_stays() {
    let fx = Fixture::new();
    let v = Version::new(0, 2, 1);
    let data = payload(50_000);
    let name = background_asset_name(&v, "ember").unwrap();
    publish_background(&fx, &v, "ember", &data, &format!("file:{name} version:{v}"));
    let dest = get_background(&fx, &v, "ember", &AtomicBool::new(false)).expect("first");
    let mut bad = data.clone();
    bad[10] ^= 1;
    fx.server
        .route(&Fixture::asset_path(&v.tag(), &name), Resp::ok(bad));
    let r = get_background(&fx, &v, "ember", &AtomicBool::new(false));
    assert!(matches!(r, Err(UpdateError::Refused(_))), "{r:?}");
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        data,
        "the good file was replaced"
    );
    assert_eq!(count(dest.parent().unwrap()), 1);
}

#[test]
fn a_background_over_the_size_cap_is_refused_before_its_body() {
    let fx = Fixture::new();
    let v = Version::new(0, 2, 1);
    let data = payload(nekoterm_core::update::MAX_BACKGROUND_BYTES as usize + 1);
    let name = background_asset_name(&v, "dawn").unwrap();
    publish_background(&fx, &v, "dawn", &data, &format!("file:{name} version:{v}"));
    let r = get_background(&fx, &v, "dawn", &AtomicBool::new(false));
    assert!(matches!(r, Err(UpdateError::TooLarge)), "{r:?}");
    assert_eq!(count(&fx.tmp.path().join("backgrounds")), 0);
}

#[test]
fn a_cancelled_background_download_leaves_nothing_and_an_unknown_id_is_refused() {
    let fx = Fixture::new();
    let v = Version::new(0, 2, 1);
    let r = get_background(&fx, &v, "aurora", &AtomicBool::new(true));
    assert!(matches!(r, Err(UpdateError::Cancelled)), "{r:?}");
    assert_eq!(count(&fx.tmp.path().join("backgrounds")), 0);
    let r = get_background(&fx, &v, "../etc", &AtomicBool::new(false));
    assert!(matches!(r, Err(UpdateError::Refused(_))), "{r:?}");
    assert!(fx.server.paths().is_empty(), "the server was asked");
}

#[test]
fn a_background_signed_for_another_version_is_refused_and_leaves_nothing() {
    let fx = Fixture::new();
    let v = Version::new(0, 2, 1);
    let data = payload(50_000);
    let name = background_asset_name(&v, "aurora").unwrap();
    // The right file name, a trusted key, a signature that is good for its bytes, but it says
    // another version (an older signed picture put under this release).
    publish_background(
        &fx,
        &v,
        "aurora",
        &data,
        &format!("file:{name} version:0.1.0"),
    );
    let r = get_background(&fx, &v, "aurora", &AtomicBool::new(false));
    assert!(matches!(r, Err(UpdateError::Refused(_))), "{r:?}");
    assert_eq!(count(&fx.tmp.path().join("backgrounds")), 0);
}

#[test]
fn a_background_over_the_cap_with_no_length_is_cut_and_leaves_nothing() {
    let fx = Fixture::new();
    let v = Version::new(0, 2, 1);
    let data = payload(nekoterm_core::update::MAX_BACKGROUND_BYTES as usize + 1);
    let name = background_asset_name(&v, "dawn").unwrap();
    publish_background(
        &fx,
        &v,
        "dawn",
        &[1u8; 10],
        &format!("file:{name} version:{v}"),
    );
    // The body has no announced length, so only the count of bytes received can stop it.
    let mut r = Resp::ok(data);
    r.declare_len = None;
    fx.server.route(&Fixture::asset_path(&v.tag(), &name), r);
    let r = get_background(&fx, &v, "dawn", &AtomicBool::new(false));
    assert!(
        matches!(r, Err(UpdateError::SizeMismatch(_) | UpdateError::TooLarge)),
        "{r:?}"
    );
    assert_eq!(count(&fx.tmp.path().join("backgrounds")), 0);
}

#[test]
fn a_background_shorter_than_its_length_is_refused_and_leaves_nothing() {
    let fx = Fixture::new();
    let v = Version::new(0, 2, 1);
    let data = payload(50_000);
    let name = background_asset_name(&v, "lagoon").unwrap();
    publish_background(
        &fx,
        &v,
        "lagoon",
        &data,
        &format!("file:{name} version:{v}"),
    );
    // Announces the whole picture, sends most of it and stops.
    let mut r = Resp::ok(data[..49_000].to_vec());
    r.declare_len = Some(50_000);
    fx.server.route(&Fixture::asset_path(&v.tag(), &name), r);
    let r = get_background(&fx, &v, "lagoon", &AtomicBool::new(false));
    assert!(
        matches!(
            r,
            Err(UpdateError::SizeMismatch(_) | UpdateError::Network(_))
        ),
        "{r:?}"
    );
    assert_eq!(count(&fx.tmp.path().join("backgrounds")), 0);
}

#[test]
fn a_background_whose_signature_is_not_there_gives_a_404_and_leaves_nothing() {
    let fx = Fixture::new();
    let v = Version::new(0, 2, 1);
    let name = background_asset_name(&v, "ember").unwrap();
    let tag = v.tag();
    fx.server
        .route(&Fixture::asset_path(&tag, &name), Resp::ok(payload(10_000)));
    fx.server.route(
        &Fixture::asset_path(&tag, &format!("{name}.minisig")),
        Resp::status(404),
    );
    let r = get_background(&fx, &v, "ember", &AtomicBool::new(false));
    assert!(matches!(r, Err(UpdateError::Status(404))), "{r:?}");
    assert_eq!(count(&fx.tmp.path().join("backgrounds")), 0);
    // The picture itself was not even asked for: the signature comes first.
    assert!(
        !fx.server.paths().iter().any(|p| p.ends_with(&name)),
        "the picture was fetched"
    );
}
