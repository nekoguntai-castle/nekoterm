//! A tiny HTTP server for the update tests (plain threads and std sockets), and a fixture that
//! publishes throwaway releases signed with a throwaway key. Nothing here contacts GitHub.

#![allow(dead_code)]

use minisign::KeyPair;
use nekoterm_core::update::{Arch, Config, Os, Target};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const TARGET: Target = Target {
    os: Os::Windows,
    arch: Arch::X64,
};

#[derive(Clone)]
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// `Some(n)`: send `Content-Length: n` (which may be a lie); `None`: no length, the body
    /// ends when the connection closes.
    pub declare_len: Option<usize>,
    /// Pause after every 4 KiB sent.
    pub slow: Option<Duration>,
    /// Pause before the response head is sent.
    pub delay: Option<Duration>,
    /// Ignore `body` and send zeros until the client hangs up (no length announced).
    pub endless: bool,
}

impl Resp {
    pub fn ok(body: impl Into<Vec<u8>>) -> Resp {
        let body = body.into();
        Resp {
            status: 200,
            headers: vec![],
            declare_len: Some(body.len()),
            body,
            slow: None,
            delay: None,
            endless: false,
        }
    }
    pub fn endless() -> Resp {
        let mut r = Resp::ok(Vec::new());
        r.declare_len = None;
        r.endless = true;
        r
    }
    pub fn redirect(to: &str) -> Resp {
        let mut r = Resp::ok(Vec::new());
        r.status = 302;
        r.headers.push(("Location".into(), to.into()));
        r
    }
    pub fn status(code: u16) -> Resp {
        let mut r = Resp::ok(b"nope".to_vec());
        r.status = code;
        r
    }
}

#[derive(Clone, Debug)]
pub struct Req {
    pub path: String,
    pub headers: Vec<(String, String)>,
}

pub struct Server {
    pub base: String,
    pub port: u16,
    routes: Arc<Mutex<HashMap<String, Resp>>>,
    log: Arc<Mutex<Vec<Req>>>,
    sent: Arc<AtomicU64>,
}

impl Server {
    pub fn start() -> Server {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = l.local_addr().expect("addr").port();
        let routes: Arc<Mutex<HashMap<String, Resp>>> = Arc::default();
        let log: Arc<Mutex<Vec<Req>>> = Arc::default();
        let sent: Arc<AtomicU64> = Arc::default();
        let (r2, l2, s2) = (routes.clone(), log.clone(), sent.clone());
        std::thread::spawn(move || {
            for stream in l.incoming().flatten() {
                let (r, lg, sn) = (r2.clone(), l2.clone(), s2.clone());
                std::thread::spawn(move || serve(stream, r, lg, sn));
            }
        });
        Server {
            base: format!("http://127.0.0.1:{port}"),
            port,
            routes,
            log,
            sent,
        }
    }
    /// Body bytes the server has written so far, all connections together.
    pub fn bytes_sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }
    pub fn route(&self, path: &str, r: Resp) {
        self.routes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_string(), r);
    }
    pub fn requests(&self) -> Vec<Req> {
        self.log.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn paths(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.path).collect()
    }
}

fn serve(
    mut s: TcpStream,
    routes: Arc<Mutex<HashMap<String, Resp>>>,
    log: Arc<Mutex<Vec<Req>>>,
    sent: Arc<AtomicU64>,
) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if buf.len() > 64 * 1024 {
            return;
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let path = first.split(' ').nth(1).unwrap_or("/").to_string();
    let headers: Vec<(String, String)> = lines
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    log.lock().unwrap_or_else(|e| e.into_inner()).push(Req {
        path: path.clone(),
        headers,
    });
    let resp = routes
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&path)
        .cloned()
        .unwrap_or_else(|| Resp::status(404));
    if let Some(d) = resp.delay {
        std::thread::sleep(d);
    }
    let mut head = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", resp.status);
    if let Some(n) = resp.declare_len {
        head.push_str(&format!("Content-Length: {n}\r\n"));
    }
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    if s.write_all(head.as_bytes()).is_err() {
        return;
    }
    if resp.endless {
        let zeros = [0u8; 4096];
        while s.write_all(&zeros).is_ok() {
            sent.fetch_add(zeros.len() as u64, Ordering::Relaxed);
            if let Some(d) = resp.slow {
                std::thread::sleep(d);
            }
        }
        return;
    }
    for part in resp.body.chunks(4096) {
        if s.write_all(part).is_err() {
            return;
        }
        sent.fetch_add(part.len() as u64, Ordering::Relaxed);
        if let Some(d) = resp.slow {
            let _ = s.flush();
            std::thread::sleep(d);
        }
    }
    let _ = s.flush();
}

pub struct Fixture {
    pub server: Server,
    pub kp: KeyPair,
    pub cfg: Config,
    pub tmp: tempfile::TempDir,
}

