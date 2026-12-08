//! Writes the files `scripts/e2e-update.sh` serves with `scripts/update_server.py`: a throwaway
//! key, a release document with hostile notes, and a good and a bad (one byte changed after
//! signing) installer. Not a test: it only runs when asked (`--ignored`) and needs
//! `NEKOTERM_UPDATE_FIXTURE_DIR` (output folder) and `NEKOTERM_UPDATE_FIXTURE_BASE`
//! (`http://127.0.0.1:<port>`, where the server will listen).
#![cfg(feature = "update-test-hooks")]

use std::path::PathBuf;

#[test]
#[ignore = "writes the fixture of scripts/e2e-update.sh"]
fn write_update_fixture() {
    let dir = PathBuf::from(
        std::env::var("NEKOTERM_UPDATE_FIXTURE_DIR").expect("set NEKOTERM_UPDATE_FIXTURE_DIR"),
    );
    let base =
        std::env::var("NEKOTERM_UPDATE_FIXTURE_BASE").expect("set NEKOTERM_UPDATE_FIXTURE_BASE");
    std::fs::create_dir_all(dir.join("good")).expect("dir");
    std::fs::create_dir_all(dir.join("bad")).expect("dir");
    let kp = minisign::KeyPair::generate_unencrypted_keypair().expect("keypair");
    let name = "NekoTerm-Setup-9.9.0-x64.exe";
    let data: Vec<u8> = (0..300_000usize)
        .map(|i| (i.wrapping_mul(31) ^ (i >> 7)) as u8)
        .collect();
    let sig = minisign::sign(
        Some(&kp.pk),
        &kp.sk,
        &data[..],
        Some(&format!("file:{name} version:9.9.0")),
        None,
    )
    .expect("sign")
    .into_string();
    let mut bad = data.clone();
    bad[150_000] ^= 1;
    for (d, bytes) in [("good", &data), ("bad", &bad)] {
        std::fs::write(dir.join(d).join(name), bytes).expect("write");
        std::fs::write(dir.join(d).join(format!("{name}.minisig")), &sig).expect("write");
    }
    std::fs::write(dir.join("pub.txt"), kp.pk.to_base64()).expect("write");
    let tag = "v9.9.0";
    let url = |n: &str| format!("{base}/nekoguntai-castle/nekoterm/releases/download/{tag}/{n}");
    let notes = "Fixes and changes.\n\u{1b}[31mred escape\u{1b}[0m\nreversed \u{202e}gnp.exe\u{200b} end\nlast line";
    let doc = serde_json::json!({
        "tag_name": tag, "draft": false, "prerelease": false,
        "name": "Release 9.9.0 \u{202e}test",
        "body": notes,
        "assets": [
            {"name": name, "size": data.len(), "browser_download_url": url(name)},
            {"name": format!("{name}.minisig"), "size": sig.len(), "browser_download_url": url(&format!("{name}.minisig"))},
        ],
    });
    std::fs::write(dir.join("api.json"), doc.to_string()).expect("write");
}
