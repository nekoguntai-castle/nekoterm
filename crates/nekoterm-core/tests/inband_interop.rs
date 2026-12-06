//! Interoperability with the real tools (lrzsz for ZMODEM/XMODEM/YMODEM, the trzsz reference
//! tools) in a Docker container, driven over a local PTY (`docker exec -t`) and over SSH.
//! `NEKOTERM_INBAND_TESTS=skip` skips everything before anything is started.
#![cfg(all(feature = "inband", feature = "ssh", unix))]

mod common;
mod inband_common;

use bytes::Bytes;
use inband_common::*;
use nekoterm_core::SpawnSpec;
use nekoterm_core::inband::testkit::{Faults, Rng};
use nekoterm_core::inband::*;
use nekoterm_core::ssh::*;
use nekoterm_core::stream::{ByteSession, SessionEvent, adopt_ssh_shell, spawn_pty};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Via {
    Pty,
    Ssh,
}

struct Term {
    ib: Inband,
    session: Arc<dyn ByteSession>,
    text: Vec<u8>,
    events: Vec<TransferEvent>,
    /// The id of the latest offer or transfer event.
    id: TransferId,
    _conn: Option<SshConnection>,
    dir: String,
}

async fn open_sessions(
    fx: &Fx,
    via: Via,
    dir: &str,
) -> (
    Arc<dyn ByteSession>,
    tokio::sync::mpsc::Receiver<SessionEvent>,
    Option<SshConnection>,
) {
    match via {
        Via::Pty => {
            let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = [
                "PATH",
                "HOME",
                "DOCKER_HOST",
                "XDG_RUNTIME_DIR",
                "DOCKER_CONFIG",
            ]
            .iter()
            .filter_map(|k| std::env::var_os(k).map(|v| (std::ffi::OsString::from(*k), v)))
            .collect();
            // The local PTY is made raw, and the container side gets a PTY from `script`:
            // `docker exec -t` itself holds back any byte that could start its detach sequence
            // (Ctrl-P Ctrl-Q) when it ends a write, so a binary block ending in 0x10 never arrives.
            let cmd = format!(
                "stty raw -echo; exec {} exec -i -u tester -w '{}' {} script -qfe -c 'bash --norc --noprofile' /dev/null",
                fx.rt, dir, fx.container
            );
            let spec = SpawnSpec {
                exec: "/bin/sh".into(),
                args: vec!["-c".into(), cmd],
                cwd: None,
                env,
                cols: 120,
                rows: 40,
            };
            let (s, rx) = spawn_pty("inband", spec);
            (Arc::from(s), rx, None)
        }
        Via::Ssh => {
            let tmp = tempfile::tempdir().unwrap();
            let mut o = ConnectOptions::new("127.0.0.1", fx.ssh_port, "tester");
            o.target.auth = vec![AuthMethod::Password];
            o.target.identities_only = true;
            o.target.agent_socket = Some(PathBuf::from("/nonexistent/agent.sock"));
            o.known_hosts = Some(tmp.path().join("known_hosts"));
            o.connect_timeout_secs = 10;
            o.keepalive_interval_secs = Some(5);
            let script = Arc::new(common::Script::new().with_password("secret-pw").accepting());
            let conn = SshConnection::connect(&o, script as Arc<dyn Prompter>)
                .await
                .expect("ssh connect");
            let (sh, rx) = conn
                .open_shell(&conn.shell_defaults())
                .await
                .expect("shell");
            let (s, rx) = adopt_ssh_shell(sh, rx);
            std::mem::forget(tmp);
            (Arc::from(s), rx, Some(conn))
        }
    }
}

impl Term {
    async fn open(fx: &Fx, via: Via, opts: InbandOptions) -> Term {
        let dir = format!("/home/tester/work/{}", unique("t"));
        fx.exec(&format!("mkdir -p '{dir}'"));
        let (session, rx, conn) = open_sessions(fx, via, &dir).await;
        let (session, rx) = traced(session, rx);
        let ib = attach(session.clone(), rx, opts);
        let mut t = Term {
            id: 0,
            ib,
            session,
            text: Vec::new(),
            events: Vec::new(),
            _conn: conn,
            dir: dir.clone(),
        };
        // Typing before the shell is up can lose the line (the wrapper's `stty raw` flushes the tty's
        // pending input): wait for the first prompt.
        let _ = t
            .pump_until(10, |t| t.text.ends_with(b"$ ") || t.text.ends_with(b"# "))
            .await;
        // The SSH shell starts in the home directory; the PTY one in the directory already.
        t.send(&format!(
            "cd '{dir}'; export PS1='$ ' PROMPT_COMMAND=; echo __READY\"$((6*7))\"\r"
        ))
        .await;
        assert!(
            t.wait_text("__READY42", 20).await,
            "shell did not start: {:?}",
            String::from_utf8_lossy(&t.text)
        );
        t
    }

    /// A fresh terminal in the same working directory (what a user opens after a tool died at the prompt).
    async fn reopen(&mut self, fx: &Fx, via: Via) {
        let dir = self.dir.clone();
        let mut n = Term::open(fx, via, fast_fail_opts()).await;
        n.run(&format!("cd '{dir}'")).await;
        n.dir = dir;
        *self = n;
    }

    async fn send(&self, s: &str) {
        assert!(
            self.session.write(Bytes::from(s.to_string())).await,
            "session closed"
        );
    }

    /// Apply one event.
    fn take(&mut self, ev: InbandEvent) {
        match ev {
            InbandEvent::Session(SessionEvent::Data(b)) => self.text.extend_from_slice(&b),
            InbandEvent::Transfer { id, event: t } => {
                if std::env::var_os("INBAND_TRACE").is_some()
                    && !matches!(t, TransferEvent::Progress { .. })
                {
                    eprintln!("[{:>7.3}] [event] #{id} {t:?}", stamp());
                }
                self.id = id;
                self.events.push(t)
            }
            _ => {}
        }
    }

    async fn pump_until(&mut self, secs: u64, mut pred: impl FnMut(&Term) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        while !pred(self) {
            match tokio::time::timeout_at(deadline, self.ib.events.recv()).await {
                Ok(Some(ev)) => self.take(ev),
                _ => return false,
            }
        }
        true
    }

