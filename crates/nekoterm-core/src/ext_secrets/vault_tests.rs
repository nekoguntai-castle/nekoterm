//! HashiCorp Vault against a loopback server.

use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::Instant;

const TOKEN: &str = "hvs.TOKEN-42";

fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    (listener, url)
}

fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// Answer one request; the thread returns what was asked.
fn serve(status: &str, headers: &str, body: &str) -> (String, JoinHandle<String>) {
    let (listener, url) = listener();
    let reply = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let head = read_head(&mut stream);
        // The client may stop reading early.
        let _ = stream.write_all(reply.as_bytes());
        head
    });
    (url, server)
}

fn config(url: &str, kv: KvVersion) -> Config {
    Config {
        hashicorp: HashiCorpConfig {
            enabled: true,
            url: Some(url.into()),
            kv,
            token: Some(Zeroizing::new(TOKEN.into())),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn runtime() -> Runtime {
    Runtime {
        path: Vec::new(),
        env: Vec::new(),
        child_env: Vec::new(),
        timeout: Some(Duration::from_secs(10)),
    }
}

fn secret_at(path: &str) -> Lookup {
    Lookup::HashiCorpVault {
        mount: "secret".into(),
        path: path.into(),
        field: "password".into(),
    }
}

fn get(config: &Config) -> Result<String, LookupError> {
    lookup_in(&runtime(), &secret_at("ssh/web"), config, &Cancel::new()).map(|v| v.to_string())
}

fn answer(status: &str, body: &str, kv: KvVersion) -> Result<String, LookupError> {
    let (url, server) = serve(status, "", body);
    let got = get(&config(&url, kv));
    server.join().expect("server");
    got
}

#[test]
fn kv2_sends_the_token_and_namespace_and_encodes_the_path() {
    let (url, server) = serve("200 OK", "", r#"{"data":{"data":{"password":" a b "}}}"#);
    let mut config = config(&url, KvVersion::V2);
    config.hashicorp.namespace = Some("team/ops".into());
    let lookup = secret_at("web 1/100%");
    let got = lookup_in(&runtime(), &lookup, &config, &Cancel::new()).expect("value");
    assert_eq!(got.as_str(), " a b ");
    let head = server.join().expect("server").to_ascii_lowercase();
    assert!(
        head.starts_with("get /v1/secret/data/web%201/100%25 http/1.1\r\n"),
        "{head}"
    );
    assert!(head.contains(&format!("x-vault-token: {}", TOKEN.to_ascii_lowercase())));
    assert!(head.contains("x-vault-namespace: team/ops"));
}

#[test]
fn kv1_reads_the_data_object() {
    let (url, server) = serve("200 OK", "", r#"{"data":{"password":"v1\n"}}"#);
    assert_eq!(get(&config(&url, KvVersion::V1)).as_deref(), Ok("v1"));
    let head = server.join().expect("server");
    assert!(
        head.starts_with("GET /v1/secret/ssh/web HTTP/1.1"),
        "{head}"
    );
}

#[test]
fn failures_are_typed_and_hold_no_token() {
    let cases = [
        (
            "404 Not Found",
            r#"{"data":{"data":null,"metadata":{}}}"#,
            "deleted",
        ),
        (
            "404 Not Found",
            r#"{"errors":[]}"#,
            "no secret at that path",
        ),
        (
            "404 Not Found",
            r#"{"warnings":["Invalid path for a versioned K/V secrets engine"]}"#,
            "KV version",
        ),
        (
            "403 Forbidden",
            r#"{"errors":["permission denied hvs.TOKEN-42"]}"#,
            "HTTP 403",
        ),
        ("503 Service Unavailable", "", "sealed"),
        ("200 OK", r#"{"data":{"data":{}}}"#, "no such field"),
        ("200 OK", r#"{"data":{"data":{"password":7}}}"#, "not text"),
        (
            "200 OK",
            r#"{"data":{"data":{"password":"a\nb"}}}"#,
            "more than one line",
        ),
        ("200 OK", "not json", "not readable"),
        ("200 OK", r#"{"data":{}}"#, "KV version"),
    ];
    for (status, body, wanted) in cases {
        let error = answer(status, body, KvVersion::V2).expect_err(status);
        let shown = format!("{error} {error:?}");
        assert!(shown.contains(wanted), "{shown}");
        assert!(!shown.contains(TOKEN), "{shown}");
    }
}

#[test]
fn a_redirect_is_not_followed() {
    let (target, target_url) = listener();
    let (url, server) = serve(
        "302 Found",
        &format!("Location: {target_url}/v1/secret/data/ssh/web\r\n"),
        "",
    );
    let got = get(&config(&url, KvVersion::V2));
    assert!(matches!(got, Err(LookupError::Refused(_))), "{got:?}");
    server.join().expect("server");
    target.set_nonblocking(true).expect("nonblocking");
    assert!(
        target.accept().is_err(),
        "the redirect target was contacted"
    );
}

#[test]
fn an_oversized_body_is_refused() {
    let body = "x".repeat(300 * 1024);
    assert_eq!(
        answer("200 OK", &body, KvVersion::V2),
        Err(LookupError::TooLarge(Manager::HashiCorpVault))
    );
}

#[test]
fn nothing_is_contacted_while_disabled_or_for_a_bad_setting() {
    let (listener, url) = listener();
    listener.set_nonblocking(true).expect("nonblocking");
    let mut off = config(&url, KvVersion::V2);
    off.hashicorp.enabled = false;
    assert_eq!(
        get(&off),
        Err(LookupError::Disabled(Manager::HashiCorpVault))
    );
    for bad in [
        "http://vault.example.com",
        "https://user:pw@vault.example.com",
    ] {
        let got = get(&config(bad, KvVersion::V2));
        assert!(matches!(got, Err(LookupError::NotConfigured(_))), "{bad}");
    }
    assert!(listener.accept().is_err());
}

#[test]
fn the_environment_token_needs_the_setting() {
    let (url, server) = serve("200 OK", "", r#"{"data":{"data":{"password":"v"}}}"#);
    let mut config = config(&url, KvVersion::V2);
    config.hashicorp.token = None;
    let mut rt = runtime();
    rt.env = vec![("VAULT_TOKEN".into(), "from-env\n".into())];
    let lookup = secret_at("a");
    let got = lookup_in(&rt, &lookup, &config, &Cancel::new());
    assert!(matches!(got, Err(LookupError::NotSignedIn(_))));
    config.hashicorp.allow_env_token = true;
    lookup_in(&rt, &lookup, &config, &Cancel::new()).expect("value");
    let head = server.join().expect("server").to_ascii_lowercase();
    assert!(head.contains("x-vault-token: from-env"), "{head}");
}

#[test]
fn a_silent_server_times_out_and_a_cancel_is_answered_at_once() {
    // Connections are queued by the OS and never answered.
    let (_listener, url) = listener();
    let config = config(&url, KvVersion::V2);
    let mut rt = runtime();
    rt.timeout = Some(Duration::from_millis(300));
    let got = lookup_in(&rt, &secret_at("a"), &config, &Cancel::new());
    assert_eq!(
        got.expect_err("times out"),
        LookupError::TimedOut(Manager::HashiCorpVault)
    );

    let cancel = Cancel::new();
    let start = Instant::now();
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            cancel.cancel();
        });
        let got = lookup_in(&runtime(), &secret_at("a"), &config, &cancel);
        assert_eq!(got.expect_err("cancelled"), LookupError::Cancelled);
    });
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_probe_asks_about_the_token_and_keeps_nothing() {
    let (url, server) = serve("200 OK", "", r#"{"data":{"id":"hvs.TOKEN-42"}}"#);
    let got = probe_in(
        &runtime(),
        Manager::HashiCorpVault,
        &config(&url, KvVersion::V2),
        &Cancel::new(),
    );
    assert_eq!(got.as_deref(), Ok("Vault accepted the token"));
    let head = server.join().expect("server");
    assert!(
        head.starts_with("GET /v1/auth/token/lookup-self "),
        "{head}"
    );
}
