//! Comprehensive tests for competitor bookmark & theme importers and `Store::import_parsed`.

use std::path::Path;

use nekoterm_store::crypto::KdfParams;
use nekoterm_store::exchange::{ImportOptions, MergeStrategy};
use nekoterm_store::importers::{
    common, detect_import_bytes, parse_competitor_bytes, parse_competitor_themes_bytes, yaml,
    CompetitorFormat, DetectedImport,
};
use nekoterm_store::model::{
    JumpHost, PortForward, Proxy, Risk, SerialFlow, SerialParity, Session, X11Mode,
};
use nekoterm_store::secrets::{SecretKey, SecretStore, SecretString};
use nekoterm_store::theme::{Appearance, Color};
use nekoterm_store::Store;

fn assert_no_secret_leak(haystack: &str, secrets: &[&str]) {
    for s in secrets {
        assert!(
            !haystack.contains(s),
            "secret {s:?} leaked into output: {haystack}"
        );
    }
}

#[test]
fn common_decode_text_handles_utf16_utf8_and_cp1252() {
    // UTF-16LE with BOM
    let src = "Hello café 日本";
    let mut le = vec![0xFF, 0xFE];
    for u in src.encode_utf16() {
        le.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(common::decode_text(&le), src);

    // UTF-16BE with BOM
    let mut be = vec![0xFE, 0xFF];
    for u in src.encode_utf16() {
        be.extend_from_slice(&u.to_be_bytes());
    }
    assert_eq!(common::decode_text(&be), src);

    // UTF-8 with BOM
    let mut u8bom = vec![0xEF, 0xBB, 0xBF];
    u8bom.extend_from_slice(src.as_bytes());
    assert_eq!(common::decode_text(&u8bom), src);

    // CP1252 fallback (0x80 = €, 0xE9 = é)
    assert_eq!(common::decode_text(&[0x80, b' ', 0xE9]), "€ é");
}

#[test]
fn common_strip_jsonc_handles_comments_trailing_commas_and_strings() {
    let raw = r#"{
        // single-line comment with "quotes"
        "url": "https://example.com//not-a-comment/*nope*/",
        "escaped": "a \" // still string", /* block
           multiline comment */
        "arr": [1, 2, /* trailing comment */ ],
        "obj": { "a": 1, },
    }"#;
    let cleaned = common::strip_jsonc(raw);
    let v: serde_json::Value = serde_json::from_str(&cleaned).expect("valid json after strip");
    assert_eq!(
        v["url"],
        serde_json::json!("https://example.com//not-a-comment/*nope*/")
    );
    assert_eq!(v["escaped"], serde_json::json!("a \" // still string"));
    assert_eq!(v["arr"], serde_json::json!([1, 2]));
    assert_eq!(v["obj"]["a"], serde_json::json!(1));
}

#[test]
fn common_deterministic_ids_and_sanitizer() {
    let mut mint = common::IdMint::new("putty");
    let id1 = mint.mint("bookmark", "prod");
    let id2 = mint.mint("bookmark", "prod");
    assert_ne!(id1, id2, "intra-file duplicates get distinct IDs");
    assert!(id1.starts_with("imp-putty-"));
    assert!(!id1.starts_with("builtin:"));
    assert!(nekoterm_store::util::valid_id(&id1));
    assert!(nekoterm_store::util::valid_id(&id2));

    // Second minter produces exact same sequence deterministically.
    let mut mint2 = common::IdMint::new("putty");
    assert_eq!(mint2.mint("bookmark", "prod"), id1);
    assert_eq!(mint2.mint("bookmark", "prod"), id2);

    // Bidi overrides, zero-width, BOM, C0 controls, DEL are stripped.
    let nasty = "\u{FEFF}prod\u{202E}evil\u{200B}\x1b[31m\x00\x7f\tbox\r\n";
    assert_eq!(common::sanitize_line(nasty, 128), "prodevil[31m box");
}

#[test]
fn yaml_parser_edge_cases_and_alias_rejection() {
    let doc = r#"---
# comment
version: 5
groups:
- id: g1
  name: 'Prod ''EU'''
profiles:
  - id: p1
    name: "Line1\nLine2"
    options:
      path: C:\Users\alice\.ssh\id_ed25519
      color: '#282a36' # inline comment
      flags: [true, false, null, 42]
      meta: { a: 1, b: "two" }
      notes: |
        hello
        world
...
"#;
    let v = yaml::parse_yaml(doc).expect("valid yaml");
    assert_eq!(v.get("version").and_then(yaml::YamlValue::as_i64), Some(5));
    let groups = v.get("groups").unwrap().as_seq().unwrap();
    assert_eq!(groups[0].get_str("name"), Some("Prod 'EU'"));
    let opts = v.get("profiles").unwrap().as_seq().unwrap()[0]
        .get("options")
        .unwrap();
    assert_eq!(
        opts.get_str("path"),
        Some(r"C:\Users\alice\.ssh\id_ed25519")
    );
    assert_eq!(opts.get_str("color"), Some("#282a36"));
    assert_eq!(opts.get("flags").unwrap().as_seq().unwrap().len(), 4);
    assert_eq!(opts.get("meta").unwrap().get_str("b"), Some("two"));
    assert_eq!(opts.get_str("notes"), Some("hello\nworld\n"));

    // Billion-laughs / anchor & alias bomb must be rejected outright.
    let bomb = "a: &a [\"lol\", \"lol\"]\nb: [*a, *a]\n";
    let err = yaml::parse_yaml(bomb).unwrap_err().to_string();
    assert!(err.contains("anchors and aliases"), "{err}");

    // Deep nesting beyond MAX_DEPTH is rejected.
    let mut deep = String::new();
    for i in 0..40 {
        deep.push_str(&"  ".repeat(i));
        deep.push_str("k:\n");
    }
    let err = yaml::parse_yaml(&deep).unwrap_err().to_string();
    assert!(err.contains("maximum depth"), "{err}");
}

