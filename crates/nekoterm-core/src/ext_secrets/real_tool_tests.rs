//! Against the real tools, with a throwaway database, GPG home and store. Ignored by default:
//! `cargo test -p nekoterm-core --features ext-secrets --lib real_ -- --ignored`.

use super::*;
use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

const MASTER: &str = "throwaway master";
const VALUE: &str = " entry value ";

/// Run a setup command and require success.
fn setup(program: &str, args: &[&OsStr], env: &[(&str, &Path)], input: &str) {
    let mut command = crate::platform::child_command(program);
    command
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    let mut child = command.spawn().unwrap_or_else(|e| panic!("{program}: {e}"));
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(input.as_bytes()).expect("write");
    drop(stdin);
    assert!(child.wait().expect("wait").success(), "{program} failed");
}

fn args<'a>(list: &'a [&'a str]) -> Vec<&'a OsStr> {
    list.iter().map(OsStr::new).collect()
}

#[test]
#[ignore = "needs keepassxc-cli"]
fn real_keepassxc() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("test.kdbx");
    let db_text = db.to_str().expect("utf-8 path");
    let twice = format!("{MASTER}\n{MASTER}\n");
    setup(
        "keepassxc-cli",
        &args(&["db-create", "-q", "-p", db_text]),
        &[],
        &twice,
    );
    setup(
        "keepassxc-cli",
        &args(&["add", "-q", "-p", db_text, "web"]),
        &[],
        &format!("{MASTER}\n{VALUE}\n"),
    );
    let mut config = Config {
        keepassxc: KeePassXcConfig {
            enabled: true,
            database: Some(db),
            key_file: None,
            password: Some(Zeroizing::new(MASTER.into())),
        },
        ..Default::default()
    };
    let get = |config: &Config, entry: &str, attribute: &str| {
        let what = Lookup::KeePassXc {
            entry: entry.into(),
            attribute: attribute.into(),
        };
        lookup(&what, config, &Cancel::new()).map(|v| v.to_string())
    };
    assert_eq!(get(&config, "web", "Password").as_deref(), Ok(VALUE));
    assert!(matches!(
        get(&config, "none", "Password"),
        Err(LookupError::NotFound(_))
    ));
    assert!(matches!(
        get(&config, "web", "Nothing"),
        Err(LookupError::NotFound(_))
    ));
    probe(Manager::KeePassXc, &config).expect("probe");
    config.keepassxc.password = Some(Zeroizing::new("wrong".into()));
    assert!(matches!(
        get(&config, "web", "Password"),
        Err(LookupError::Locked(_))
    ));
}

#[test]
#[ignore = "needs pass and gpg"]
fn real_pass() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("gnupg");
    let store = dir.path().join("store");
    std::fs::create_dir(&home).expect("gnupg home");
    std::fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .expect("chmod");
    let env: [(&str, &Path); 2] = [("GNUPGHOME", &home), ("PASSWORD_STORE_DIR", &store)];
    let key = "test@nekoterm.invalid";
    setup(
        "gpg",
        &args(&[
            "--batch",
            "--passphrase",
            "",
            "--quick-generate-key",
            key,
            "default",
            "default",
            "never",
        ]),
        &env,
        "",
    );
    setup("pass", &args(&["init", key]), &env, "");
    setup(
        "pass",
        &args(&["insert", "-m", "dir/web"]),
        &env,
        &format!("{VALUE}\nuser: me\n"),
    );

    let mut rt = Runtime::system();
    rt.child_env = vec![("GNUPGHOME".into(), home.clone().into())];
    let config = Config {
        pass: PassConfig {
            enabled: true,
            store_dir: Some(store.clone()),
        },
        ..Default::default()
    };
    let get = |entry: &str, field: Option<&str>| {
        let what = Lookup::Pass {
            entry: entry.into(),
            field: field.map(str::to_string),
        };
        lookup_in(&rt, &what, &config, &Cancel::new()).map(|v| v.to_string())
    };
    assert_eq!(get("dir/web", None).as_deref(), Ok(VALUE));
    assert_eq!(get("dir/web", Some("User")).as_deref(), Ok("me"));
    assert!(matches!(get("dir", None), Err(LookupError::NotFound(_))));
    probe_in(&rt, Manager::Pass, &config, &Cancel::new()).expect("probe");

    // Stop the agent started for the throwaway home.
    setup("gpgconf", &args(&["--kill", "gpg-agent"]), &env, "");
}

/// Against a dev-mode server the person running it started, seeded as the code below says:
///
/// ```text
/// vault server -dev -dev-root-token-id=testroot
/// vault kv put secret/ssh/prod "password= entry value "
/// vault kv put secret/gone password=x; vault kv delete secret/gone
/// vault secrets enable -path=old -version=1 kv; vault kv put old/ssh/prod "password= entry value "
/// NEKOTERM_REAL_VAULT=http://127.0.0.1:8200 cargo test ... real_hashicorp_vault -- --ignored
/// ```
#[test]
#[ignore = "needs a HashiCorp Vault server in dev mode"]
fn real_hashicorp_vault() {
    let url = std::env::var("NEKOTERM_REAL_VAULT").expect("NEKOTERM_REAL_VAULT");
    let config = |kv, token: &str| Config {
        hashicorp: HashiCorpConfig {
            enabled: true,
            url: Some(url.clone()),
            kv,
            token: Some(Zeroizing::new(token.into())),
            ..Default::default()
        },
        ..Default::default()
    };
    let get = |config: &Config, mount: &str, path: &str, field: &str| {
        let asked = Lookup::HashiCorpVault {
            mount: mount.into(),
            path: path.into(),
            field: field.into(),
        };
        lookup(&asked, config, &Cancel::new()).map(|v| v.to_string())
    };
    let good = config(KvVersion::V2, "testroot");
    assert_eq!(
        get(&good, "secret", "ssh/prod", "password"),
        Ok(VALUE.into())
    );
    assert_eq!(
        get(
            &config(KvVersion::V1, "testroot"),
            "old",
            "ssh/prod",
            "password"
        ),
        Ok(VALUE.into())
    );
    for (path, field) in [
        ("ssh/none", "password"),
        ("gone", "password"),
        ("ssh/prod", "nope"),
    ] {
        let got = get(&good, "secret", path, field);
        assert!(matches!(got, Err(LookupError::NotFound(_))), "{got:?}");
    }
    let bad = config(KvVersion::V2, "not-a-token");
    let got = get(&bad, "secret", "ssh/prod", "password").expect_err("refused");
    assert!(!got.to_string().contains("not-a-token"), "{got}");
    assert!(
        matches!(got, LookupError::Refused(_) | LookupError::NotSignedIn(_)),
        "{got:?}"
    );
    assert!(probe(Manager::HashiCorpVault, &good).is_ok());
    assert!(probe(Manager::HashiCorpVault, &bad).is_err());
}