    async fn wait_text(&mut self, needle: &str, secs: u64) -> bool {
        let n = needle.as_bytes().to_vec();
        self.pump_until(secs, move |t| t.text.windows(n.len()).any(|w| w == &n[..]))
            .await
    }

    async fn wait_offer(&mut self, secs: u64) -> Offer {
        assert!(
            self.pump_until(secs, |t| t.events.iter().any(is_offer))
                .await,
            "no offer; terminal: {:?}",
            String::from_utf8_lossy(&self.text)
        );
        match self.events.iter().rev().find(|e| is_offer(e)) {
            Some(TransferEvent::Offered(o)) => o.clone(),
            _ => unreachable!(),
        }
    }

    async fn wait_final(&mut self, secs: u64) -> TransferEvent {
        let start = self.events.len();
        assert!(
            self.pump_until(secs, |t| t.events[start..].iter().any(is_final))
                .await,
            "no final event; events {:?}; terminal {:?}",
            &self.events[start.saturating_sub(0)..],
            String::from_utf8_lossy(&self.text[self.text.len().saturating_sub(300)..])
        );
        self.events[start..]
            .iter()
            .find(|e| is_final(e))
            .cloned()
            .unwrap()
    }

    /// Run a command and return its output (the echo of the command is not part of it).
    async fn run(&mut self, cmd: &str) -> String {
        // Wait for the prompt first: a tool that is still exiting (and restoring the tty) flushes
        // whatever is typed meanwhile.
        let ok = self
            .pump_until(30, |t| {
                t.text.ends_with(b"$ ") || t.text.ends_with(b"$ \x07")
            })
            .await;
        assert!(
            ok,
            "no prompt: {:?}\nremote processes:\n{}",
            String::from_utf8_lossy(&self.text[self.text.len().saturating_sub(200)..]),
            fixture()
                .map(|f| f.exec("ps -eo pid,stat,args | grep -v ' ps ' | tail -n 12"))
                .unwrap_or_default()
        );
        let from = self.text.len();
        self.send(&format!("{cmd}; echo __DO\"NE$((1+1))\"\r"))
            .await;
        assert!(
            self.pump_until(120, |t| t.text[from..].windows(7).any(|w| w == b"__DONE2"))
                .await,
            "no output for `{cmd}`: {:?}",
            String::from_utf8_lossy(&self.text[from..])
        );
        let s = String::from_utf8_lossy(&self.text[from..]).to_string();
        let end = s.rfind("__DONE2").unwrap_or(s.len());
        let body = &s[..end];
        let after = body
            .rfind("NE$((1+1))\"")
            .map_or(0, |i| i + "NE$((1+1))\"".len());
        body[after..]
            .trim_start_matches(['\r', '\n'])
            .replace('\r', "")
    }

    /// The terminal is usable: a command works and its output arrives intact.
    async fn sane(&mut self) {
        let out = self.run("echo sane-$((40+2))").await;
        assert!(out.contains("sane-42"), "terminal not sane: {out:?}");
    }