#[test]
fn putty_reg_utf16le_maps_sessions_risks_proxies_themes_and_drops_secrets() {
    let secret_pw = "PuTTY_P@ss_Secret_999";
    let user_pw = "UserInfo_Secret_777";
    let reg = format!(
        "Windows Registry Editor Version 5.00\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Default%20Settings]\r\n\
        \"HostName\"=\"\"\r\n\
        \"Protocol\"=\"ssh\"\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Prod%20Web]\r\n\
        \"Protocol\"=\"ssh\"\r\n\
        \"HostName\"=\"deploy:{user_pw}@web.example.com\"\r\n\
        \"PortNumber\"=dword:000008ae\r\n\
        \"PublicKeyFile\"=\"C:\\\\keys\\\\id.ppk\"\r\n\
        \"PingInterval\"=dword:00000001\r\n\
        \"PingIntervalSecs\"=dword:0000001e\r\n\
        \"AgentFwd\"=dword:00000001\r\n\
        \"X11Forward\"=dword:00000001\r\n\
        \"PortForwardings\"=\"L0.0.0.0:8080=127.0.0.1:80,R9090=localhost:3000,D1080\"\r\n\
        \"RemoteCommand\"=\"tmux attach\"\r\n\
        \"Environment\"=\"FOO\\tbar,BAZ=qux\"\r\n\
        \"ProxyMethod\"=dword:00000005\r\n\
        \"ProxyTelnetCommand\"=\"nc -X connect %host %port\"\r\n\
        \"ProxyPassword\"=\"{secret_pw}\"\r\n\
        \"Colour0\"=\"248,248,242\"\r\n\
        \"Colour1\"=\"255,255,255\"\r\n\
        \"Colour2\"=\"40,42,54\"\r\n\
        \"Colour3\"=\"68,71,90\"\r\n\
        \"Colour4\"=\"40,42,54\"\r\n\
        \"Colour5\"=\"248,248,242\"\r\n\
        \"Colour6\"=\"33,34,44\"\r\n\
        \"Colour7\"=\"98,114,164\"\r\n\
        \"Colour8\"=\"255,85,85\"\r\n\
        \"Colour9\"=\"255,110,110\"\r\n\
        \"Colour10\"=\"80,250,123\"\r\n\
        \"Colour11\"=\"105,255,148\"\r\n\
        \"Colour12\"=\"241,250,140\"\r\n\
        \"Colour13\"=\"255,255,165\"\r\n\
        \"Colour14\"=\"189,147,249\"\r\n\
        \"Colour15\"=\"214,172,255\"\r\n\
        \"Colour16\"=\"255,121,198\"\r\n\
        \"Colour17\"=\"255,146,223\"\r\n\
        \"Colour18\"=\"139,233,253\"\r\n\
        \"Colour19\"=\"164,255,255\"\r\n\
        \"Colour20\"=\"248,248,242\"\r\n\
        \"Colour21\"=\"255,255,255\"\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Switch%20Telnet]\r\n\
        \"Protocol\"=\"telnet\"\r\n\
        \"HostName\"=\"10.0.0.1\"\r\n\
        \"PortNumber\"=dword:00000017\r\n\
        \"UserName\"=\"admin\"\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Console]\r\n\
        \"Protocol\"=\"serial\"\r\n\
        \"SerialLine\"=\"COM3\"\r\n\
        \"SerialSpeed\"=dword:0001c200\r\n\
        \"SerialDataBits\"=dword:00000008\r\n\
        \"SerialStopHalfbits\"=dword:00000002\r\n\
        \"SerialParity\"=dword:00000002\r\n\
        \"SerialFlowControl\"=dword:00000002\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\RawDrop]\r\n\
        \"Protocol\"=\"raw\"\r\n\
        \"HostName\"=\"raw.example\"\r\n"
    );

    let mut bytes = vec![0xFF, 0xFE];
    for u in reg.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }

    assert_eq!(
        detect_import_bytes(Path::new("sessions.reg"), &bytes),
        DetectedImport::Competitor(CompetitorFormat::PuttyReg)
    );

    let parsed = parse_competitor_bytes(CompetitorFormat::PuttyReg, &bytes).unwrap();
    assert_eq!(parsed.dropped_secrets, 2);
    assert!(parsed.doc.secrets.is_none());
    assert_eq!(parsed.doc.groups.len(), 1);
    assert_eq!(parsed.doc.groups[0].name, "PuTTY");
    assert_eq!(parsed.doc.bookmarks.len(), 3); // Default Settings & raw skipped
    assert_eq!(parsed.doc.themes.len(), 1);
    assert_eq!(parsed.doc.themes[0].appearance, Appearance::Dark);
    assert_eq!(parsed.doc.themes[0].background, Color::new(40, 42, 54));

    let dbg_str = format!("{parsed:?}");
    assert_no_secret_leak(&dbg_str, &[secret_pw, user_pw]);

    let ssh_bm = &parsed.doc.bookmarks[0];
    assert_eq!(ssh_bm.title, "Prod Web");
    assert_eq!(
        ssh_bm.overrides.get("theme_id").and_then(|v| v.as_str()),
        Some(parsed.doc.themes[0].id.as_str())
    );
    let risks = ssh_bm.risks();
    assert!(risks.contains(&Risk::ProxyCommand));
    assert!(risks.contains(&Risk::StartupInput));
    assert!(risks.contains(&Risk::Env));

    let Session::Ssh(ssh) = &ssh_bm.session else {
        panic!("expected ssh");
    };
    assert_eq!(ssh.host, "web.example.com");
    assert_eq!(ssh.username, "deploy");
    assert_eq!(ssh.port, 2222);
    assert_eq!(ssh.keepalive_interval_secs, Some(90));
    assert!(ssh.agent_forwarding);
    assert_eq!(ssh.x11, X11Mode::Restricted);
    assert_eq!(ssh.forwards.len(), 3);
    assert!(matches!(
        &ssh.forwards[0],
        PortForward::Local {
            bind_host: Some(h),
            bind_port: 8080,
            dest_host,
            dest_port: 80,
            ..
        } if h == "0.0.0.0" && dest_host == "127.0.0.1"
    ));
    assert!(matches!(&ssh.proxy, Some(Proxy::Command { command }) if command.contains("nc -X")));
    assert_eq!(ssh.env.get("FOO").map(String::as_str), Some("bar"));
    assert_eq!(ssh.env.get("BAZ").map(String::as_str), Some("qux"));

    // A .ppk key file is imported as it is (NekoTerm reads it), without a warning. Warnings include AgentFwd, non-loopback bind, unsupported raw protocol, and dropped secrets.
    let joined = parsed.warnings.join("\n");
    assert!(!joined.contains(".ppk"), "{joined}");
    assert!(
        ssh.key_path
            .as_deref()
            .is_some_and(|p| p.ends_with("id.ppk")),
        "{:?}",
        ssh.key_path
    );
    assert!(joined.contains("agent forwarding"), "{joined}");
    assert!(joined.contains("0.0.0.0"), "{joined}");
    assert!(joined.contains("raw: 1"), "{joined}");
    assert!(joined.contains("2 saved password"), "{joined}");

    let Session::Serial(ser) = &parsed.doc.bookmarks[2].session else {
        panic!("expected serial");
    };
    assert_eq!(ser.port, "COM3");
    assert_eq!(ser.baud, 115_200);
    assert_eq!(ser.parity, SerialParity::Even);
    assert_eq!(ser.flow, SerialFlow::RtsCts);
}

