//! The Eternal Terminal client against a real `etserver` (tests/fixture/resilient-fixture.sh), through a relay that can
//! delay, silence and cut the TCP connection. A missing fixture fails the tests unless `NEKOTERM_RESILIENT_TESTS=skip`.
//!
//! One server serves them all and one test restarts it, so they take turns.
//!
//! `cargo test --release -p nekoterm-core --features resilient --test et -- --ignored --nocapture` prints the echo
//! latency.
#![cfg(feature = "resilient")]

mod common;
#[path = "resilient_common/relay.rs"]
mod relay;

use bytes::Bytes;
use common::{Script, connect};
use nekoterm_core::resilient::bootstrap::{Bind, StartRequest, Started, Transport, start};
use nekoterm_core::resilient::{EtCredentials, EtOptions, LinkPhase, connect_et};
use nekoterm_core::ssh::{AuthMethod, ConnectOptions, SshConnection};
use nekoterm_core::stream::{ByteSession, NoticeKind, SessionEnd, SessionEvent, StateChange};
use relay::TcpRelay;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, MutexGuard, mpsc};
use zeroize::Zeroizing;

const SOON: Duration = Duration::from_secs(40);

struct Fixture(HashMap<String, String>);

impl Fixture {
    fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", |v| v)
    }

    fn port(&self, name: &str) -> u16 {
        self.get(name).parse().expect("a port")
    }

    /// Run a script in the container as root and return what it printed.
    fn sh(&self, script: &str) -> String {
        let out = Command::new(self.get("FIXTURE_RUNTIME"))
            .args(["exec", self.get("RESILIENT_CONTAINER"), "sh", "-c", script])
            .output()
            .expect("the container runtime");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn etserver_alive(&self) -> bool {
        // `etserver` started by `/entrypoint.sh` can linger as a zombie (`Z`) after aborting;
        // `pgrep` matches zombies, so check for a non-zombie process.
        !self
            .sh("ps -eo stat=,comm= | awk '$1 !~ /^Z/ && $2 == \"etserver\" { print }'")
            .trim()
            .is_empty()
    }

    fn start_daemon(&self) {
        let ok = Command::new(self.get("FIXTURE_RUNTIME"))
            .args([
                "exec",
                "-d",
                self.get("RESILIENT_CONTAINER"),
                "sh",
                "-c",
                "exec etserver --cfgfile=/etc/et.cfg >>/tmp/etserver.out 2>&1",
            ])
            .status()
            .expect("the container runtime");
        assert!(ok.success());
        for _ in 0..50 {
            if self.etserver_alive()
                && self
                    .sh("bash -c 'exec 3<>/dev/tcp/127.0.0.1/2022' 2>/dev/null && echo ok")
                    .trim()
                    == "ok"
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// A version 6 server cannot tell an exit status, cannot be told to end a session and does not resume after a
    /// restart. The fixture has version 7; these tests also run against an image with 6.2.11
    /// (`NEKOTERM_RESILIENT_IMAGE` with `NEKOTERM_FIXTURE_REUSE_IMAGE=1`).
    fn version6(&self) -> bool {
        self.sh("etserver --version 2>&1").contains("version 6.")
    }

    async fn ssh(&self) -> SshConnection {
        let dir = PathBuf::from(self.get("FIXTURE_DIR"));
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut o = ConnectOptions::new("127.0.0.1", self.port("PORT_SSH"), "tester");
        o.target.auth = vec![AuthMethod::PublicKey];
        o.target.identities_only = true;
        o.target.identity_files = vec![dir.join("keys/id_ed25519")];
        o.target.agent_socket = Some(PathBuf::from("/nonexistent/agent.sock"));
        o.known_hosts = Some(tmp.path().join("known_hosts"));
        o.connect_timeout_secs = 10;
        connect(&o, &Arc::new(Script::new().accepting()))
            .await
            .expect("connect")
    }

    /// A new session's credentials, as the app gets them.
    async fn credentials(&self) -> EtCredentials {
        let conn = self.ssh().await;
        let r = StartRequest {
            transport: Transport::Et,
            server_path: None,
            udp_ports: (0, 0),
            bind: Bind::SshAddress,
            term: "xterm-256color",
            env: &[],
            command: None,
        };
        match start(&conn, &r, Arc::new(AtomicBool::new(false))).await {
            Ok(Started::Et { creds }) => creds,
            other => panic!("{other:?}"),
        }
    }

    fn relay(&self, delay: Duration) -> TcpRelay {
        let server = ([127, 0, 0, 1], self.port("PORT_ET")).into();
        TcpRelay::start(server, delay).expect("relay")
    }
}

async fn fixture() -> Option<(&'static Fixture, MutexGuard<'static, ()>)> {
    static FIXTURE: OnceLock<Option<Fixture>> = OnceLock::new();
    static TURN: OnceLock<Mutex<()>> = OnceLock::new();
    let turn = TURN.get_or_init(Mutex::default).lock().await;
    let f = FIXTURE.get_or_init(|| {
        if std::env::var("NEKOTERM_RESILIENT_TESTS").is_ok_and(|v| v == "skip") {
            eprintln!("SKIP (NEKOTERM_RESILIENT_TESTS=skip)");
            return None;
        }
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/resilient-fixture.sh");
        let out = Command::new("bash")
            .arg(script)
            .arg("start")
            .output()
            .expect("bash");
        assert!(
            out.status.success(),
            "the fixture did not start (NEKOTERM_RESILIENT_TESTS=skip skips these tests): {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let env = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, v)| (k.into(), v.into())))
            .collect();
        Some(Fixture(env))
    });
    f.as_ref().map(|f| (f, turn))
}

macro_rules! fx {
    () => {
        match fixture().await {
            Some(f) => f,
            None => return,
        }
    };
}

/// A session and everything it has said.
struct Tab {
    s: Box<dyn ByteSession>,
    events: mpsc::Receiver<SessionEvent>,
    out: Vec<u8>,
    notices: Vec<NoticeKind>,
    phases: Vec<LinkPhase>,
    end: Option<SessionEnd>,
}

impl Tab {
    fn open(creds: EtCredentials, addr: std::net::SocketAddr) -> Tab {
        let (s, events) = connect_et(EtOptions {
            addr,
            creds,
            cols: 80,
            rows: 24,
            env: vec![("NK_ET".into(), "from the bookmark".into())],
            keepalive: Duration::from_secs(2),
        });
        Tab {
            s,
            events,
            out: Vec::new(),
            notices: Vec::new(),
            phases: Vec::new(),
            end: None,
        }
    }

    /// A shell that is ready, with its start-up text gone.
    async fn ready(creds: EtCredentials, addr: std::net::SocketAddr) -> Tab {
        let mut t = Tab::open(creds, addr);
        t.until("the connection", |t| {
            t.phases.last() == Some(&LinkPhase::Connected)
        })
        .await;
        t.type_line("echo rea''dy").await;
        t.expect("ready\r\n").await;
        t.out.clear();
        t
    }

    fn take(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::Data(b) => self.out.extend_from_slice(&b),
            SessionEvent::Notice(n) => self.notices.push(n.kind),
            SessionEvent::StateChanged(StateChange::Link(p)) => self.phases.push(p),
            SessionEvent::End(end) => self.end = Some(end),
            _ => {}
        }
    }

    async fn until(&mut self, what: &str, done: impl Fn(&Tab) -> bool) {
        let started = Instant::now();
        while !done(self) {
            let left = SOON.saturating_sub(started.elapsed());
            match tokio::time::timeout(left, self.events.recv()).await {
                Ok(Some(e)) => self.take(e),
                other => panic!(
                    "waiting for {what}: {}; end {:?}, phases {:?}, output ends {:?}",
                    if other.is_err() { "too long" } else { "over" },
                    self.end,
                    self.phases,
                    String::from_utf8_lossy(&self.out[self.out.len().saturating_sub(600)..]),
                ),
            }
        }
    }

    /// Take what arrives for a while.
    async fn listen(&mut self, time: Duration) {
        let until = tokio::time::Instant::now() + time;
        while let Ok(Some(e)) = tokio::time::timeout_at(until, self.events.recv()).await {
            self.take(e);
        }
    }

    fn has(&self, text: &str) -> bool {
        self.out.windows(text.len()).any(|w| w == text.as_bytes())
    }

    async fn expect(&mut self, text: &str) {
        self.until(text, |t| t.has(text)).await;
    }

    async fn send(&mut self, bytes: Vec<u8>) {
        let mut write = self.s.write(Bytes::from(bytes));
        loop {
            tokio::select! {
                taken = &mut write => {
                    assert!(taken, "the input was refused");
                    return;
                }
                e = self.events.recv() => {
                    let e = e.expect("the session goes on");
                    match e {
                        SessionEvent::Data(b) => self.out.extend_from_slice(&b),
                        SessionEvent::End(end) => panic!("ended while writing: {end}"),
                        _ => {}
                    }
                }
            }
        }
    }

    async fn type_line(&mut self, line: &str) {
        self.send(format!("{line}\r").into_bytes()).await;
    }

    async fn ended(&mut self) -> SessionEnd {
        self.until("the end", |t| t.end.is_some()).await;
        self.end.clone().expect("ended")
    }

    /// The numbers that follow `prefix` on lines of their own, in order.
    fn numbers(&self, prefix: &str) -> Vec<u32> {
        String::from_utf8_lossy(&self.out)
            .split(['\r', '\n'])
            .filter_map(|l| l.strip_prefix(prefix)?.parse().ok())
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn typing_environment_resize_and_exit_code() {
    let (f, _turn) = fx!();
    let relay = f.relay(Duration::ZERO);
    let mut t = Tab::ready(f.credentials().await, relay.addr()).await;
    let want_env = if f.version6() {
        ""
    } else {
        "from the bookmark"
    };
    t.type_line("echo \"[$NK_ET]\"; stty size; echo $TERM")
        .await;
    t.expect(&format!("[{want_env}]\r\n24 80\r\nxterm-256color\r\n"))
        .await;
    t.s.resize(101, 33).expect("resize");
    // The size reaches the shell before what is typed after it.
    t.listen(Duration::from_millis(500)).await;
    t.type_line("stty size").await;
    t.expect("33 101\r\n").await;
    t.type_line("exit 7").await;
    let want = if f.version6() {
        SessionEnd::ClosedByRemote
    } else {
        SessionEnd::Exited(7)
    };
    assert_eq!(t.ended().await, want);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_megabyte_of_output_and_of_paste_arrive_whole() {
    let (f, _turn) = fx!();
    let relay = f.relay(Duration::ZERO);
    let mut t = Tab::ready(f.credentials().await, relay.addr()).await;

    t.type_line("seq -f 'line %.0f' 1 100000; echo do''ne")
        .await;
    t.expect("done\r\n").await;
    assert!(t.out.len() > 1024 * 1024);
    assert_eq!(t.numbers("line "), (1..=100_000).collect::<Vec<_>>());
    t.out.clear();

    // Short lines: a terminal in line mode takes no longer ones.
    let paste: String = (0..11_000).map(|i| format!("{i:090}\n")).collect();
    assert!(paste.len() > 1_000_000);
    let want: String = Sha256::digest(paste.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    t.type_line("stty -echo; echo rea''dy; cat >/tmp/nk-paste; stty echo; sha256sum /tmp/nk-paste")
        .await;
    t.expect("ready").await;
    let started = Instant::now();
    t.send(paste.replace('\n', "\r").into_bytes()).await;
    // Ctrl-D.
    t.send(vec![4]).await;
    t.expect(&want).await;
    println!("a paste of {} bytes: {:?}", paste.len(), started.elapsed());
}

/// A small generator, so that a failing run can be repeated.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cuts_in_both_directions_lose_and_repeat_nothing() {
    let (f, _turn) = fx!();
    let relay = f.relay(Duration::from_millis(3));
    let mut t = Tab::ready(f.credentials().await, relay.addr()).await;
    t.type_line("stty -echo").await;
    // The server writes on its own while it answers what is typed.
    t.type_line(
        "(for i in $(seq 1 600); do echo out $i; sleep 0.02; done) & \
         echo loo''ping; while read n; do [ $n = 0 ] && break; echo got $n; done; wait; echo fin''ished",
    )
    .await;
    // Typed before the shell reads it, a return stays a return: the terminal is still the line editor's then.
    t.expect("looping").await;
    let mut r = Random(0x1234_5678_9abc_def1);
    let mut cuts = 0;
    let mut next = 1;
    for round in 0..40 {
        for _ in 0..r.below(8) + 1 {
            t.type_line(&next.to_string()).await;
            next += 1;
        }
        t.listen(Duration::from_millis(r.below(120))).await;
        relay.cut();
        cuts += 1;
        // Some cuts hit a connection that is still being recovered.
        let pause = if round % 4 == 0 {
            1000 + r.below(60)
        } else {
            r.below(1500)
        };
        t.listen(Duration::from_millis(pause)).await;
    }
    t.type_line("0").await;
    t.expect("finished").await;
    assert_eq!(t.numbers("got "), (1..next).collect::<Vec<_>>());
    assert_eq!(t.numbers("out "), (1..=600).collect::<Vec<_>>());
    assert!(relay.accepted() > 10, "{}", relay.accepted());
    println!("{cuts} cuts, {} connections", relay.accepted());
    assert!(t.end.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn thirty_seconds_of_silence() {
    let (f, _turn) = fx!();
    let relay = f.relay(Duration::ZERO);
    let mut t = Tab::ready(f.credentials().await, relay.addr()).await;
    t.type_line("sleep 10; echo while_si''lent").await;
    t.listen(Duration::from_millis(500)).await;
    relay.set_silent(true);
    t.listen(Duration::from_secs(5)).await;
    assert!(
        t.phases
            .iter()
            .any(|p| matches!(p, LinkPhase::Reconnecting { .. })),
        "{:?}",
        t.phases
    );
    t.type_line("echo typed_si''lent").await;
    t.listen(Duration::from_secs(25)).await;
    assert!(!t.has("typed_silent"));
    relay.set_silent(false);
    t.expect("while_silent").await;
    t.expect("typed_silent\r\n").await;
    assert_eq!(t.phases.last(), Some(&LinkPhase::Connected));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_daemon_keeps_the_shell_and_says_what_may_be_gone() {
    let (f, _turn) = fx!();
    let relay = f.relay(Duration::ZERO);
    let mut t = Tab::ready(f.credentials().await, relay.addr()).await;
    if f.version6() {
        // The shell ends with the daemon it was registered with: the session ends and says so.
        f.sh("pkill -x etserver");
        t.listen(Duration::from_secs(3)).await;
        f.start_daemon();
        let end = t.ended().await;
        println!("version 6 after a restart of the daemon: {end}");
        return;
    }
    t.type_line("KEPT=same-sh''ell").await;
    t.listen(Duration::from_millis(500)).await;
    f.sh("pkill -x etserver");
    t.listen(Duration::from_secs(5)).await;
    assert!(
        matches!(t.phases.last(), Some(LinkPhase::Reconnecting { .. })),
        "{:?}",
        t.phases
    );
    assert!(t.end.is_none());
    t.type_line("echo \"$KEPT\"").await;
    f.start_daemon();
    t.expect("same-shell\r\n").await;
    assert_eq!(t.notices, [NoticeKind::TextMayBeMissing]);
    // Both directions go on counting from the reset.
    t.type_line("seq -f 'after %.0f' 1 500").await;
    t.expect("after 500\r\n").await;
    relay.cut();
    t.type_line("echo once_mo''re").await;
    t.expect("once_more\r\n").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_that_is_gone_ends_the_session() {
    let (f, _turn) = fx!();
    let relay = f.relay(Duration::ZERO);
    let mut t = Tab::ready(f.credentials().await, relay.addr()).await;
    relay.set_silent(true);
    // Kill the shell while we cannot be told.
    t.s.try_write(Bytes::from_static(b"\r"));
    f.sh("pkill -9 -x etterminal");
    relay.set_silent(false);
    relay.cut();
    let end = t.ended().await;
    if f.version6() {
        // Version 6 sends no exit status; a gone shell and a clean exit look the same (`INVALID_KEY`).
        assert_eq!(end, SessionEnd::ClosedByRemote);
    } else {
        assert!(
            matches!(&end, SessionEnd::Failed(why) if why.contains("session")),
            "{end}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_key_is_refused() {
    let (f, _turn) = fx!();
    let v6 = f.version6();
    // A 6.2.11 daemon aborts on a wrong key; restart it even if an assertion fails so later tests
    // keep a live server.
    struct RestartIfV6<'a>(&'a Fixture, bool);
    impl Drop for RestartIfV6<'_> {
        fn drop(&mut self) {
            if self.1 && !self.0.etserver_alive() {
                self.0.start_daemon();
            }
        }
    }
    let _guard = RestartIfV6(f, v6);
    let relay = f.relay(Duration::ZERO);
    let mut creds = f.credentials().await;
    let mut key = *creds.passkey;
    key[0] ^= 1;
    creds.passkey = Zeroizing::new(key);
    let mut t = Tab::open(creds, relay.addr());
    let end = t.ended().await;
    // A 6.2.11 server does not answer a wrong key: its daemon stops.
    let want = if v6 { "never started" } else { "refused" };
    assert!(
        matches!(&end, SessionEnd::Failed(why) if why.contains(want)),
        "{end}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_listening_fails_after_ten_seconds() {
    let (f, _turn) = fx!();
    let creds = f.credentials().await;
    // A port that was just free.
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("a port");
    let started = Instant::now();
    let mut t = Tab::open(creds, addr);
    let end = t.ended().await;
    assert!(matches!(&end, SessionEnd::Faulted { .. }), "{end}");
    assert!(started.elapsed() >= Duration::from_secs(9));
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_ends_the_shell_on_the_server() {
    let (f, _turn) = fx!();
    let relay = f.relay(Duration::ZERO);
    for cut_first in [false, true] {
        let mut t = Tab::ready(f.credentials().await, relay.addr()).await;
        t.type_line("echo \"pid $$\"").await;
        t.until("the pid", |t| !t.numbers("pid ").is_empty()).await;
        let pid = t.numbers("pid ")[0];
        assert_eq!(f.sh(&format!("kill -0 {pid} && echo alive")), "alive\n");
        if cut_first {
            relay.cut();
        }
        t.s.close();
        assert_eq!(t.ended().await, SessionEnd::ClosedLocally);
        if f.version6() {
            assert_eq!(t.notices, [NoticeKind::ShellMayStillRun]);
            continue;
        }
        assert_eq!(t.notices, [], "cut first: {cut_first}");
        let mut alive = true;
        for _ in 0..50 {
            alive = f.sh(&format!("kill -0 {pid} 2>/dev/null && echo alive")) == "alive\n";
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!alive, "the shell is still there (cut first: {cut_first})");
    }
}

fn percentiles(mut times: Vec<Duration>) -> String {
    times.sort();
    let at = |p: usize| times[(times.len() - 1) * p / 100].as_secs_f64() * 1000.0;
    format!("median {:.1} ms, 95th {:.1} ms", at(50), at(95))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, not a check"]
async fn measure_echo_latency() {
    const KEYS: usize = 200;
    let (f, _turn) = fx!();
    for delay in [0, 5, 50] {
        let delay = Duration::from_millis(delay);
        let relay = f.relay(delay);
        let mut t = Tab::ready(f.credentials().await, relay.addr()).await;
        t.type_line("stty -icanon; exec cat >/dev/null").await;
        t.listen(Duration::from_secs(1)).await;
        let mut times = Vec::new();
        for _ in 0..KEYS {
            let have = t.out.len();
            let started = Instant::now();
            t.send(b"k".to_vec()).await;
            t.until("the echo", |t| t.out.len() > have).await;
            times.push(started.elapsed());
            t.listen(Duration::from_millis(5)).await;
        }
        println!(
            "Eternal Terminal, {:?} added each way: {}",
            delay,
            percentiles(times)
        );
        t.s.close();
        t.ended().await;

        // Plain SSH through the same kind of relay, to compare.
        let server = ([127, 0, 0, 1], f.port("PORT_SSH")).into();
        let relay = TcpRelay::start(server, delay).expect("relay");
        let dir = PathBuf::from(f.get("FIXTURE_DIR"));
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut o = ConnectOptions::new("127.0.0.1", relay.addr().port(), "tester");
        o.target.auth = vec![AuthMethod::PublicKey];
        o.target.identities_only = true;
        o.target.identity_files = vec![dir.join("keys/id_ed25519")];
        o.target.agent_socket = Some(PathBuf::from("/nonexistent/agent.sock"));
        o.known_hosts = Some(tmp.path().join("known_hosts"));
        let conn = connect(&o, &Arc::new(Script::new().accepting()))
            .await
            .expect("connect");
        let mut sh = common::shell(&conn).await;
        let line = b"stty -icanon; echo rea''dy; exec cat >/dev/null\r";
        assert!(sh.s.write(Bytes::from_static(line)).await);
        loop {
            match tokio::time::timeout(SOON, sh.rx.recv()).await {
                Ok(Some(nekoterm_core::ssh::ShellEvent::Data(b))) => {
                    sh.buf.push_str(&String::from_utf8_lossy(&b));
                    if sh.buf.contains("ready\r\n") {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                other => panic!("{other:?}"),
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        while sh.rx.try_recv().is_ok() {}
        let mut times = Vec::new();
        for _ in 0..KEYS {
            let started = Instant::now();
            assert!(sh.s.write(Bytes::from_static(b"k")).await);
            loop {
                if let Some(nekoterm_core::ssh::ShellEvent::Data(_)) = sh.rx.recv().await {
                    break;
                }
            }
            times.push(started.elapsed());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        println!(
            "Plain SSH, {:?} added each way: {}",
            delay,
            percentiles(times)
        );
    }
}