pub const API_PATH: &str = "/repos/nekoguntai-castle/nekoterm/releases/latest";

impl Fixture {
    pub fn new() -> Fixture {
        let server = Server::start();
        let kp = KeyPair::generate_unencrypted_keypair().expect("keypair");
        let cfg = Config::for_test(&server.base, Some(&kp.pk.to_base64())).expect("config");
        Fixture {
            server,
            kp,
            cfg,
            tmp: tempfile::tempdir().expect("tmp"),
        }
    }

    pub fn updates_dir(&self) -> PathBuf {
        self.tmp.path().join("updates")
    }

    /// The signature text of `data` with a chosen trusted comment, by `kp` (or another key).
    pub fn sign_with(kp: &KeyPair, data: &[u8], comment: &str) -> String {
        minisign::sign(Some(&kp.pk), &kp.sk, data, Some(comment), None)
            .expect("sign")
            .into_string()
    }

    pub fn sign(&self, data: &[u8], comment: &str) -> String {
        Fixture::sign_with(&self.kp, data, comment)
    }

    pub fn asset_path(tag: &str, name: &str) -> String {
        format!("/nekoguntai-castle/nekoterm/releases/download/{tag}/{name}")
    }

    pub fn asset_url(&self, tag: &str, name: &str) -> String {
        format!("{}{}", self.server.base, Fixture::asset_path(tag, name))
    }

    /// The release document as GitHub would send it (more fields than the app reads).
    pub fn release_json(
        &self,
        tag: &str,
        draft: bool,
        prerelease: bool,
        name: &str,
        notes: &str,
        assets: &[(&str, u64)],
    ) -> String {
        let assets: Vec<_> = assets
            .iter()
            .map(|(n, size)| {
                serde_json::json!({
                    "name": n, "size": size, "id": 7, "state": "uploaded",
                    "browser_download_url": self.asset_url(tag, n),
                })
            })
            .collect();
        serde_json::json!({
            "tag_name": tag, "draft": draft, "prerelease": prerelease,
            "name": name, "body": notes, "assets": assets,
            "author": {"login": "someone"}, "html_url": "https://example.invalid/not-used",
        })
        .to_string()
    }

    /// Publish a good release `tag` (a version like `0.2.0`) for the Windows x64 target: the
    /// installer `data`, correctly signed. Returns the installer's asset name.
    pub fn publish_good(&self, version: &str, data: &[u8]) -> String {
        let tag = format!("v{version}");
        let name = format!("NekoTerm-Setup-{version}-x64.exe");
        let sig_name = format!("{name}.minisig");
        let sig = self.sign(data, &format!("file:{name} version:{version}"));
        let json = self.release_json(
            &tag,
            false,
            false,
            "A good release",
            "Notes.",
            &[(&name, data.len() as u64), (&sig_name, sig.len() as u64)],
        );
        self.server.route(API_PATH, Resp::ok(json));
        self.server
            .route(&Fixture::asset_path(&tag, &name), Resp::ok(data.to_vec()));
        self.server
            .route(&Fixture::asset_path(&tag, &sig_name), Resp::ok(sig));
        name
    }

    pub fn asset_route(&self, version: &str, name: &str) -> String {
        Fixture::asset_path(&format!("v{version}"), name)
    }
}

/// The installer a test serves: not random, but not a repeated byte either.
pub fn payload(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_mul(31) ^ (i >> 7)) as u8)
        .collect()
}

/// Number of entries in `dir` (0 when it does not exist).
pub fn count(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map(|r| r.count()).unwrap_or(0)
}

/// The path (with query) the release-candidate channel asks for.
pub const LIST_PATH: &str = "/repos/nekoguntai-castle/nekoterm/releases?per_page=30";

impl Fixture {
    /// Publish `entries` (tag, draft) in the release list, each a good signed release with an
    /// installer of `data`. A tag that does not parse (`latest`) is served as it is.
    pub fn publish_list(&self, entries: &[(&str, bool)], data: &[u8]) {
        let mut docs = Vec::new();
        for (tag, draft) in entries {
            let v = tag.strip_prefix('v').unwrap_or(tag);
            let name = format!("NekoTerm-Setup-{v}-x64.exe");
            let sig_name = format!("{name}.minisig");
            let sig = self.sign(data, &format!("file:{name} version:{v}"));
            docs.push(self.release_json(
                tag,
                *draft,
                v.contains("-rc"),
                &format!("Release {v}"),
                "Notes.",
                &[(&name, data.len() as u64), (&sig_name, sig.len() as u64)],
            ));
            self.server
                .route(&Fixture::asset_path(tag, &name), Resp::ok(data.to_vec()));
            self.server
                .route(&Fixture::asset_path(tag, &sig_name), Resp::ok(sig));
        }
        self.server
            .route(LIST_PATH, Resp::ok(format!("[{}]", docs.join(","))));
    }
}