#[test]
fn a_mobaxterm_mosh_session_becomes_an_ssh_bookmark_that_uses_mosh() {
    let mxt = "[Bookmarks]\r\nSubRep=\r\nImgNum=42\r\nRoam=#151#11%roam.example%2222%ops%-1%0%uptime#\r\n";
    let parsed = parse_competitor_bytes(CompetitorFormat::MobaXterm, mxt.as_bytes()).unwrap();
    assert_eq!(parsed.doc.bookmarks.len(), 1, "{:?}", parsed.warnings);
    let Session::Ssh(ssh) = &parsed.doc.bookmarks[0].session else {
        panic!("expected ssh");
    };
    assert_eq!(
        (ssh.host.as_str(), ssh.port, ssh.username.as_str()),
        ("roam.example", 2222, "ops")
    );
    assert_eq!(ssh.transport, nekoterm_store::model::SshTransport::Mosh);
    // What a Mosh session cannot do is not copied from a layout we have not seen.
    assert_eq!(
        (ssh.x11, ssh.startup_input.as_deref()),
        (X11Mode::Off, None)
    );
}

#[test]
fn mobaxterm_parses_hierarchy_protocols_and_drops_passwords() {
    let secret = "MobaSecret!42";
    let mxt = format!(
        "[Bookmarks]\r\n\
        SubRep=\r\n\
        ImgNum=42\r\n\
        RootSSH=#109#0%ops:{secret}@root.example%22%ops%%-1%0%uptime%bastion.example%2222%jumpuser%%%%C:\\keys\\id_ed25519%L:8080:127.0.0.1:80#\r\n\
        \r\n\
        [Bookmarks_1]\r\n\
        SubRep=Prod\\EU\\Web\r\n\
        ImgNum=41\r\n\
        AppTelnet=#98#1%sw.lan%23%admin#\r\n\
        WinBox=#91#4%rdp.lan%3389%CORP\\alice#\r\n\
        MacVnc=#127#5%vnc.lan%5901#\r\n\
        Uart=#131#8%COM4%115200%8%1%Even%RTS/CTS#\r\n\
        WebUi=#140#10%https://console.lan#\r\n\
        \r\n\
        [Passwords]\r\n\
        root.example=enc_blob_{secret}\r\n"
    );

    assert_eq!(
        detect_import_bytes(Path::new("all.mxtsessions"), mxt.as_bytes()),
        DetectedImport::Competitor(CompetitorFormat::MobaXterm)
    );
    let parsed = parse_competitor_bytes(CompetitorFormat::MobaXterm, mxt.as_bytes()).unwrap();
    assert_eq!(parsed.dropped_secrets, 2);
    assert_no_secret_leak(&format!("{parsed:?}"), &[secret]);

    // 3 parent-first groups: Prod -> EU -> Web
    assert_eq!(parsed.doc.groups.len(), 3);
    assert_eq!(parsed.doc.groups[0].name, "Prod");
    assert_eq!(parsed.doc.groups[0].parent_id, None);
    assert_eq!(parsed.doc.groups[1].name, "EU");
    assert_eq!(
        parsed.doc.groups[1].parent_id.as_deref(),
        Some(parsed.doc.groups[0].id.as_str())
    );
    assert_eq!(parsed.doc.groups[2].name, "Web");
    assert_eq!(
        parsed.doc.groups[2].parent_id.as_deref(),
        Some(parsed.doc.groups[1].id.as_str())
    );

    assert_eq!(parsed.doc.bookmarks.len(), 5);
    let Session::Ssh(ssh) = &parsed.doc.bookmarks[0].session else {
        panic!("expected ssh");
    };
    assert_eq!(ssh.host, "root.example");
    assert_eq!(ssh.x11, X11Mode::Restricted);
    assert_eq!(ssh.startup_input.as_deref(), Some("uptime"));
    assert_eq!(ssh.key_path.as_deref(), Some(r"C:\keys\id_ed25519"));
    assert_eq!(ssh.jump_chain.len(), 1);
    assert!(matches!(
        &ssh.jump_chain[0],
        JumpHost::Inline(h) if h.host == "bastion.example" && h.port == 2222 && h.username == "jumpuser"
    ));
    assert_eq!(ssh.forwards.len(), 1);

    let Session::Rdp(rdp) = &parsed.doc.bookmarks[2].session else {
        panic!("expected rdp");
    };
    assert_eq!(rdp.domain.as_deref(), Some("CORP"));
    assert_eq!(rdp.username, "alice");

    let Session::Vnc(vnc) = &parsed.doc.bookmarks[3].session else {
        panic!("expected vnc");
    };
    assert_eq!(vnc.port, 5901);

    assert!(parsed.warnings.iter().any(|w| w.contains("Browser: 1")));
}

