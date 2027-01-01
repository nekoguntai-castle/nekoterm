//! The command-line managers against fake programs that record what they were given.

use super::*;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Instant;
use tempfile::TempDir;

const SECRET: &str = " s3cret pass ";

struct Fake {
    dir: TempDir,
}

impl Fake {
    fn new() -> Self {
        Fake {
            dir: tempfile::tempdir().expect("temp dir"),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A program that records its arguments, environment and stdin, then runs `body` with
    /// `$d` set to the fake's folder.
    fn program(&self, name: &str, body: &str) -> &Self {
        let script = format!(
            "#!/bin/sh\nd='{}'\nprintf '%s\\n' \"$@\" > \"$d/argv\"\nenv > \"$d/env\"\n\
             cat > \"$d/stdin\"\n{body}\n",
            self.dir.path().display()
        );
        let path = self.path(name);
        // No child may be forked while the file is open for writing ("text file busy").
        let _guard = crate::platform::spawn_lock();
        std::fs::write(&path, script).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        self
    }

    /// Prints the file `out`, which holds `text`.
    fn prints(&self, name: &str, text: &str) -> &Self {
        std::fs::write(self.path("out"), text).expect("write out");
        self.program(name, "cat \"$d/out\"")
    }

    fn fails(&self, name: &str, stderr: &str) -> &Self {
        std::fs::write(self.path("err"), stderr).expect("write err");
        self.program(name, "cat \"$d/err\" >&2; exit 1")
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn argv(&self) -> Vec<String> {
        self.read("argv").lines().map(str::to_string).collect()
    }

    fn ran(&self) -> bool {
        self.path("argv").exists()
    }

    fn has_env(&self, name: &str) -> bool {
        self.read("env")
            .lines()
            .any(|l| l.split_once('=').is_some_and(|(k, _)| k == name))
    }

    fn runtime(&self) -> Runtime {
        Runtime {
            path: vec![self.dir.path().into(), "/usr/bin".into(), "/bin".into()],
            env: Vec::new(),
            child_env: Vec::new(),
            timeout: Some(Duration::from_secs(10)),
        }
    }
}

fn all_enabled() -> Config {
    let mut config = Config::default();
    config.onepassword.enabled = true;
    config.bitwarden.enabled = true;
    config.keepassxc.enabled = true;
    config.hashicorp.enabled = true;
    config.pass.enabled = true;
    config
}

fn secret(text: &str) -> Option<Zeroizing<String>> {
    Some(Zeroizing::new(text.to_string()))
}

fn op() -> Lookup {
    Lookup::OnePassword {
        vault: "My Vault".into(),
        item: "web 100%".into(),
        section: None,
        field: "password".into(),
    }
}

fn bw(item: &str, field: BitwardenField) -> Lookup {
    Lookup::Bitwarden {
        item: item.into(),
        field,
    }
}

fn kp() -> Lookup {
    Lookup::KeePassXc {
        entry: "ssh/web".into(),
        attribute: "Password".into(),
    }
}

fn pass(entry: &str, field: Option<&str>) -> Lookup {
    Lookup::Pass {
        entry: entry.into(),
        field: field.map(str::to_string),
    }
}

fn run(rt: &Runtime, lookup: &Lookup, config: &Config) -> Result<String, LookupError> {
    lookup_in(rt, lookup, config, &Cancel::new()).map(|v| v.to_string())
}

/// A KeePassXC configuration with a database file in the fake's folder.
fn keepass_config(fake: &Fake) -> Config {
    let mut config = all_enabled();
    std::fs::write(fake.path("db.kdbx"), "x").expect("db");
    config.keepassxc.database = Some(fake.path("db.kdbx"));
    config.keepassxc.password = secret("db-master");
    config
}

/// A configuration with a password store holding `entries`.
fn pass_config(fake: &Fake, entries: &[&str]) -> Config {
    let mut config = all_enabled();
    let store = fake.path("store");
    std::fs::create_dir_all(&store).expect("store");
    for entry in entries {
        let file = store.join(format!("{entry}.gpg"));
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dirs");
        std::fs::write(file, "x").expect("entry");
    }
    config.pass.store_dir = Some(store);
    config
}

#[test]
fn a_disabled_manager_does_nothing() {
    let fake = Fake::new();
    for program in ["op", "bw", "keepassxc-cli", "pass"] {
        fake.prints(program, "value");
    }
    let lookups = [
        op(),
        bw("x", BitwardenField::Password),
        kp(),
        pass("x", None),
        Lookup::HashiCorpVault {
            mount: "secret".into(),
            path: "x".into(),
            field: "y".into(),
        },
    ];
    let config = Config::default();
    for lookup in lookups {
        let disabled = Err(LookupError::Disabled(lookup.manager()));
        assert_eq!(run(&fake.runtime(), &lookup, &config), disabled);
        assert_eq!(
            super::lookup(&lookup, &config, &Cancel::new()).map(|v| v.to_string()),
            disabled
        );
    }
    for manager in Manager::ALL {
        assert_eq!(probe(manager, &config), Err(LookupError::Disabled(manager)));
    }
    assert!(!fake.ran());
}

#[test]
fn op_is_given_the_reference_after_a_separator_and_spaces_survive() {
    let fake = Fake::new();
    fake.prints("op", SECRET);
    let mut config = all_enabled();
    config.onepassword.account = Some("team".into());
    assert_eq!(run(&fake.runtime(), &op(), &config).as_deref(), Ok(SECRET));
    assert_eq!(
        fake.argv(),
        [
            "read",
            "--no-newline",
            "--account",
            "team",
            "--",
            "op://My Vault/web 100%/password"
        ]
    );
}

#[test]
fn a_child_gets_only_the_secret_variables_of_its_tool() {
    let all = [
        "BW_SESSION",
        "VAULT_TOKEN",
        "OP_SERVICE_ACCOUNT_TOKEN",
        "OP_SESSION_acme",
        crate::spec::AI_API_KEY_ENV,
    ];
    let runtime = |fake: &Fake| {
        let mut rt = fake.runtime();
        rt.child_env = all
            .iter()
            .chain(&["HARMLESS"])
            .map(|n| (n.into(), "v".into()))
            .collect();
        rt
    };
    let kept = |fake: &Fake| {
        assert!(fake.has_env("HARMLESS"));
        all.iter()
            .filter(|n| fake.has_env(n))
            .copied()
            .collect::<Vec<_>>()
    };

    let fake = Fake::new();
    fake.prints("op", "v");
    run(&runtime(&fake), &op(), &all_enabled()).expect("op");
    assert_eq!(kept(&fake), ["OP_SERVICE_ACCOUNT_TOKEN", "OP_SESSION_acme"]);

    let fake = Fake::new();
    let item = r#"{"id":"x","login":{"password":"v"}}"#;
    fake.prints("bw", item);
    let lookup = bw("x", BitwardenField::Password);
    let mut config = all_enabled();
    run(&runtime(&fake), &lookup, &config).expect("bw");
    assert!(kept(&fake).is_empty());
    config.bitwarden.allow_env_session = true;
    run(&runtime(&fake), &lookup, &config).expect("bw");
    assert_eq!(kept(&fake), ["BW_SESSION"]);
    config.bitwarden.session = secret("saved-session");
    run(&runtime(&fake), &lookup, &config).expect("bw");
    assert!(fake.read("env").contains("BW_SESSION=saved-session"));
    assert!(!fake.read("argv").contains("saved-session"));

    let fake = Fake::new();
    fake.prints("pass", "v");
    let config = pass_config(&fake, &["a"]);
    run(&runtime(&fake), &pass("a", None), &config).expect("pass");
    assert!(kept(&fake).is_empty());
}

#[test]
fn bw_uses_only_the_item_with_that_exact_id_or_name() {
    let fake = Fake::new();
    let item = format!(
        r#"{{"id":"abc","name":"web","notes":"n\n","login":{{"password":"{SECRET}"}},
           "fields":[{{"name":"pin","value":"12"}},{{"name":"d","value":"1"}},
           {{"name":"d","value":"2"}}]}}"#
    );
    fake.prints("bw", &item);
    let config = all_enabled();
    let rt = fake.runtime();
    let get = |item: &str, field| run(&rt, &bw(item, field), &config);
    assert_eq!(get("web", BitwardenField::Password).as_deref(), Ok(SECRET));
    assert_eq!(fake.argv(), ["--nointeraction", "get", "item", "--", "web"]);
    assert_eq!(get("abc", BitwardenField::Notes).as_deref(), Ok("n"));
    let custom = |n: &str| BitwardenField::Custom(n.into());
    assert_eq!(get("web", custom("pin")).as_deref(), Ok("12"));
    assert!(matches!(
        get("web", custom("d")),
        Err(LookupError::Ambiguous(_))
    ));
    assert!(matches!(
        get("web", custom("no")),
        Err(LookupError::NotFound(_))
    ));
    // The search found "web"; the reference names something else.
    assert!(matches!(
        get("we", BitwardenField::Password),
        Err(LookupError::NotFound(_))
    ));
}

#[test]
fn bw_errors_are_typed() {
    let fake = Fake::new();
    fake.fails("bw", "You are not logged in.");
    let lookup = bw("x", BitwardenField::Password);
    assert!(matches!(
        run(&fake.runtime(), &lookup, &all_enabled()),
        Err(LookupError::NotSignedIn(_))
    ));
}

#[test]
fn keepassxc_gets_the_database_password_on_stdin_only() {
    let fake = Fake::new();
    fake.prints("keepassxc-cli", &format!("{SECRET}\n"));
    let mut config = keepass_config(&fake);
    let db = fake.path("db.kdbx").display().to_string();
    assert_eq!(run(&fake.runtime(), &kp(), &config).as_deref(), Ok(SECRET));
    assert_eq!(
        fake.argv(),
        ["show", "-q", "-s", "-a", "Password", "--", &db, "ssh/web"]
    );
    assert_eq!(fake.read("stdin"), "db-master\n");
    assert!(!fake.read("env").contains("db-master"));

    // A key file alone.
    std::fs::write(fake.path("key"), "k").expect("key");
    let key = fake.path("key").display().to_string();
    config.keepassxc.password = None;
    config.keepassxc.key_file = Some(fake.path("key"));
    run(&fake.runtime(), &kp(), &config).expect("key file");
    assert_eq!(
        fake.argv(),
        [
            "show",
            "-q",
            "-s",
            "-a",
            "Password",
            "-k",
            &key,
            "--no-password",
            "--",
            &db,
            "ssh/web"
        ]
    );
    assert_eq!(fake.read("stdin"), "");
}

#[test]
fn a_password_that_is_a_word_of_the_message_does_not_change_the_error() {
    let fake = Fake::new();
    let mut config = keepass_config(&fake);
    config.keepassxc.password = secret("entry");
    fake.fails("keepassxc-cli", "Could not find entry with path ssh/web.");
    assert!(matches!(
        run(&fake.runtime(), &kp(), &config),
        Err(LookupError::NotFound(_))
    ));
}

#[test]
fn keepassxc_errors_are_typed() {
    let fake = Fake::new();
    let config = keepass_config(&fake);
    for (stderr, want) in [
        ("", "Locked"),
        ("Could not find entry with path ssh/web.", "NotFound"),
        ("ERROR: unknown attribute Password.", "NotFound"),
    ] {
        fake.fails("keepassxc-cli", stderr);
        let error = run(&fake.runtime(), &kp(), &config).expect_err("fails");
        assert!(format!("{error:?}").starts_with(want), "{error:?}");
    }
    let mut unset = config.clone();
    unset.keepassxc.database = Some(fake.path("missing.kdbx"));
    assert!(matches!(
        run(&fake.runtime(), &kp(), &unset),
        Err(LookupError::NotConfigured(_))
    ));
}

#[test]
fn pass_reads_a_file_entry_and_refuses_a_folder() {
    let fake = Fake::new();
    let config = pass_config(&fake, &["ssh/web"]);
    fake.prints(
        "pass",
        &format!("{SECRET}\r\nUser: me\nPIN:  12 \nd: 1\nD: 2\n"),
    );
    let rt = fake.runtime();
    let get = |entry: &str, field| run(&rt, &pass(entry, field), &config);
    // A folder: pass itself would print a listing and succeed.
    assert!(matches!(get("ssh", None), Err(LookupError::NotFound(_))));
    assert!(!fake.ran());
    assert_eq!(get("ssh/web", None).as_deref(), Ok(SECRET));
    assert_eq!(fake.argv(), ["show", "--", "ssh/web"]);
    assert!(fake.read("env").contains(&format!(
        "PASSWORD_STORE_DIR={}\n",
        fake.path("store").display()
    )));
    assert_eq!(get("ssh/web", Some("pin")).as_deref(), Ok(" 12 "));
    assert!(matches!(
        get("ssh/web", Some("d")),
        Err(LookupError::Ambiguous(_))
    ));
    assert!(matches!(
        get("ssh/web", Some("no")),
        Err(LookupError::NotFound(_))
    ));
}

#[test]
fn unusable_values_are_refused() {
    let fake = Fake::new();
    for (printed, ok) in [
        ("two\nlines", None),
        ("value\n\n", None),
        ("\n", None),
        ("", None),
        ("  \n", Some("  ")),
        ("a\r\n", Some("a")),
    ] {
        fake.prints("op", printed);
        let got = run(&fake.runtime(), &op(), &all_enabled());
        assert_eq!(got.ok().as_deref(), ok, "{printed:?}");
    }
}

#[test]
fn names_are_checked_again_before_anything_runs() {
    let fake = Fake::new();
    for program in ["op", "bw", "keepassxc-cli", "pass"] {
        fake.prints(program, "v");
    }
    let config = keepass_config(&fake);
    let bad = [
        pass("-x", None),
        pass("a/../b", None),
        pass("/a", None),
        pass("a\nb", None),
        pass("a", Some("-f")),
        bw("--raw", BitwardenField::Password),
        bw("x", BitwardenField::Custom("a\u{202e}".into())),
        Lookup::KeePassXc {
            entry: "a".into(),
            attribute: "-k".into(),
        },
        Lookup::OnePassword {
            vault: "v".into(),
            item: "i?attribute=otp".into(),
            section: None,
            field: "f".into(),
        },
        Lookup::HashiCorpVault {
            mount: "Sys".into(),
            path: "a".into(),
            field: "f".into(),
        },
        Lookup::HashiCorpVault {
            mount: "kv".into(),
            path: "a/..".into(),
            field: "f".into(),
        },
    ];
    for lookup in bad {
        let got = run(&fake.runtime(), &lookup, &config);
        assert!(matches!(got, Err(LookupError::Refused(_))), "{lookup:?}");
    }
    assert!(!fake.ran());
}

#[test]
fn errors_and_debug_hold_no_secret() {
    let fake = Fake::new();
    let mut config = all_enabled();
    config.bitwarden.session = secret("session-123");
    config.keepassxc.password = secret("master-456");
    config.hashicorp.token = secret("token-789");
    let debug = format!("{config:?}");
    for value in ["session-123", "master-456", "token-789"] {
        assert!(!debug.contains(value), "{debug}");
    }

    // A tool that echoes the session, an inherited token and what it printed, with escapes.
    fake.program(
        "bw",
        "echo printed-000\n\
         printf 'boom \\033[31msession-123 sess\\033[0mion-123 env-tok printed-000' >&2\nexit 2",
    );
    let mut rt = fake.runtime();
    rt.child_env = vec![("VAULT_TOKEN".into(), "env-tok".into())];
    let error = run(&rt, &bw("x", BitwardenField::Password), &config).expect_err("fails");
    let shown = format!("{error} {error:?}");
    for value in ["session-123", "env-tok", "printed-000", "\x1b"] {
        assert!(!shown.contains(value), "{shown}");
    }
    assert!(shown.contains("boom [REDACTED]"), "{shown}");

    fake.program("keepassxc-cli", "echo \"bad master-456\" >&2; exit 1");
    let mut config = keepass_config(&fake);
    config.keepassxc.password = secret("master-456");
    let error = run(&fake.runtime(), &kp(), &config).expect_err("fails");
    assert!(!error.to_string().contains("master-456"), "{error}");
}

#[test]
fn too_much_output_is_refused() {
    let fake = Fake::new();
    fake.program("op", "head -c 70000 /dev/zero; sleep 30");
    let start = Instant::now();
    assert_eq!(
        run(&fake.runtime(), &op(), &all_enabled()),
        Err(LookupError::TooLarge(Manager::OnePassword))
    );
    assert!(start.elapsed() < Duration::from_secs(5));
}

/// Whether the process exists and is not just waiting to be reaped.
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    let exists = unsafe { libc::kill(pid, 0) } == 0;
    let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        s.rsplit(')')
            .next()
            .is_some_and(|r| r.trim_start().starts_with('Z'))
    });
    exists && !zombie
}