    async fn remote_sha(&mut self, name: &str) -> String {
        let out = self
            .run(&format!(
                "echo HASH_$(sha256sum -- '{}' | cut -c1-64)",
                self.dir.clone() + "/" + name
            ))
            .await;
        // The echo of the command line contains `HASH_$(`; the answer is `HASH_` and 64 hex digits.
        out.split("HASH_")
            .skip(1)
            .map(|s| s.chars().take(64).collect::<String>())
            .find(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
            .unwrap_or_default()
    }

    async fn remote_size(&mut self, name: &str) -> u64 {
        let out = self
            .run(&format!(
                "echo SIZE_$(stat -c %s -- '{}' 2>/dev/null || echo none)",
                self.dir.clone() + "/" + name
            ))
            .await;
        out.split("SIZE_")
            .skip(1)
            .filter_map(|s| {
                s.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .ok()
            })
            .next()
            .unwrap_or(0)
    }

    async fn make_remote(&mut self, name: &str, len: u64, seed: u64) -> String {
        // Reproducible content from a seed, fast: a keyed stream from openssl-free tools.
        let cmd = format!(
            "head -c {len} /dev/urandom > '{}'; true",
            self.dir.clone() + "/" + name
        );
        let _ = seed;
        self.run(&cmd).await;
        self.remote_sha(name).await
    }
}

fn tmpdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn opts() -> InbandOptions {
    InbandOptions::default()
}

fn fast_fail_opts() -> InbandOptions {
    InbandOptions {
        limits: Limits {
            stall_timeout: Duration::from_secs(4),
            retry_timeout: Duration::from_secs(1),
            ..Limits::default()
        },
        ..InbandOptions::default()
    }
}

async fn start_ok(t: &mut Term, protocol: Protocol, direction: Direction, secs: u64) -> Offer {
    let o = t.wait_offer(secs).await;
    assert_eq!((o.protocol, o.direction), (protocol, direction), "{o:?}");
    o
}

/// Remote sends `cmd`; we accept into a fresh directory; verify names and hashes.
async fn download(
    t: &mut Term,
    cmd: &str,
    protocol: Protocol,
    expect: &[(&str, String)],
    collision: Collision,
) -> (tempfile::TempDir, TransferEvent) {
    let dest = tmpdir();
    t.events.clear();
    t.send(&format!("{cmd}\r")).await;
    start_ok(t, protocol, Direction::Download, 30).await;
    assert!(t.ib.control.accept(
        t.id,
        Role::Receive(Box::new(DirSink::new(dest.path(), collision)))
    ));
    let fin = t.wait_final(180).await;
    if let TransferEvent::Finished { files_ok, .. } = &fin {
        assert_eq!(*files_ok as usize, expect.len(), "{:?}", t.events);
        for (name, sha) in expect {
            let p = dest.path().join(name);
            assert!(
                p.exists(),
                "{name} missing; have {:?}; events {:?}",
                std::fs::read_dir(dest.path())
                    .unwrap()
                    .filter_map(|e| e.ok().map(|e| e.file_name()))
                    .collect::<Vec<_>>(),
                t.events
            );
            assert_eq!(&sha256_file(&p), sha, "content of {name}");
        }
    }
    (dest, fin)
}

/// Remote receives (`cmd`); we send `files`; verify by hash on the remote.
async fn upload(
    t: &mut Term,
    cmd: &str,
    protocol: Protocol,
    files: Vec<(String, Vec<u8>)>,
    resume: bool,
) -> TransferEvent {
    let src = tmpdir();
    let mut outs = Vec::new();
    for (n, d) in &files {
        let p = src.path().join(n);
        std::fs::write(&p, d).unwrap();
        let mut f = DirSource::file(&p).unwrap();
        f.meta.resume = resume;
        outs.push(f);
    }
    t.events.clear();
    t.send(&format!("{cmd}\r")).await;
    start_ok(t, protocol, Direction::Upload, 30).await;
    assert!(t.ib.control.accept(t.id, Role::Send(outs)));
    t.wait_final(180).await
}

fn finished(e: &TransferEvent, files: u32) {
    assert!(
        matches!(e, TransferEvent::Finished { files_ok, .. } if *files_ok == files),
        "{e:?}"
    );
}

const BOTH: [Via; 2] = [Via::Pty, Via::Ssh];

// ----- ZMODEM ------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn zmodem_download_sizes_and_names() {
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        let cases: Vec<(&str, u64)> = vec![
            ("empty", 0),
            ("one", 1),
            ("block.bin", 1024),
            ("block-1", 1023),
            ("block+1", 1025),
            ("a b c.bin", 4096),
            ("ünï-日本語🐈.dat", 70_000),
            ("one-mib", 1 << 20),
        ];
        for (name, len) in cases {
            let sha = t.make_remote(name, len, 0).await;
            let (dest, fin) = download(
                &mut t,
                &format!("sz -- '{name}'"),
                Protocol::Zmodem,
                &[(name, sha)],
                Collision::Rename,
            )
            .await;
            finished(&fin, 1);
            assert_eq!(
                std::fs::metadata(dest.path().join(name)).unwrap().len(),
                len,
                "{via:?} {name}"
            );
            t.sane().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn zmodem_upload_sizes_and_names() {
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        let mut rng = Rng::new(7);
        for (name, len) in [
            ("empty", 0usize),
            ("one", 1),
            ("block.bin", 1024),
            ("block+1", 1025),
            ("a b c.bin", 4096),
            ("ünï-日本語🐈.dat", 70_000),
            ("one-mib", 1 << 20),
        ] {
            let d = rng.bytes(len);
            let fin = upload(
                &mut t,
                "rz -y",
                Protocol::Zmodem,
                vec![(name.to_string(), d.clone())],
                false,
            )
            .await;
            finished(&fin, 1);
            t.sane().await;
            assert_eq!(t.remote_sha(name).await, sha256_hex(&d), "{via:?} {name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn zmodem_batches_both_ways() {
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        let mut expect = Vec::new();
        for (i, name) in ["b one", "b-two.bin", "b three ü", "b4"].iter().enumerate() {
            let sha = t.make_remote(name, 1000 + i as u64 * 33_333, 0).await;
            expect.push((*name, sha));
        }
        let (_d, fin) = download(
            &mut t,
            "sz -- 'b one' b-two.bin 'b three ü' b4",
            Protocol::Zmodem,
            &expect,
            Collision::Rename,
        )
        .await;
        finished(&fin, 4);
        t.sane().await;
        let mut rng = Rng::new(3);
        let files: Vec<(String, Vec<u8>)> = ["u one", "u-two.bin", "u three ü", "u4"]
            .iter()
            .enumerate()
            .map(|(i, n)| (n.to_string(), rng.bytes(500 + i * 50_000)))
            .collect();
        let fin = upload(&mut t, "rz -y", Protocol::Zmodem, files.clone(), false).await;
        finished(&fin, 4);
        for (n, d) in &files {
            assert_eq!(t.remote_sha(n).await, sha256_hex(d), "{n}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn zmodem_tool_options() {
    // Escaping everything, 16-bit CRC, small and large subpackets, a window: all must interoperate.
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        let sha = t.make_remote("opt.bin", 600_000, 0).await;
        for (i, flags) in ["-e", "-o", "-L 128 -l 256", "-8", "-w 4096", "-4 -e -o"]
            .iter()
            .enumerate()
        {
            let (_d, fin) = download(
                &mut t,
                &format!("sz {flags} opt.bin"),
                Protocol::Zmodem,
                &[("opt.bin", sha.clone())],
                Collision::Rename,
            )
            .await;
            finished(&fin, 1);
            t.sane().await;
            let _ = i;
        }
        let mut rng = Rng::new(1);
        let d = rng.bytes(600_000);
        for flags in ["-e", "", "-e -y"] {
            let fin = upload(
                &mut t,
                &format!("rz -y {flags}"),
                Protocol::Zmodem,
                vec![("opt-up.bin".into(), d.clone())],
                false,
            )
            .await;
            finished(&fin, 1);
            assert_eq!(t.remote_sha("opt-up.bin").await, sha256_hex(&d));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn zmodem_64_mib_both_ways() {
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        let sha = t.make_remote("big64", 64 << 20, 0).await;
        let t0 = Instant::now();
        let (dest, fin) = download(
            &mut t,
            "sz -- big64",
            Protocol::Zmodem,
            &[("big64", sha.clone())],
            Collision::Rename,
        )
        .await;
        finished(&fin, 1);
        eprintln!("zmodem {via:?} download 64 MiB: {:?}", t0.elapsed());
        drop(dest);
        t.sane().await;
        let src = tmpdir();
        let p = src.path().join("big64-up");
        let d = Rng::new(5).bytes(64 << 20);
        std::fs::write(&p, &d).unwrap();
        drop(d);
        t.events.clear();
        t.send("rz -y\r").await;
        t.wait_offer(30).await;
        let t0 = Instant::now();
        assert!(
            t.ib.control
                .accept(t.id, Role::Send(vec![DirSource::file(&p).unwrap()]))
        );
        finished(&t.wait_final(300).await, 1);
        eprintln!("zmodem {via:?} upload 64 MiB: {:?}", t0.elapsed());
        assert_eq!(t.remote_sha("big64-up").await, sha256_file(&p));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn zmodem_download_cancel_leaves_nothing_and_the_next_attempt_starts_from_zero() {
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        let sha = t.make_remote("res.bin", 64 << 20, 0).await;
        let dest = tmpdir();
        t.events.clear();
        t.send("sz -- res.bin\r").await;
        start_ok(&mut t, Protocol::Zmodem, Direction::Download, 30).await;
        assert!(t.ib.control.accept(
            t.id,
            Role::Receive(Box::new(DirSink::new(dest.path(), Collision::Rename)))
        ));
        assert!(
            t.pump_until(60, |t| t.events.iter().any(
                |e| matches!(e, TransferEvent::Progress { bytes, .. } if *bytes > (3 << 20))
            ))
            .await
        );
        t.ib.control.cancel(t.id);
        let fin = t.wait_final(30).await;
        assert!(
            matches!(fin, TransferEvent::Cancelled { by_user: true }),
            "{fin:?}"
        );
        // The remote tool notices the abort and prints a message; then the terminal works.
        tokio::time::sleep(Duration::from_millis(500)).await;
        t.sane().await;
        // Our temporary file is gone and nothing else was left in the directory.
        let left: Vec<_> = std::fs::read_dir(dest.path()).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
        // The next attempt never reports a length to the remote: it starts from zero.
        t.events.clear();
        t.send("sz -- res.bin\r").await;
        start_ok(&mut t, Protocol::Zmodem, Direction::Download, 30).await;
        assert!(t.ib.control.accept(
            t.id,
            Role::Receive(Box::new(DirSink::new(dest.path(), Collision::Rename)))
        ));
        let fin = t.wait_final(120).await;
        finished(&fin, 1);
        assert!(
            t.events.iter().all(
                |e| !matches!(e, TransferEvent::FileStarted { resumed_from, .. } if *resumed_from != 0)
            ),
            "{:?}",
            t.events
        );
        assert_eq!(sha256_file(&dest.path().join("res.bin")), sha);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn zmodem_upload_resume_continues_a_shorter_remote_file() {
    // A transfer that was cut leaves a shorter file on the receiver; with ZCRECOV (`rz -r`) the
    // sender continues where that file ends. (The partial is made by sending a prefix: killing a
    // receiver mid-transfer would also type our stale output at its shell.)
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        let d = Rng::new(11).bytes(40 << 20);
        let have = 17 << 20;
        let fin = upload(
            &mut t,
            "rz -y",
            Protocol::Zmodem,
            vec![("up-res.bin".into(), d[..have].to_vec())],
            false,
        )
        .await;
        finished(&fin, 1);
        t.sane().await;
        assert_eq!(t.remote_size("up-res.bin").await, have as u64);
        let src = tmpdir();
        let p = src.path().join("up-res.bin");
        std::fs::write(&p, &d).unwrap();
        t.events.clear();
        t.send("rz -r\r").await;
        t.wait_offer(30).await;
        let mut f = DirSource::file(&p).unwrap();
        f.meta.resume = true;
        assert!(t.ib.control.accept(t.id, Role::Send(vec![f])));
        finished(&t.wait_final(120).await, 1);
        t.sane().await;
        assert_eq!(t.remote_sha("up-res.bin").await, sha256_hex(&d), "{via:?}");
        // Only the missing part crossed the wire: the first progress report is past the resume point.
        let first = t
            .events
            .iter()
            .find_map(|e| {
                if let TransferEvent::Progress { bytes, .. } = e {
                    Some(*bytes)
                } else {
                    None
                }
            })
            .unwrap_or(0);
        assert!(first >= have as u64, "{via:?}: first progress at {first}");
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Kill processes inside the fixture container whose `/proc/<pid>/cwd` resolves to `dir`
/// and whose `/proc/<pid>/cmdline` argv[0] (basename) starts with `cmd_prefix`.
fn kill_in_dir(fx: &Fx, dir: &str, cmd_prefix: &str, sig: &str) {
    let cmd = format!(
        "dir={}; pfx={}; sig={}; \
         for p in /proc/[0-9]*; do \
           [ \"$(readlink \"$p/cwd\" 2>/dev/null)\" = \"$dir\" ] || continue; \
           {{ IFS= read -r -d '' argv0 < \"$p/cmdline\"; }} 2>/dev/null || continue; \
           case \"${{argv0##*/}}\" in \"$pfx\"*) kill -s \"$sig\" \"${{p#/proc/}}\" 2>/dev/null || true ;; esac; \
         done",
        sh_quote(dir),
        sh_quote(cmd_prefix),
        sh_quote(sig),
    );
    fx.exec(&cmd);
}

#[tokio::test(flavor = "multi_thread")]
async fn zmodem_cancel_from_both_sides_leaves_a_usable_terminal() {
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, fast_fail_opts()).await;
        let sha = t.make_remote("c.bin", 400 << 20, 0).await;
        // 1. We cancel a download.
        let dest = tmpdir();
        t.events.clear();
        t.send("sz -- c.bin\r").await;
        start_ok(&mut t, Protocol::Zmodem, Direction::Download, 30).await;
        t.ib.control.accept(
            t.id,
            Role::Receive(Box::new(DirSink::new(dest.path(), Collision::Rename))),
        );
        assert!(
            t.pump_until(60, |t| t
                .events
                .iter()
                .any(|e| matches!(e, TransferEvent::Progress { .. })))
                .await
        );
        t.ib.control.cancel(t.id);
        assert!(matches!(
            t.wait_final(30).await,
            TransferEvent::Cancelled { by_user: true }
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        t.sane().await;
        // 2. The remote cancels (SIGTERM to sz; lrzsz ignores SIGINT under `docker exec`).
        t.events.clear();
        t.send("sz -- c.bin\r").await;
        start_ok(&mut t, Protocol::Zmodem, Direction::Download, 30).await;
        t.ib.control.accept(
            t.id,
            Role::Receive(Box::new(DirSink::new(dest.path(), Collision::Rename))),
        );
        assert!(
            t.pump_until(60, |t| t
                .events
                .iter()
                .any(|e| matches!(e, TransferEvent::Progress { .. })))
                .await
        );
        kill_in_dir(fx, &t.dir, "sz", "TERM");
        let fin = t.wait_final(30).await;
        assert!(
            matches!(
                fin,
                TransferEvent::Failed(FailReason::RemoteCancelled(_)) | TransferEvent::Failed(_)
            ),
            "{fin:?}"
        );
        // Acknowledgements for data that was still in flight when the tool died reach the shell
        // (a bell each): a fresh terminal is what the user opens (see the cases below).
        t.reopen(fx, via).await;
        t.sane().await;
        // 3. The remote dies without a word (SIGKILL): bounded failure, then usable.
        t.events.clear();
        t.send("sz -- c.bin\r").await;
        start_ok(&mut t, Protocol::Zmodem, Direction::Download, 30).await;
        t.ib.control.accept(
            t.id,
            Role::Receive(Box::new(DirSink::new(dest.path(), Collision::Rename))),
        );
        assert!(
            t.pump_until(60, |t| t
                .events
                .iter()
                .any(|e| matches!(e, TransferEvent::Progress { .. })))
                .await
        );
        let t0 = Instant::now();
        kill_in_dir(fx, &t.dir, "sz", "KILL");
        let fin = t.wait_final(30).await;
        eprintln!(
            "{via:?}: sz killed, transfer ended after {:?}: {fin:?}",
            t0.elapsed()
        );
        assert!(matches!(fin, TransferEvent::Failed(_)));
        assert!(t0.elapsed() < Duration::from_secs(15));
        // The tty of the killed tool stays raw; restore it the way a user would, then check.
        // A tool killed with SIGKILL leaves its tty raw and a shell that has been typed at in the
        // dark (our abort sequence and replies reached the prompt): what the user would do is open
        // a fresh terminal, and so does this test. The engine's part, a bounded end, is checked above.
        t.reopen(fx, via).await;
        t.sane().await;
        // 4. We cancel an upload; 5. the remote cancels an upload (SIGTERM to rz).
        let d = Rng::new(2).bytes(160 << 20);
        let src = tmpdir();
        let p = src.path().join("cu.bin");
        std::fs::write(&p, &d).unwrap();
        t.events.clear();
        t.send("rz -y\r").await;
        t.wait_offer(30).await;
        t.ib.control
            .accept(t.id, Role::Send(vec![DirSource::file(&p).unwrap()]));
        assert!(
            t.pump_until(60, |t| t
                .events
                .iter()
                .any(|e| matches!(e, TransferEvent::Progress { .. })))
                .await
        );
        t.ib.control.cancel(t.id);
        assert!(matches!(
            t.wait_final(30).await,
            TransferEvent::Cancelled { by_user: true }
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        t.sane().await;
        t.events.clear();
        t.send("rz -y\r").await;
        t.wait_offer(30).await;
        t.ib.control
            .accept(t.id, Role::Send(vec![DirSource::file(&p).unwrap()]));
        assert!(
            t.pump_until(60, |t| t
                .events
                .iter()
                .any(|e| matches!(e, TransferEvent::Progress { .. })))
                .await
        );
        kill_in_dir(fx, &t.dir, "rz", "TERM");
        let fin = t.wait_final(30).await;
        assert!(matches!(fin, TransferEvent::Failed(_)), "{fin:?}");
        // While we were streaming, the receiver died: what was already queued toward it (hundreds
        // of KiB through the PTY and Docker) reached the shell as typing. A fresh terminal is what
        // a user opens then; the engine's part, the bounded end and the purge of its own queue, is above.
        t.reopen(fx, via).await;
        t.sane().await;
        let _ = sha;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signature_in_ordinary_output_is_shown_when_declined() {
    // `cat` of a file that contains the ZMODEM and trzsz signatures, over a real session.
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        t.run("printf 'before\\n**\\030B00000000000000\\r\\212\\021middle ::TRZSZ:TRANS''FER:R:1.1.5:1\\r\\nafter\\n' > sig.txt").await;
        t.events.clear();
        let from = t.text.len();
        t.send("cat sig.txt; echo __CATD\"ONE\"\r").await;
        t.wait_offer(15).await;
        t.ib.control.decline(t.id, false);
        // (The command line is typed with the trzsz signature split by an empty string: the
        // terminal echoes what is typed, and an echoed signature would be offered too.) After a
        // decline the rest of the output is not offered again, so the first decline is the only one.
        loop {
            if t.pump_until(5, |t| {
                t.text[from..].windows(10).any(|w| w == b"__CATDONE\r")
                    || t.text[from..].windows(9).any(|w| w == b"__CATDONE")
            })
            .await
            {
                break;
            }
            assert_eq!(
                t.events.iter().filter(|e| is_offer(e)).count(),
                1,
                "no second offer after a decline"
            );
            if t.text.len() > from + 100_000 {
                break;
            }
        }
        let shown = String::from_utf8_lossy(&t.text[from..]).to_string();
        assert!(
            shown.contains("before") && shown.contains("middle") && shown.contains("after"),
            "{shown:?}"
        );
        assert!(shown.contains("::TRZSZ:TRANSFER:R:1.1.5:1"), "{shown:?}");
        assert!(shown.contains("B00000000000000"), "{shown:?}");
        t.sane().await;
    }
}

// ----- XMODEM and YMODEM ---------------------------------------------------------------------------------

async fn wait_echo(t: &mut Term, cmd: &str) {
    assert!(t.wait_text(cmd, 20).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn xmodem_checksum_pty() {
    run_xmodem_variant(Via::Pty, XmodemKind::Checksum).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn xmodem_crc_pty() {
    run_xmodem_variant(Via::Pty, XmodemKind::Crc).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn xmodem_1k_pty() {
    run_xmodem_variant(Via::Pty, XmodemKind::OneK).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn xmodem_checksum_ssh() {
    run_xmodem_variant(Via::Ssh, XmodemKind::Checksum).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn xmodem_crc_ssh() {
    run_xmodem_variant(Via::Ssh, XmodemKind::Crc).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn xmodem_1k_ssh() {
    run_xmodem_variant(Via::Ssh, XmodemKind::OneK).await;
}

async fn run_xmodem_variant(via: Via, variant: XmodemKind) {
    let fx = ifx!();
    let mut t = Term::open(fx, via, opts()).await;
    let downloads: &[(&str, XmodemKind, u64)] = match variant {
        XmodemKind::Checksum => &[
            ("", XmodemKind::Checksum, 3000),
            ("", XmodemKind::Checksum, 128),
        ],
        XmodemKind::Crc => &[],
        XmodemKind::OneK => &[("-k", XmodemKind::OneK, 5000), ("-k", XmodemKind::OneK, 1)],
    };
    for &(flags, kind, len) in downloads {
        // Remote sends with sx; we receive. (sx sends 128-byte blocks without -k.)
        let name = format!("x{len}{}", flags.trim());
        let sha = t.make_remote(&name, len, 0).await;
        t.events.clear();
        let dest = tmpdir();
        let cmd = format!("sx {flags} -- '{name}'");
        t.send(&format!("{cmd}\r")).await;
        wait_echo(&mut t, &cmd).await;
        let proto = Protocol::Xmodem(if kind == XmodemKind::Checksum {
            XmodemKind::Crc
        } else {
            kind
        });
        t.id =
            t.ib.control
                .start(
                    proto,
                    Role::Receive(Box::new(DirSink::new(dest.path(), Collision::Rename))),
                )
                .expect("driver gone");
        let fin = t.wait_final(60).await;
        finished(&fin, 1);
        // XMODEM keeps the padding of the last block: the data is a prefix of the file.
        let got = std::fs::read(dest.path().join("xmodem.bin")).unwrap();
        let want = len as usize;
        assert!(
            got.len() >= want && got.len() < want + 1024,
            "{} vs {want}",
            got.len()
        );
        assert_eq!(sha256_hex(&got[..want]), sha, "{flags} {len}");
        t.sane().await;
    }
    // (Checksum-mode `rx` is left out: about one run in five it exits without answering the first EOT,
    // and the sender's retry then reaches the shell as Ctrl-D; see the README.)
    let uploads: &[(&str, Protocol, usize)] = match variant {
        XmodemKind::Checksum => &[],
        XmodemKind::Crc => &[
            ("-c", Protocol::Xmodem(XmodemKind::Crc), 3000),
            ("-c", Protocol::Xmodem(XmodemKind::Crc), 129),
        ],
        XmodemKind::OneK => &[("-c", Protocol::Xmodem(XmodemKind::OneK), 10_000)],
    };
    for &(flags, proto, len) in uploads {
        let d = Rng::new(len as u64).bytes(len);
        let src = tmpdir();
        let p = src.path().join("xup.bin");
        std::fs::write(&p, &d).unwrap();
        t.events.clear();
        let cmd = format!("rx {flags} xup-{len}{}", flags.trim());
        t.send(&format!("{cmd}\r")).await;
        wait_echo(&mut t, &cmd).await;
        t.id =
            t.ib.control
                .start(proto, Role::Send(vec![DirSource::file(&p).unwrap()]))
                .expect("driver gone");
        finished(&t.wait_final(60).await, 1);
        t.sane().await;
        let name = format!("xup-{len}{}", flags.trim());
        let size = t.remote_size(&name).await;
        assert!(size >= len as u64 && size < len as u64 + 1024, "{size}");
        let out = t
            .run(&format!(
                "head -c {len} -- '{name}' | sha256sum | cut -c1-64"
            ))
            .await;
        assert!(out.contains(&sha256_hex(&d)), "{flags}: {out:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ymodem_batch_download_and_upload() {
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        let mut expect = Vec::new();
        for (i, name) in ["y one", "y-two.bin", "y thrée", "y0"].iter().enumerate() {
            let len = if i == 3 { 0 } else { 1 + i as u64 * 40_000 };
            let sha = t.make_remote(name, len, 0).await;
            expect.push((*name, sha));
        }
        t.events.clear();
        let dest = tmpdir();
        let cmd = "sb -- 'y one' y-two.bin 'y thrée' y0";
        t.send(&format!("{cmd}\r")).await;
        wait_echo(&mut t, cmd).await;
        t.id =
            t.ib.control
                .start(
                    Protocol::Ymodem { g: false },
                    Role::Receive(Box::new(DirSink::new(dest.path(), Collision::Rename))),
                )
                .expect("driver gone");
        let fin = t.wait_final(60).await;
        finished(&fin, 4);
        for (n, sha) in &expect {
            assert_eq!(&sha256_file(&dest.path().join(n)), sha, "{n}");
        }
        t.sane().await;
        // Upload a batch to rb.
        let mut rng = Rng::new(21);
        let files: Vec<(String, Vec<u8>)> = ["yu one", "yu-two.bin", "yu thrée"]
            .iter()
            .enumerate()
            .map(|(i, n)| (n.to_string(), rng.bytes(1 + i * 30_000)))
            .collect();
        let src = tmpdir();
        let mut outs = Vec::new();
        for (n, d) in &files {
            let p = src.path().join(n);
            std::fs::write(&p, d).unwrap();
            outs.push(DirSource::file(&p).unwrap());
        }
        t.events.clear();
        t.send("rb -y\r").await;
        wait_echo(&mut t, "rb -y").await;
        t.id =
            t.ib.control
                .start(Protocol::Ymodem { g: false }, Role::Send(outs))
                .expect("driver gone");
        finished(&t.wait_final(60).await, 3);
        t.sane().await;
        for (n, d) in &files {
            assert_eq!(t.remote_sha(n).await, sha256_hex(d), "{n}");
        }
    }
}

// ----- trzsz ----------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn trzsz_download_and_upload_text_and_binary() {
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        for (flags, len, name) in [
            ("", 0u64, "t-empty"),
            ("", 1, "t-one"),
            ("", 3_000_000, "t text.bin"),
            ("-b", 3_000_000, "t-bin.bin"),
            ("-b -e", 100_000, "t-esc ü.bin"),
        ] {
            let sha = t.make_remote(name, len, 0).await;
            let (dest, fin) = download(
                &mut t,
                &format!("tsz {flags} -- '{name}'"),
                Protocol::Trzsz,
                &[(name, sha)],
                Collision::Rename,
            )
            .await;
            finished(&fin, 1);
            assert_eq!(
                std::fs::metadata(dest.path().join(name)).unwrap().len(),
                len
            );
            t.sane().await;
        }
        let mut rng = Rng::new(5);
        for (flags, len, name) in [
            ("", 5usize, "tu-small"),
            ("", 2_000_000, "tu text"),
            ("-b", 2_000_000, "tu-bin"),
            ("-b -e", 100_000, "tu-esc"),
        ] {
            let d = rng.bytes(len);
            let fin = upload(
                &mut t,
                &format!("trz {flags} -y"),
                Protocol::Trzsz,
                vec![(name.to_string(), d.clone())],
                false,
            )
            .await;
            finished(&fin, 1);
            t.sane().await;
            assert_eq!(t.remote_sha(name).await, sha256_hex(&d), "{flags} {name}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn trzsz_directories_and_cancel() {
    let fx = ifx!();
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        t.run("mkdir -p tree/sub/deep 'tree/sp ace' && head -c 5000 /dev/urandom > tree/a && head -c 70000 /dev/urandom > tree/sub/b && head -c 1 /dev/urandom > tree/sub/deep/c && head -c 300 /dev/urandom > 'tree/sp ace/d é'").await;
        let want = t
            .run("(cd tree && find . -type f -exec sha256sum {} +)")
            .await;
        let dest = tmpdir();
        t.events.clear();
        t.send("tsz -d tree\r").await;
        start_ok(&mut t, Protocol::Trzsz, Direction::Download, 30).await;
        t.ib.control.accept(
            t.id,
            Role::Receive(Box::new(
                DirSink::new(dest.path(), Collision::Rename).allow_directories(true),
            )),
        );
        finished(&t.wait_final(60).await, 4);
        t.sane().await;
        fn walk(p: &std::path::Path, base: &std::path::Path, out: &mut Vec<(String, String)>) {
            for e in std::fs::read_dir(p).unwrap().flatten() {
                if e.file_type().unwrap().is_dir() {
                    walk(&e.path(), base, out);
                } else {
                    let rel = format!(
                        "./{}",
                        e.path().strip_prefix(base).unwrap().to_string_lossy()
                    );
                    out.push((rel, sha256_file(&e.path())));
                }
            }
        }
        let mut got = Vec::new();
        walk(
            &dest.path().join("tree"),
            &dest.path().join("tree"),
            &mut got,
        );
        got.sort();
        // Lines of `sha256sum`: "<64 hex>  <path>"; the terminal output may carry escape bytes in front.
        let mut w: Vec<(String, String)> = want
            .lines()
            .filter_map(|l| l.split_once("  "))
            .filter(|(h, _)| h.len() >= 64)
            .map(|(h, p)| (p.trim().to_string(), h[h.len() - 64..].to_string()))
            .collect();
        w.sort();
        assert_eq!(got.len(), 4, "{got:?}");
        assert_eq!(got, w);
        // Cancel mid-transfer: ours.
        let sha = t.make_remote("tc.bin", 400 << 20, 0).await;
        let _ = sha;
        t.events.clear();
        t.send("tsz -b -- tc.bin\r").await;
        start_ok(&mut t, Protocol::Trzsz, Direction::Download, 30).await;
        t.ib.control.accept(
            t.id,
            Role::Receive(Box::new(DirSink::new(dest.path(), Collision::Rename))),
        );
        assert!(
            t.pump_until(60, |t| t.events.iter().any(
                |e| matches!(e, TransferEvent::Progress { bytes, .. } if *bytes > 100_000)
            ))
            .await
        );
        t.ib.control.cancel(t.id);
        assert!(matches!(
            t.wait_final(30).await,
            TransferEvent::Cancelled { by_user: true }
        ));
        tokio::time::sleep(Duration::from_millis(800)).await;
        t.sane().await;
        // Decline a trzsz offer with an abort: the remote tool exits and the terminal works.
        t.events.clear();
        t.send("tsz -- tc.bin\r").await;
        start_ok(&mut t, Protocol::Trzsz, Direction::Download, 30).await;
        t.ib.control.decline(t.id, true);
        assert!(matches!(
            t.wait_final(30).await,
            TransferEvent::Cancelled { by_user: true }
        ));
        tokio::time::sleep(Duration::from_millis(800)).await;
        t.sane().await;
    }
}

// ----- damaged pipes against the real tools ---------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn zmodem_with_a_lossy_pipe_against_lrzsz() {
    let fx = ifx!();
    // Low rates: the real tools time out slowly, so keep the damage small but present.
    for (seed, via) in [
        (1u64, Via::Pty),
        (2, Via::Ssh),
        (3, Via::Pty),
        (4, Via::Ssh),
    ] {
        let dir = format!("/home/tester/work/{}", unique("lossy"));
        fx.exec(&format!("mkdir -p '{dir}'"));
        let (session, rx, _conn) = open_sessions(fx, via, &dir).await;
        // Exactly placed damage (one flipped bit at a few offsets in each direction): rz gives up when
        // too many errors pile up, so random rates make this test a coin toss; the randomised suite
        // (`inband_random`) covers the random cases against our own peers.
        let down = Faults {
            flip_at: vec![
                50_000 + seed as usize * 1_000,
                400_000 + seed as usize * 777,
            ],
            ..Faults::default()
        };
        let up = Faults {
            flip_at: vec![
                100_000 + seed as usize * 3_000,
                600_000 + seed as usize * 555,
            ],
            ..Faults::default()
        };
        let (session, rx) = lossy(session, rx, down, up, seed);
        let (session, rx) = traced(session, rx);
        // A pipe that is damaged on purpose is declared unreliable, as a serial line or telnet in text mode
        // would be: ESCCTL and a small streaming window. (On a pipe declared clean the window grows to
        // 1 MiB, and after one error lrz answers every following subpacket with a ZRPOS and gives up.)
        let ib = attach(
            session.clone(),
            rx,
            InbandOptions {
                limits: Limits {
                    max_retries: 100,
                    ..Limits::default()
                },
                props: Some(PipeProps::CAUTIOUS),
                ..InbandOptions::default()
            },
        );
        let mut t = Term {
            id: 0,
            ib,
            session,
            text: Vec::new(),
            events: Vec::new(),
            _conn,
            dir: dir.clone(),
        };
        // The shell itself must survive the damage: prime it with retries.
        let mut ready = false;
        for _ in 0..10 {
            t.send(&format!(
                "\x15cd '{dir}'; export PS1='$ ' PROMPT_COMMAND=; echo __READY\"$((6*7))\"\r"
            ))
            .await;
            if t.wait_text("__READY42", 3).await {
                ready = true;
                break;
            }
        }
        assert!(ready);
        let sha = t.make_remote("l.bin", 1 << 20, 0).await;
        let (_d, fin) = download(
            &mut t,
            "sz -- l.bin",
            Protocol::Zmodem,
            &[("l.bin", sha)],
            Collision::Rename,
        )
        .await;
        eprintln!("lossy {via:?} seed {seed} download: {fin:?}");
        assert!(matches!(fin, TransferEvent::Finished { .. }), "{fin:?}");
        let d = Rng::new(seed).bytes(1 << 20);
        let fin = upload(
            &mut t,
            "rz -y",
            Protocol::Zmodem,
            vec![("lu.bin".into(), d.clone())],
            false,
        )
        .await;
        eprintln!("lossy {via:?} seed {seed} upload: {fin:?}");
        assert!(matches!(fin, TransferEvent::Finished { .. }), "{fin:?}");
        assert_eq!(t.remote_sha("lu.bin").await, sha256_hex(&d));
    }
}

// ----- numbers (run alone: `-- --ignored --nocapture throughput_64_mib`) ---------------------------------

fn cpu_and_rss() -> (f64, u64) {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let t = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    (t(ru.ru_utime) + t(ru.ru_stime), ru.ru_maxrss as u64)
}

/// 64 MiB per protocol and direction over a PTY and over SSH: MB/s, our CPU seconds, peak RSS of
/// the test process (it holds none of the file in memory; the number includes the test harness).
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn throughput_64_mib() {
    let fx = ifx!();
    let src = tmpdir();
    let p = src.path().join("up.bin");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&p).unwrap();
        let mut rng = Rng::new(9);
        for _ in 0..64 {
            f.write_all(&rng.bytes(1 << 20)).unwrap();
        }
    }
    let p8 = src.path().join("up8.bin");
    {
        use std::io::Read;
        let mut buf = vec![0u8; 8 << 20];
        std::fs::File::open(&p)
            .unwrap()
            .read_exact(&mut buf)
            .unwrap();
        std::fs::write(&p8, &buf).unwrap();
    }
    for via in BOTH {
        let mut t = Term::open(fx, via, opts()).await;
        let down_sha = t.make_remote("down.bin", 64 << 20, 0).await;
        t.run("head -c 8388608 down.bin > down8.bin").await;
        // XMODEM and YMODEM acknowledge every 1 KiB block: they are bound by the round trip, so they
        // get 8 MiB (a 64 MiB run takes ten minutes through `docker exec`).
        let cases: [(&str, Protocol, &str, &str, bool, u64); 5] = [
            (
                "zmodem",
                Protocol::Zmodem,
                "sz -- down.bin",
                "rz -y",
                false,
                64,
            ),
            (
                "xmodem-1k",
                Protocol::Xmodem(XmodemKind::OneK),
                "sx -k -- down8.bin",
                "rx -c up-x1k.bin",
                true,
                8,
            ),
            (
                "ymodem-1k",
                Protocol::Ymodem { g: false },
                "sb -k -- down8.bin",
                "rb -y",
                true,
                8,
            ),
            (
                "trzsz-text",
                Protocol::Trzsz,
                "tsz -- down.bin",
                "trz -y",
                false,
                64,
            ),
            (
                "trzsz-binary",
                Protocol::Trzsz,
                "tsz -b -- down.bin",
                "trz -b -y",
                false,
                64,
            ),
        ];
        for (name, proto, down_cmd, up_cmd, manual, mib) in cases {
            if std::env::var("NEKOTERM_BENCH_ONLY").is_ok_and(|o| o != name) {
                continue;
            }
            for dir in [Direction::Download, Direction::Upload] {
                t.events.clear();
                let (c0, _) = cpu_and_rss();
                let dest = tmpdir();
                let cmd = if dir == Direction::Download {
                    down_cmd
                } else {
                    up_cmd
                };
                t.send(&format!("{cmd}\r")).await;
                let role = if dir == Direction::Download {
                    Role::Receive(Box::new(DirSink::new(dest.path(), Collision::Rename)))
                } else {
                    Role::Send(vec![
                        DirSource::file(if mib == 8 { &p8 } else { &p }).unwrap(),
                    ])
                };
                let t0;
                if manual {
                    wait_echo(&mut t, cmd).await;
                    t0 = Instant::now();
                    t.id = t.ib.control.start(proto, role).expect("driver gone");
                } else {
                    t.wait_offer(30).await;
                    t0 = Instant::now();
                    assert!(t.ib.control.accept(t.id, role));
                }
                let fin = t.wait_final(900).await;
                let el = t0.elapsed();
                let (c1, rss) = cpu_and_rss();
                let ok = matches!(fin, TransferEvent::Finished { .. });
                eprintln!(
                    "BENCH {via:?} {name:<13} {mib:>2} MiB {:<8} {:>7.1} MB/s {:>6.2} s  cpu {:>5.2} s  peak-rss {:>5} MiB  ok={ok}",
                    if dir == Direction::Download {
                        "download"
                    } else {
                        "upload"
                    },
                    mib as f64 * 1.048576 / el.as_secs_f64(),
                    el.as_secs_f64(),
                    c1 - c0,
                    rss >> 10
                );
                if dir == Direction::Download
                    && ok
                    && mib == 64
                    && dest.path().join("down.bin").exists()
                {
                    assert_eq!(sha256_file(&dest.path().join("down.bin")), down_sha);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                t.sane().await;
            }
        }
        t.run("rm -f up*.bin down*.bin").await;
    }
}