#[test]
fn tabby_yaml_maps_profiles_jump_host_themes_and_drops_secrets_and_scripts() {
    let pw = "TabbySecretPw_123";
    let script_secret = "ScriptEmbeddedPw_456";
    let yaml_text = format!(
        r#"version: 7
groups:
  - id: grp-prod
    name: Production
profiles:
  - id: prof-bastion
    type: ssh
    name: Bastion
    group: grp-prod
    options:
      host: bastion.example.com
      port: 22
      user: jump
      password: {pw}
  - id: prof-app
    type: ssh
    name: App Server
    group: grp-prod
    options:
      host: 10.0.1.5
      port: 2222
      user: deploy
      jumpHost: prof-bastion
      x11: true
      keepaliveInterval: 30000
      privateKeys:
        - /home/user/.ssh/id_ed25519
      scripts:
        - expect: "Password:"
          send: "{script_secret}\n"
  - id: prof-local
    type: local
    name: Custom Shell
    options:
      command: /bin/zsh
      args: ["-l"]
      cwd: /tmp
terminal:
  customColorSchemes:
    - name: Tabby Dracula
      foreground: '#f8f8f2'
      background: '#282a36'
      cursor: '#f8f8f2'
      selection: '#44475a'
      colors:
        - '#21222c'
        - '#ff5555'
        - '#50fa7b'
        - '#f1fa8c'
        - '#bd93f9'
        - '#ff79c6'
        - '#8be9fd'
        - '#f8f8f2'
        - '#6272a4'
        - '#ff6e6e'
        - '#69ff94'
        - '#ffffa5'
        - '#d6acff'
        - '#ff92df'
        - '#a4ffff'
        - '#ffffff'
"#
    );

    assert_eq!(
        detect_import_bytes(Path::new("config.yaml"), yaml_text.as_bytes()),
        DetectedImport::Competitor(CompetitorFormat::Tabby)
    );
    let parsed = parse_competitor_bytes(CompetitorFormat::Tabby, yaml_text.as_bytes()).unwrap();
    // The password only: the login script is counted apart, not as a saved password.
    assert_eq!(parsed.dropped_secrets, 1);
    assert!(
        parsed
            .warnings
            .iter()
            .any(|w| w.starts_with("1 Tabby login script(s)")),
        "{:?}",
        parsed.warnings
    );
    assert!(
        parsed
            .warnings
            .iter()
            .any(|w| w.starts_with("1 saved password(s)")),
        "{:?}",
        parsed.warnings
    );
    assert_no_secret_leak(&format!("{parsed:?}"), &[pw, script_secret]);

    assert_eq!(parsed.doc.groups.len(), 1);
    assert_eq!(parsed.doc.bookmarks.len(), 3);
    assert_eq!(parsed.doc.themes.len(), 1);
    assert_eq!(parsed.doc.themes[0].name, "Tabby Dracula");

    let bastion_id = parsed.doc.bookmarks[0].id.clone();
    let Session::Ssh(app) = &parsed.doc.bookmarks[1].session else {
        panic!("expected ssh");
    };
    assert_eq!(app.x11, X11Mode::Restricted);
    assert_eq!(app.keepalive_interval_secs, Some(30));
    assert_eq!(
        app.jump_chain,
        vec![JumpHost::Bookmark {
            bookmark_id: bastion_id
        }]
    );
    assert!(parsed.doc.bookmarks[2].risks().contains(&Risk::LocalShell));
}