fn assert_helper_gone(fake: &Fake) {
    let pid: i32 = fake.read("helper").trim().parse().expect("helper pid");
    let start = Instant::now();
    while alive(pid) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "helper {pid} stays"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

const WITH_HELPER: &str = "sleep 30 & echo $! > \"$d/helper\"";

#[test]
fn a_time_out_kills_the_program_and_its_helper() {
    let fake = Fake::new();
    // The second one exits while its helper still holds stdout open.
    for tail in ["sleep 30", "echo v"] {
        fake.program("op", &format!("{WITH_HELPER}\n{tail}"));
        let mut rt = fake.runtime();
        rt.timeout = Some(Duration::from_millis(700));
        let start = Instant::now();
        assert_eq!(
            run(&rt, &op(), &all_enabled()),
            Err(LookupError::TimedOut(Manager::OnePassword))
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_helper_gone(&fake);
    }
}

#[test]
fn cancel_kills_the_program_and_its_helper() {
    let fake = Fake::new();
    fake.program("op", &format!("{WITH_HELPER}\nsleep 30"));
    let cancel = Cancel::new();
    let start = Instant::now();
    std::thread::scope(|s| {
        s.spawn(|| {
            while !fake.read("helper").ends_with('\n') && start.elapsed().as_secs() < 5 {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel.cancel();
        });
        let got = lookup_in(&fake.runtime(), &op(), &all_enabled(), &cancel);
        assert_eq!(got.expect_err("cancelled"), LookupError::Cancelled);
    });
    assert!(start.elapsed() < Duration::from_secs(8));
    assert_helper_gone(&fake);
}

#[test]
fn a_missing_program_is_named_and_relative_folders_are_not_searched() {
    let fake = Fake::new();
    let mut rt = fake.runtime();
    rt.path = vec![fake.dir.path().into()];
    assert!(matches!(
        run(&rt, &op(), &all_enabled()),
        Err(LookupError::ToolNotFound(_))
    ));
    // Not executable: not a program.
    std::fs::write(fake.path("op"), "x").expect("write");
    assert!(matches!(
        run(&rt, &op(), &all_enabled()),
        Err(LookupError::ToolNotFound(_))
    ));
    let dirs = command::search_path(Some("relative:.::/abs".into()));
    assert!(dirs.iter().all(|d| d.is_absolute()), "{dirs:?}");
    assert_eq!(dirs.first().map(PathBuf::as_path), Some(Path::new("/abs")));
    assert!(dirs.contains(&PathBuf::from("/usr/local/bin")));
}

/// The line names what was not tried: a tool that is there proves no more.
#[test]
fn a_probe_says_what_it_found_and_what_it_did_not_try() {
    let fake = Fake::new();
    for (manager, program, want) in [
        (
            Manager::OnePassword,
            "op",
            "op found: 2.30.0. Signing in was not tried, and no entry was read.",
        ),
        (
            Manager::Bitwarden,
            "bw",
            "bw found: 2.30.0. The session key was not tried, and no entry was read.",
        ),
        (
            Manager::KeePassXc,
            "keepassxc-cli",
            "keepassxc-cli found: 2.30.0. The database file is there. The database was not opened.",
        ),
        (
            Manager::Pass,
            "pass",
            "pass found: 2.30.0. The store folder is there. No entry was decrypted.",
        ),
    ] {
        fake.prints(program, "2.30.0\n");
        let mut config = all_enabled();
        let db = fake.dir.path().join("db.kdbx");
        std::fs::write(&db, "x").unwrap();
        config.keepassxc.database = Some(db);
        config.keepassxc.key_file = None;
        config.pass.store_dir = Some(fake.dir.path().to_path_buf());
        let got = probe_in(&fake.runtime(), manager, &config, &Cancel::new());
        assert_eq!(got.as_deref(), Ok(want));
        assert_eq!(fake.argv(), ["--version"]);
    }
}

#[test]
fn managers_that_ask_the_user_something_get_a_minute() {
    let rt = Runtime {
        timeout: None,
        ..Fake::new().runtime()
    };
    for m in Manager::ALL {
        let want = match m {
            Manager::OnePassword | Manager::Pass => 60,
            _ => 15,
        };
        assert_eq!(rt.timeout_for(m), Duration::from_secs(want), "{m:?}");
    }
}