#[test]
fn electerm_breaks_group_cycles_drops_pem_and_passwords_and_imports_themes() {
    let pw = "ElectermSecretPw_888";
    let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nTOPSECRETKEYMATERIAL\n-----END OPENSSH PRIVATE KEY-----";
    let proxy_pw = "ProxySecret_321";
    let json_text = serde_json::json!({
        "bookmarkGroups": [
            { "id": "default", "title": "default", "bookmarkIds": ["b-top"], "bookmarkGroupIds": ["g-a"] },
            { "id": "g-a", "title": "Alpha", "bookmarkGroupIds": ["g-b"], "bookmarkIds": ["b-1"] },
            { "id": "g-b", "title": "Beta", "bookmarkGroupIds": ["g-a"] }
        ],
        "bookmarks": [
            {
                "id": "b-1",
                "title": "Prod\u{202E}SSH",
                "host": "prod.example.com",
                "port": 22,
                "username": "ops",
                "password": pw,
                "passphrase": "pass",
                "privateKey": pem,
                "x11": true,
                "proxy": {
                    "proxyIp": "127.0.0.1",
                    "proxyPort": 1080,
                    "proxyType": "socks5",
                    "proxyPassword": proxy_pw
                }
            },
            {
                "id": "b-top",
                "type": "rdp",
                "title": "WinHost",
                "host": "win.lan",
                "username": "admin",
                "domain": "LAB"
            }
        ],
        "terminalThemes": [
            {
                "id": "th1",
                "name": "Electerm Ocean",
                "themeConfig": {
                    "foreground": "#d8dee9",
                    "background": "#2e3440",
                    "cursor": "#eceff4",
                    "selectionBackground": "#434c5e",
                    "black": "#3b4252",
                    "red": "#bf616a",
                    "green": "#a3be8c",
                    "yellow": "#ebcb8b",
                    "blue": "#81a1c1",
                    "magenta": "#b48ead",
                    "cyan": "#88c0d0",
                    "white": "#e5e9f0",
                    "brightBlack": "#4c566a",
                    "brightRed": "#bf616a",
                    "brightGreen": "#a3be8c",
                    "brightYellow": "#ebcb8b",
                    "brightBlue": "#81a1c1",
                    "brightMagenta": "#b48ead",
                    "brightCyan": "#8fbcbb",
                    "brightWhite": "#eceff4"
                }
            }
        ]
    })
    .to_string();

    assert_eq!(
        detect_import_bytes(Path::new("electerm.json"), json_text.as_bytes()),
        DetectedImport::Competitor(CompetitorFormat::Electerm)
    );
    let parsed = parse_competitor_bytes(CompetitorFormat::Electerm, json_text.as_bytes()).unwrap();
    assert_eq!(parsed.dropped_secrets, 4);
    assert_no_secret_leak(
        &format!("{parsed:?}"),
        &[pw, "TOPSECRETKEYMATERIAL", proxy_pw],
    );
    assert!(parsed.warnings.iter().any(|w| w.contains("cycle")));

    // Title had bidi RLO stripped.
    assert_eq!(parsed.doc.bookmarks[0].title, "ProdSSH");
    let Session::Ssh(ssh) = &parsed.doc.bookmarks[0].session else {
        panic!("expected ssh");
    };
    assert_eq!(ssh.x11, X11Mode::Restricted);
    assert!(
        ssh.key_path.is_none(),
        "inline PEM must never become key_path"
    );
    assert!(matches!(
        &ssh.proxy,
        Some(Proxy::Socks5 { host, port: 1080, .. }) if host == "127.0.0.1"
    ));

    // Must apply cleanly into SQLite Store without a parent-cycle error!
    let store = Store::open_in_memory().unwrap();
    let dry = store
        .import_parsed(
            &parsed,
            &ImportOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
    let real = store
        .import_parsed(
            &parsed,
            &ImportOptions {
                dry_run: false,
                expect: Some(&dry),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(real.same_effect(&dry));
    assert_eq!(store.list_groups().unwrap().len(), 2);
    assert_eq!(store.list_bookmarks().unwrap().len(), 2);
    assert_eq!(store.list_user_themes().unwrap().len(), 1);
}

#[test]
fn windows_terminal_jsonc_maps_purple_defaults_hidden_azure_and_local_shell_risk() {
    let wt_jsonc = r##"{
        // Windows Terminal settings with comments and trailing commas
        "$schema": "https://aka.ms/terminal-profiles-schema",
        "profiles": {
            "defaults": {
                "startingDirectory": "C:\\Users\\dev",
                "colorScheme": "Campfire",
            },
            "list": [
                {
                    "guid": "{11111111-1111-1111-1111-111111111111}",
                    "name": "PowerShell 7",
                    "commandline": "\"C:\\Program Files\\PowerShell\\7\\pwsh.exe\" -NoLogo",
                },
                {
                    "guid": "{22222222-2222-2222-2222-222222222222}",
                    "name": "Hidden Profile",
                    "commandline": "cmd.exe",
                    "hidden": true
                },
                {
                    "guid": "{33333333-3333-3333-3333-333333333333}",
                    "name": "Azure Cloud Shell",
                    "source": "Windows.Terminal.Azure",
                    "commandline": "az.exe"
                },
            ],
        },
        "schemes": [
            {
                "name": "Campfire",
                "foreground": "#eeeeee",
                "background": "#111111",
                "cursorColor": "#ffffff",
                "selectionBackground": "#333333",
                "black": "#000000",
                "red": "#cc0000",
                "green": "#00cc00",
                "yellow": "#cccc00",
                "blue": "#0000cc",
                "purple": "#aa00aa",
                "cyan": "#00cccc",
                "white": "#cccccc",
                "brightBlack": "#555555",
                "brightRed": "#ff5555",
                "brightGreen": "#55ff55",
                "brightYellow": "#ffff55",
                "brightBlue": "#5555ff",
                "brightPurple": "#ff55ff",
                "brightCyan": "#55ffff",
                "brightWhite": "#ffffff",
            },
        ],
    }"##;

    assert_eq!(
        detect_import_bytes(Path::new("settings.json"), wt_jsonc.as_bytes()),
        DetectedImport::Competitor(CompetitorFormat::WindowsTerminal)
    );
    let parsed =
        parse_competitor_bytes(CompetitorFormat::WindowsTerminal, wt_jsonc.as_bytes()).unwrap();
    assert_eq!(parsed.doc.themes.len(), 1);
    assert_eq!(parsed.doc.themes[0].ansi[5], Color::hex(0xaa00aa));
    assert_eq!(parsed.doc.themes[0].ansi[13], Color::hex(0xff55ff));

    assert_eq!(parsed.doc.bookmarks.len(), 1);
    let bm = &parsed.doc.bookmarks[0];
    assert_eq!(bm.title, "PowerShell 7");
    assert!(
        bm.risks().contains(&Risk::LocalShell),
        "Windows Terminal commandline must trigger Risk::LocalShell"
    );
    assert_eq!(
        bm.overrides.get("theme_id").and_then(|v| v.as_str()),
        Some(parsed.doc.themes[0].id.as_str())
    );
    let Session::Local(loc) = &bm.session else {
        panic!("expected local");
    };
    assert_eq!(
        loc.shell.as_deref(),
        Some(r"C:\Program Files\PowerShell\7\pwsh.exe")
    );
    assert_eq!(loc.args, vec!["-NoLogo"]);
    assert_eq!(loc.start_directory.as_deref(), Some(r"C:\Users\dev"));
}

#[test]
fn repeat_import_strategies_and_overwrite_secret_unbinding() {
    let reg_v1 = "Windows Registry Editor Version 5.00\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\App]\r\n\
        \"Protocol\"=\"ssh\"\r\n\
        \"HostName\"=\"old.example.com\"\r\n\
        \"UserName\"=\"alice\"\r\n\
        \"PortNumber\"=dword:00000016\r\n";

    let reg_v2_moved = "Windows Registry Editor Version 5.00\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\App]\r\n\
        \"Protocol\"=\"ssh\"\r\n\
        \"HostName\"=\"new.example.com\"\r\n\
        \"UserName\"=\"alice\"\r\n\
        \"PortNumber\"=dword:00000016\r\n";

    let p1 = parse_competitor_bytes(CompetitorFormat::PuttyReg, reg_v1.as_bytes()).unwrap();
    let p2 = parse_competitor_bytes(CompetitorFormat::PuttyReg, reg_v2_moved.as_bytes()).unwrap();
    assert_eq!(p1.doc.bookmarks[0].id, p2.doc.bookmarks[0].id);

    let store = Store::open_in_memory().unwrap();
    let vault = store.vault().with_params(KdfParams {
        m_kib: 1024,
        t: 1,
        p: 1,
    });
    vault.init("test-master-password").unwrap();

    // First import creates bookmark.
    let r1 = store.import_parsed(&p1, &ImportOptions::default()).unwrap();
    assert_eq!(r1.bookmarks.created, 1);
    let bm = store.list_bookmarks().unwrap().remove(0);

    // Save a bound password for old.example.com in NekoTerm.
    let key = SecretKey::new(&bm.id, "password");
    store
        .save_secret(&vault, &key, &SecretString::new("old-host-secret"), None)
        .unwrap();
    assert!(vault.get(&key).unwrap().is_some());

    // Repeat import with Skip leaves it untouched.
    let r_skip = store
        .import_parsed(
            &p2,
            &ImportOptions {
                strategy: MergeStrategy::Skip,
                secrets: Some(&vault),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(r_skip.bookmarks.skipped, 1);
    assert!(vault.get(&key).unwrap().is_some());

    // Repeat import with Duplicate creates a copy without disturbing the original.
    let r_dup = store
        .import_parsed(
            &p2,
            &ImportOptions {
                strategy: MergeStrategy::Duplicate,
                secrets: Some(&vault),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(r_dup.bookmarks.duplicated, 1);
    assert_eq!(store.list_bookmarks().unwrap().len(), 2);

    // Overwrite moves destination from old.example.com -> new.example.com and unbinds/drops the secret!
    let dry_ow = store
        .import_parsed(
            &p2,
            &ImportOptions {
                strategy: MergeStrategy::Overwrite,
                dry_run: true,
                secrets: Some(&vault),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(dry_ow.host_changes.len(), 1);
    assert_eq!(dry_ow.secrets_dropped, vec![key.clone()]);
    assert!(dry_ow.needs_confirmation());

    let real_ow = store
        .import_parsed(
            &p2,
            &ImportOptions {
                strategy: MergeStrategy::Overwrite,
                dry_run: false,
                secrets: Some(&vault),
                expect: Some(&dry_ow),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(real_ow.same_effect(&dry_ow));
    assert!(
        vault.get(&key).unwrap().is_none(),
        "Overwrite changing destination must remove old saved secret"
    );
}

#[test]
fn parse_competitor_themes_bytes_supports_wt_tabby_and_electerm_single_theme() {
    let single_electerm = r##"{
        "name": "Solar Mono",
        "themeConfig": {
            "foreground": "#eee",
            "background": "#111",
            "black": "#000000", "red": "#aa0000", "green": "#00aa00", "yellow": "#aa5500",
            "blue": "#0000aa", "magenta": "#aa00aa", "cyan": "#00aaaa", "white": "#aaaaaa",
            "brightBlack": "#555555", "brightRed": "#ff5555", "brightGreen": "#55ff55",
            "brightYellow": "#ffff55", "brightBlue": "#5555ff", "brightMagenta": "#ff55ff",
            "brightCyan": "#55ffff", "brightWhite": "#ffffff"
        }
    }"##;
    let themes =
        parse_competitor_themes_bytes(Path::new("solar.json"), single_electerm.as_bytes()).unwrap();
    assert_eq!(themes.len(), 1);
    assert_eq!(themes[0].name, "Solar Mono");

    let single_wt = r##"{
        // single scheme
        "name": "WT Solo",
        "foreground": "#ffffff",
        "background": "#0c0c0c",
        "black": "#0c0c0c", "red": "#c50f1f", "green": "#13a10e", "yellow": "#c19c00",
        "blue": "#0037da", "purple": "#881798", "cyan": "#3a96dd", "white": "#cccccc",
        "brightBlack": "#767676", "brightRed": "#e74856", "brightGreen": "#16c60c",
        "brightYellow": "#f9f1a5", "brightBlue": "#3b78ff", "brightPurple": "#b4009e",
        "brightCyan": "#61d6d6", "brightWhite": "#f2f2f2",
    }"##;
    let wt_themes =
        parse_competitor_themes_bytes(Path::new("scheme.json"), single_wt.as_bytes()).unwrap();
    assert_eq!(wt_themes.len(), 1);
    assert_eq!(wt_themes[0].name, "WT Solo");
    assert_eq!(wt_themes[0].ansi[5], Color::hex(0x881798));
    assert_eq!(wt_themes[0].ansi[13], Color::hex(0xb4009e));
}

#[test]
fn intra_file_duplicate_natural_keys_are_both_imported() {
    let mxt = "[Bookmarks]\r\n\
        SubRep=\r\n\
        Same=#109#0%dup.example%22%u1#\r\n\
        Same=#109#0%dup.example%22%u2#\r\n";
    let parsed = parse_competitor_bytes(CompetitorFormat::MobaXterm, mxt.as_bytes()).unwrap();
    assert_eq!(parsed.doc.bookmarks.len(), 2);
    assert_ne!(parsed.doc.bookmarks[0].id, parsed.doc.bookmarks[1].id);
    let store = Store::open_in_memory().unwrap();
    let r = store
        .import_parsed(&parsed, &ImportOptions::default())
        .unwrap();
    assert_eq!(r.bookmarks.created, 2);
    assert_eq!(r.bookmarks.skipped, 0);
}

#[test]
fn password_smuggling_with_slash_spaces_and_proxy_hosts_is_stripped() {
    // Passwords with `/` or spaces must be stripped and counted; benign spaces must not trigger dropped.
    let (h, u, d) = common::sanitize_host_and_user("alice:p/w@host.example");
    assert_eq!(
        (h.as_str(), u.as_deref(), d),
        ("host.example", Some("alice"), true)
    );

    let (h, u, d) = common::sanitize_host_and_user("alice:my secret@host.example");
    assert_eq!(
        (h.as_str(), u.as_deref(), d),
        ("host.example", Some("alice"), true)
    );

    let (h, u, d) = common::sanitize_host_and_user("ssh://alice:p/w@host.example");
    assert_eq!(
        (h.as_str(), u.as_deref(), d),
        ("host.example", Some("alice"), true)
    );

    let (h, u, d) = common::sanitize_host_and_user("  host.example  ");
    assert_eq!((h.as_str(), u.as_deref(), d), ("host.example", None, false));

    // Electerm string proxy URL and object proxyIp with slash/space passwords.
    let el = serde_json::json!({
        "bookmarks": [
            {
                "id": "p1",
                "title": "StrProxy",
                "host": "target.example",
                "proxy": "socks5://puser:s/lash pw@127.0.0.1:1080"
            },
            {
                "id": "p2",
                "title": "ObjProxy",
                "host": "target2.example",
                "proxy": { "proxyIp": "ouser:obj/secret@127.0.0.1", "proxyPort": 8080, "proxyType": "http" }
            }
        ],
        "bookmarkGroups": []
    })
    .to_string();
    let el_parsed = parse_competitor_bytes(CompetitorFormat::Electerm, el.as_bytes()).unwrap();
    assert_eq!(el_parsed.dropped_secrets, 2);
    assert_no_secret_leak(&format!("{el_parsed:?}"), &["s/lash pw", "obj/secret"]);
    let Session::Ssh(s1) = &el_parsed.doc.bookmarks[0].session else {
        panic!("expected ssh");
    };
    assert_eq!(
        s1.proxy,
        Some(Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: 1080,
            username: Some("puser".into()),
        })
    );
    let Session::Ssh(s2) = &el_parsed.doc.bookmarks[1].session else {
        panic!("expected ssh");
    };
    assert_eq!(
        s2.proxy,
        Some(Proxy::Http {
            host: "127.0.0.1".into(),
            port: 8080,
            username: Some("ouser".into()),
        })
    );

    // PuTTY ProxyHost and Tabby socksProxyHost/httpProxyHost strip user:pass@.
    let reg = "Windows Registry Editor Version 5.00\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Prox]\r\n\
        \"HostName\"=\"srv.example\"\r\n\
        \"ProxyMethod\"=dword:00000002\r\n\
        \"ProxyHost\"=\"pu:putty/pw@proxy.lan\"\r\n\
        \"ProxyPort\"=dword:00000438\r\n";
    let p_putty = parse_competitor_bytes(CompetitorFormat::PuttyReg, reg.as_bytes()).unwrap();
    assert_eq!(p_putty.dropped_secrets, 1);
    assert_no_secret_leak(&format!("{p_putty:?}"), &["putty/pw"]);
    let Session::Ssh(ps) = &p_putty.doc.bookmarks[0].session else {
        panic!("expected ssh");
    };
    assert_eq!(
        ps.proxy,
        Some(Proxy::Socks5 {
            host: "proxy.lan".into(),
            port: 1080,
            username: Some("pu".into()),
        })
    );

    let tabby = "profiles:\n  - id: t1\n    type: ssh\n    name: T\n    options:\n      host: srv.example\n      socksProxyHost: 'tu:tabby/pw@proxy.lan'\n      socksProxyPort: 1080\n";
    let p_tabby = parse_competitor_bytes(CompetitorFormat::Tabby, tabby.as_bytes()).unwrap();
    assert_eq!(p_tabby.dropped_secrets, 1);
    assert_no_secret_leak(&format!("{p_tabby:?}"), &["tabby/pw"]);
    let Session::Ssh(ts) = &p_tabby.doc.bookmarks[0].session else {
        panic!("expected ssh");
    };
    assert_eq!(
        ts.proxy,
        Some(Proxy::Socks5 {
            host: "proxy.lan".into(),
            port: 1080,
            username: Some("tu".into()),
        })
    );
}

#[test]
fn standalone_putty_default_settings_theme_reg_imports() {
    // Hostless Default Settings colour-scheme .reg (standard PuTTY theme distribution format).
    let reg = "Windows Registry Editor Version 5.00\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\Default%20Settings]\r\n\
        \"Colour0\"=\"248,248,242\"\r\n\
        \"Colour1\"=\"255,255,255\"\r\n\
        \"Colour2\"=\"40,42,54\"\r\n\
        \"Colour3\"=\"68,71,90\"\r\n\
        \"Colour4\"=\"40,42,54\"\r\n\
        \"Colour5\"=\"248,248,242\"\r\n\
        \"Colour6\"=\"33,34,44\"\r\n\
        \"Colour7\"=\"98,114,164\"\r\n\
        \"Colour8\"=\"255,85,85\"\r\n\
        \"Colour9\"=\"255,110,110\"\r\n\
        \"Colour10\"=\"80,250,123\"\r\n\
        \"Colour11\"=\"105,255,148\"\r\n\
        \"Colour12\"=\"241,250,140\"\r\n\
        \"Colour13\"=\"255,255,165\"\r\n\
        \"Colour14\"=\"189,147,249\"\r\n\
        \"Colour15\"=\"214,172,255\"\r\n\
        \"Colour16\"=\"255,121,198\"\r\n\
        \"Colour17\"=\"255,146,223\"\r\n\
        \"Colour18\"=\"139,233,253\"\r\n\
        \"Colour19\"=\"164,255,255\"\r\n\
        \"Colour20\"=\"248,248,242\"\r\n\
        \"Colour21\"=\"255,255,255\"\r\n";
    let mut utf16 = vec![0xFF, 0xFE];
    for u in reg.encode_utf16() {
        utf16.extend_from_slice(&u.to_le_bytes());
    }
    let themes = parse_competitor_themes_bytes(Path::new("dracula.reg"), &utf16).unwrap();
    assert_eq!(themes.len(), 1);
    assert_eq!(themes[0].background, Color::new(40, 42, 54));
}

#[test]
fn yaml_leading_bom_and_large_multiline_flow_sequence_is_linear() {
    let mut doc = String::from("\u{feff}items: [\n");
    for i in 0..2_000 {
        doc.push_str(&format!("  {i},\n"));
    }
    doc.push_str("]\n");
    let v = yaml::parse_yaml(&doc).expect("bom + multiline flow");
    assert_eq!(v.get("items").unwrap().as_seq().unwrap().len(), 2_000);
}

#[test]
fn unsupported_protocol_and_type_warnings_are_sanitized() {
    let hostile = "bad\u{202E}\x1b[31mproto";
    let reg = format!(
        "Windows Registry Editor Version 5.00\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\S]\r\n\
        \"Protocol\"=\"{hostile}\"\r\n\
        \"HostName\"=\"h.example\"\r\n"
    );
    let p = parse_competitor_bytes(CompetitorFormat::PuttyReg, reg.as_bytes()).unwrap();
    let w = p.warnings.join("\n");
    assert!(!w.contains('\u{202E}') && !w.contains('\x1b'), "{w:?}");

    let el = serde_json::json!({
        "bookmarks": [{"id": "1", "title": "x", "type": hostile, "host": "h"}],
        "bookmarkGroups": []
    })
    .to_string();
    let pe = parse_competitor_bytes(CompetitorFormat::Electerm, el.as_bytes()).unwrap();
    let we = pe.warnings.join("\n");
    assert!(!we.contains('\u{202E}') && !we.contains('\x1b'), "{we:?}");
}

#[test]
fn inline_pem_in_key_path_fields_is_rejected_across_formats() {
    let pem =
        "-----BEGIN OPENSSH PRIVATE KEY-----\\nSECRET_PEM_BODY\\n-----END OPENSSH PRIVATE KEY-----";
    let reg = format!(
        "Windows Registry Editor Version 5.00\r\n\r\n\
        [HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions\\PemKey]\r\n\
        \"HostName\"=\"h.example\"\r\n\
        \"PublicKeyFile\"=\"{pem}\"\r\n"
    );
    let pp = parse_competitor_bytes(CompetitorFormat::PuttyReg, reg.as_bytes()).unwrap();
    assert_eq!(pp.dropped_secrets, 1);
    assert_no_secret_leak(&format!("{pp:?}"), &["SECRET_PEM_BODY"]);
    let Session::Ssh(s) = &pp.doc.bookmarks[0].session else {
        panic!("expected ssh");
    };
    assert!(s.key_path.is_none());

    let tabby = "profiles:\n  - id: k1\n    type: ssh\n    name: K\n    options:\n      host: h.example\n      privateKeys:\n        - \"-----BEGIN RSA PRIVATE KEY-----\\nTABBY_PEM_BODY\"\n";
    let pt = parse_competitor_bytes(CompetitorFormat::Tabby, tabby.as_bytes()).unwrap();
    assert_eq!(pt.dropped_secrets, 1);
    assert_no_secret_leak(&format!("{pt:?}"), &["TABBY_PEM_BODY"]);
    let Session::Ssh(ts) = &pt.doc.bookmarks[0].session else {
        panic!("expected ssh");
    };
    assert!(ts.key_path.is_none());
}

#[test]
fn tabby_jump_host_skips_control_only_host_target() {
    let yaml_text = "profiles:\n  - id: bad-jump\n    type: ssh\n    name: BadJump\n    options:\n      host: \"\\u0001\\u200b\"\n  - id: app\n    type: ssh\n    name: App\n    options:\n      host: app.example\n      jumpHost: bad-jump\n";
    let p = parse_competitor_bytes(CompetitorFormat::Tabby, yaml_text.as_bytes()).unwrap();
    assert_eq!(p.doc.bookmarks.len(), 1);
    let Session::Ssh(s) = &p.doc.bookmarks[0].session else {
        panic!("expected ssh");
    };
    assert!(
        s.jump_chain.is_empty(),
        "must not emit dangling JumpHost::Bookmark"
    );
}

#[test]
fn mobaxterm_and_electerm_overwrite_detects_host_and_hop_changes() {
    // MobaXterm: case-insensitive [BOOKMARKS_1], changing host & gateway host triggers HostChange.
    let mxt1 =
        "[BOOKMARKS_1]\r\nSubRep=Ops\r\nSrv=#109#0%old.example%22%u%%0%0%%gw1.example%22%ju#\r\n";
    let mxt2 =
        "[BOOKMARKS_1]\r\nSubRep=Ops\r\nSrv=#109#0%new.example%22%u%%0%0%%gw2.example%22%ju#\r\n";
    assert_eq!(
        detect_import_bytes(Path::new("a.mxtsessions"), mxt1.as_bytes()),
        DetectedImport::Competitor(CompetitorFormat::MobaXterm)
    );
    let p1 = parse_competitor_bytes(CompetitorFormat::MobaXterm, mxt1.as_bytes()).unwrap();
    let p2 = parse_competitor_bytes(CompetitorFormat::MobaXterm, mxt2.as_bytes()).unwrap();
    assert_eq!(p1.doc.bookmarks[0].id, p2.doc.bookmarks[0].id);

    let store = Store::open_in_memory().unwrap();
    store.import_parsed(&p1, &ImportOptions::default()).unwrap();
    let ow = store
        .import_parsed(
            &p2,
            &ImportOptions {
                strategy: MergeStrategy::Overwrite,
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        ow.host_changes.len() >= 2,
        "both main host and inline jump hop changes must be detected: {:?}",
        ow.host_changes
    );

    // Electerm: inline hop host change keeps hop_id and triggers HostChange.
    let el1 = serde_json::json!({
        "bookmarks": [{
            "id": "e1", "title": "Box", "host": "app.example",
            "connectionHopping": [{"host": "hop-old.example", "port": 22, "username": "u"}]
        }],
        "bookmarkGroups": []
    })
    .to_string();
    let el2 = serde_json::json!({
        "bookmarks": [{
            "id": "e1", "title": "Box", "host": "app.example",
            "connectionHopping": [{"host": "hop-new.example", "port": 22, "username": "u"}]
        }],
        "bookmarkGroups": []
    })
    .to_string();
    let ep1 = parse_competitor_bytes(CompetitorFormat::Electerm, el1.as_bytes()).unwrap();
    let ep2 = parse_competitor_bytes(CompetitorFormat::Electerm, el2.as_bytes()).unwrap();
    store
        .import_parsed(&ep1, &ImportOptions::default())
        .unwrap();
    let eow = store
        .import_parsed(
            &ep2,
            &ImportOptions {
                strategy: MergeStrategy::Overwrite,
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(eow.host_changes.len(), 1);
    assert!(eow.host_changes[0].old.contains("hop-old.example"));
    assert!(eow.host_changes[0].new.contains("hop-new.example"));
}

#[test]
fn oversized_non_nekoterm_bytes_skip_competitor_detection() {
    let mut big = Vec::with_capacity(common::MAX_FILE_BYTES as usize + 64);
    big.extend_from_slice(b"{\"bookmarks\":[],\"bookmarkGroups\":[],\"pad\":\"");
    big.resize(common::MAX_FILE_BYTES as usize + 32, b'x');
    big.extend_from_slice(b"\"}");
    let detected = detect_import_bytes(Path::new("huge.json"), &big);
    assert!(
        matches!(detected, DetectedImport::Unknown(ref s) if s.contains("16 MiB")),
        "expected 16 MiB unknown, got {detected:?}"
    );
}

#[test]
fn create_themes_is_atomic_on_error() {
    let store = Store::open_in_memory().unwrap();
    let mut t1 = nekoterm_store::theme::builtin_themes().remove(0);
    t1.id = String::new();
    t1.name = "Batch One".into();
    let builtin = nekoterm_store::theme::builtin_themes().remove(0);
    assert!(store.create_themes(vec![t1.clone(), builtin]).is_err());
    assert!(
        store.list_user_themes().unwrap().is_empty(),
        "failed batch must roll back cleanly"
    );

    let mut t2 = t1.clone();
    t2.name = "Batch Two".into();
    let created = store.create_themes(vec![t1, t2]).unwrap();
    assert_eq!(created.len(), 2);
    assert_eq!(store.list_user_themes().unwrap().len(), 2);
}

#[test]
fn tabby_warns_for_each_port_forward_it_skips() {
    let yaml = "profiles:
  - id: f1
    type: ssh
    name: Fwd
    options:
      host: srv.example
      forwardedPorts:
        - type: local
          host: 127.0.0.1
          port: 8080
          targetAddress: db.internal
          targetPort: 5432
        - type: local
          host: 127.0.0.1
          port: 9090
        - type: sideways
          port: 7000
        - type: dynamic
          port: 0
";
    let p = parse_competitor_bytes(CompetitorFormat::Tabby, yaml.as_bytes()).unwrap();
    let Session::Ssh(s) = &p.doc.bookmarks[0].session else {
        panic!("ssh");
    };
    assert_eq!(s.forwards.len(), 1, "only the complete one is imported");
    let skipped: Vec<&String> = p
        .warnings
        .iter()
        .filter(|w| w.contains("port forward was skipped"))
        .collect();
    assert_eq!(skipped.len(), 3, "{:?}", p.warnings);
    assert!(skipped.iter().any(|w| w.contains("target address")));
    assert!(skipped
        .iter()
        .any(|w| w.contains("local, remote or dynamic")));
    assert!(skipped.iter().any(|w| w.contains("listening port")));
}
